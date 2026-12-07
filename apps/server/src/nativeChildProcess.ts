import * as HostProcess from "@t3tools/shared/HostProcess";
import * as NodeOS from "node:os";
import * as Effect from "effect/Effect";
import * as PlatformError from "effect/PlatformError";
import * as Redacted from "effect/Redacted";
import * as Sink from "effect/Sink";
import * as Stream from "effect/Stream";
import { ChildProcess, ChildProcessSpawner } from "effect/process";
import { loadRustAddon, recordRustFallback } from "./rustAddon.ts";

interface NativeChild {
  readonly pid: number;
  readStdout(): Promise<Buffer>;
  readStderr(): Promise<Buffer>;
  writeStdin(bytes: Buffer): Promise<void>;
  wait(): Promise<number>;
  closeStdin(): Promise<void>;
  stopWithGrace(ms: number): Promise<void>;
  stop(): Promise<void>;
}

interface ProcessAddon {
  NativeCodexProcess?: { prototype: Partial<NativeChild> };
  spawnCodexProcess?(
    command: string,
    args: ReadonlyArray<string>,
    env: Record<string, string>,
    cwd?: string,
  ): Promise<NativeChild>;
  spawnCodexWindowsShim?(
    comspec: string,
    escaped: string,
    env: Record<string, string>,
    cwd?: string,
  ): Promise<NativeChild>;
}

const addon = loadRustAddon<ProcessAddon>(
  "T3CODE_RUST_WEBSOCKET_TICKET",
  "RUST_ANYTHING_UNIT_CODEX_STDIO",
  [],
  "websocket_ticket_rs.node",
);
const nativeIo = <A>(method: string, operation: () => Promise<A>) =>
  Effect.tryPromise({
    try: operation,
    catch: (cause) =>
      PlatformError.systemError({ _tag: "Unknown", module: "ChildProcess", method, cause }),
  });

export const spawnManagedChild = Effect.fn("spawnManagedChild")(function* (
  spawner: ChildProcessSpawner.ChildProcessSpawner["Service"],
  command: ChildProcess.Command,
  closeStdinOnEnd = false,
) {
  const spawn = addon?.spawnCodexProcess;
  const fallback = () => {
    recordRustFallback(closeStdinOnEnd ? "process-runner.spawn" : "provider.codex.spawn");
    return spawner.spawn(command);
  };
  const windows = HostProcess.Platform.defaultValue() === "win32";
  if (
    !spawn ||
    command._tag !== "StandardCommand" ||
    typeof command.command !== "string" ||
    (closeStdinOnEnd &&
      (!addon?.NativeCodexProcess?.prototype.stopWithGrace ||
        command.options.forceKillAfter !== "1 second")) ||
    (!closeStdinOnEnd && !windows && command.options.forceKillAfter !== "2 seconds") ||
    !command.args.every((arg): arg is string => typeof arg === "string") ||
    Object.keys(command.options).some(
      (key) => !["env", "extendEnv", "cwd", "shell", "forceKillAfter"].includes(key),
    )
  ) {
    return yield* fallback();
  }
  const options = command.options;
  const program = command.command;
  const args = command.args;
  const comspec = HostProcess.Environment.defaultValue().comspec;
  const shim = addon?.spawnCodexWindowsShim;
  let launch = (env: Record<string, string>) => spawn(program, args, env, options.cwd);
  if (options.shell) {
    if (
      !windows ||
      options.shell !== true ||
      args.length !== 0 ||
      !shim ||
      !comspec ||
      /\s/u.test(comspec) ||
      !/\\cmd\.exe$/iu.test(comspec)
    ) {
      return yield* fallback();
    }
    launch = (env) => shim(comspec, program, env, options.cwd);
  } else if (windows && !program.toLowerCase().endsWith(".exe")) {
    return yield* fallback();
  }
  const env =
    !options.env || options.extendEnv ? { ...HostProcess.Environment.defaultValue() } : {};
  for (const [key, value] of Object.entries(options.env ?? {})) {
    if (value === undefined) delete env[key];
    else env[key] = Redacted.isRedacted(value) ? Redacted.value(value) : value;
  }
  // Node passes the first sorted spelling of any duplicate Windows environment key.
  const seen = new Set<string>();
  const nativeEnv: Record<string, string> = Object.create(null);
  for (const key of Object.keys(env).sort()) {
    const name = windows ? key.toUpperCase() : key;
    if (seen.has(name) || env[key] === undefined) continue;
    seen.add(name);
    nativeEnv[key] = env[key];
  }
  const child = yield* Effect.acquireRelease(
    nativeIo("spawn", () => launch(nativeEnv)).pipe(Effect.orElseSucceed(() => undefined)),
    (proc) =>
      proc
        ? nativeIo("stop", () => (closeStdinOnEnd ? proc.stopWithGrace(1000) : proc.stop())).pipe(
            Effect.andThen(nativeIo("wait", () => proc.wait())),
            Effect.ignore,
          )
        : Effect.void,
  );
  // Unsupported launches and native spawn errors keep the existing platform diagnostics.
  if (!child) return yield* fallback();
  const read = (method: string, pull: () => Promise<Buffer>) =>
    Stream.fromEffectRepeat(nativeIo(method, pull)).pipe(
      Stream.takeWhile((bytes) => bytes.length > 0),
    );
  const stdin = Sink.forEach((bytes: Uint8Array) =>
    nativeIo("stdin", () => child.writeStdin(Buffer.from(bytes))),
  );
  return {
    pid: ChildProcessSpawner.ProcessId(child.pid),
    stdout: read("stdout", () => child.readStdout()),
    stderr: read("stderr", () => child.readStderr()),
    stdin: closeStdinOnEnd
      ? stdin.pipe(Sink.mapEffect(() => nativeIo("closeStdin", () => child.closeStdin())))
      : stdin,
    exitCode: nativeIo("exitCode", async () => {
      const code = await child.wait();
      if (!windows && code < 0) {
        const signal = Object.entries(NodeOS.constants.signals).find(
          ([, number]) => number === -code,
        )?.[0];
        throw new Error(`Process interrupted due to receipt of signal: '${signal ?? -code}'`);
      }
      return ChildProcessSpawner.ExitCode(windows ? code >>> 0 : code);
    }),
  };
});
