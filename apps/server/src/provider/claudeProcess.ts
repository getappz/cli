// @effect-diagnostics nodeBuiltinImport:off - The SDK requires Node streams and Windows executable paths.
import type { SpawnOptions } from "@anthropic-ai/claude-agent-sdk";
import * as HostProcess from "@t3tools/shared/HostProcess";
import * as NodeEvents from "node:events";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeStream from "node:stream";
import * as SpawnWorker from "../process/SpawnWorker.ts";
import { loadRustAddon, recordRustFallback } from "../rustAddon.ts";

interface NativeChild {
  readonly pid: number;
  readStdout(): Promise<Buffer>;
  readStderr(): Promise<Buffer>;
  writeStdin(chunk: Buffer): Promise<void>;
  closeStdin(): Promise<void>;
  wait(): Promise<number>;
  stop(): Promise<void>;
  stopWithGrace(milliseconds: number): Promise<void>;
  signalLeader?(signal: number): boolean;
}

const addon = loadRustAddon<{
  claudeLinuxProcessTable?(): Promise<
    Array<{
      pid: number;
      ppid: number;
      pgid: number;
      startTimeSeconds: number;
      startTimeMicros: number;
    }>
  >;
  spawnCodexProcess?(
    program: string,
    args: string[],
    environment: Record<string, string>,
  ): Promise<NativeChild>;
  NativeCodexProcess?: { prototype: Partial<NativeChild> };
  spawnClaudeWatchedProcess?(
    watchdog: string,
    args: string[],
    environment: Record<string, string>,
  ): Promise<NativeChild & { releaseClaudeGate(): void }>;
  spawnClaudeUnixProcess?(
    shellArgs: string[],
    environment: Record<string, string>,
  ): Promise<NativeChild & { releaseClaudeGate(): void }>;
  spawnClaudeWindowsProcess?(
    program: string,
    args: string[],
    environment: Record<string, string>,
    cwd?: string,
  ): Promise<NativeChild>;
}>(
  "T3CODE_RUST_WEBSOCKET_TICKET",
  "RUST_ANYTHING_UNIT_CLAUDE_PROCESS",
  [],
  "websocket_ticket_rs.node",
);

export const readClaudeLinuxProcessTable = addon?.claudeLinuxProcessTable;

// The SDK needs its streams synchronously, even while the OS is still starting the CLI.
class ClaudeChild extends NodeEvents.EventEmitter {
  pid?: number;
  killed = false;
  exitCode: number | null = null;
  signalCode: NodeJS.Signals | null = null;
  readonly stdin: NodeStream.Writable;
  readonly stdout: NodeStream.Readable;
  readonly stderr: NodeStream.Readable;

  private readonly launch: Promise<NativeChild>;
  private ended = false;

  constructor(launch: Promise<NativeChild>, signal: AbortSignal) {
    super();
    this.launch = launch;
    const read = (method: "readStdout" | "readStderr") =>
      NodeStream.Readable.from(
        (async function* () {
          const child = await launch.catch(() => undefined);
          if (!child) return;
          for (;;) {
            const bytes = await child[method]();
            if (!bytes.length) return;
            yield bytes;
          }
        })(),
        { objectMode: false },
      );
    this.stdout = read("readStdout");
    this.stderr = read("readStderr");
    this.stdin = new NodeStream.Writable({
      write(chunk: Buffer, _encoding, done) {
        void launch.then((child) => child.writeStdin(chunk)).then(() => done(), done);
      },
      final(done) {
        void launch.then((child) => child.closeStdin()).then(() => done(), done);
      },
    });
    const abort = () => this.kill("SIGTERM");
    signal.addEventListener("abort", abort, { once: true });
    if (signal.aborted) abort();
    void launch
      .then(async (child) => {
        this.pid = child.pid;
        this.emit("spawn");
        const code = await child.wait();
        this.ended = true;
        if (child.signalLeader) {
          if (code < 0) {
            this.signalCode =
              (Object.keys(NodeOS.constants.signals) as NodeJS.Signals[]).find(
                (key) => NodeOS.constants.signals[key] === -code,
              ) ?? null;
          } else {
            this.exitCode = code;
          }
          // The shell watcher and remaining group members exit with the leader.
          await child.stopWithGrace(0);
        } else {
          this.exitCode = this.killed ? null : code >>> 0;
          await child.stop();
        }
        this.emit("exit", this.exitCode, this.signalCode);
      })
      .catch((cause) => this.emit("error", cause))
      .finally(() => {
        signal.removeEventListener("abort", abort);
      });
  }

  kill(signal: NodeJS.Signals): boolean {
    if (this.ended) return false;
    this.killed = true;
    void this.launch
      .then(
        (child) => {
          if (child.signalLeader) {
            child.signalLeader(NodeOS.constants.signals[signal]);
            return;
          }
          this.signalCode = signal;
          return child.stop();
        },
        () => {},
      )
      .catch((cause) => this.emit("error", cause));
    return true;
  }
}

export function spawnClaudeWindowsProcess({ command, args, env, cwd, signal }: SpawnOptions) {
  const spawn = addon?.spawnClaudeWindowsProcess;
  if (!spawn || !NodePath.win32.isAbsolute(command) || !command.toLowerCase().endsWith(".exe")) {
    recordRustFallback("provider.claude.windows-launch");
    return SpawnWorker.spawnPiped(command, args, { cwd, env, signal, windowsHide: true });
  }
  const environment: Record<string, string> = Object.create(null);
  const seen = new Set<string>();
  for (const key of Object.keys(env).sort()) {
    const value = env[key];
    if (value === undefined || seen.has(key.toUpperCase())) continue;
    seen.add(key.toUpperCase());
    environment[key] = value;
  }
  return new ClaudeChild(spawn(command, args, environment, cwd), signal);
}

// fd 4 gates the launch until the server has recorded the process it is about to become.
// The shell enters the cwd itself: as a native cwd, a mount that hangs chdir freezes the server.
const CLAUDE_GROUP_WATCH_SCRIPT = [
  "read -r _ <&4 || exit 1",
  "exec 4<&-",
  "{ trap '' TERM; read -r _ <&3; kill -TERM 0; sleep 5; kill -KILL 0; } </dev/null >/dev/null 2>&1 &",
  'cd -P -- "$1" || exit 125',
  "shift",
  'exec "$@" 3<&-',
].join("\n");

export function claudeGroupArgs(options: SpawnOptions) {
  // Relative to the server's cwd, as a native cwd is; the `./` keeps CDPATH out of it.
  const cwd = options.cwd ?? ".";
  return [
    "-c",
    CLAUDE_GROUP_WATCH_SCRIPT,
    "t3-claude",
    cwd.startsWith("/") ? cwd : `./${cwd}`,
    options.command,
    ...options.args,
  ];
}

export function spawnClaudeUnixProcess(
  options: SpawnOptions,
  register?: (pid: number) => () => void,
) {
  const spawn = addon?.spawnClaudeUnixProcess;
  if (!spawn) {
    recordRustFallback("provider.claude.unix-launch");
    return undefined;
  }
  const environment = Object.fromEntries(
    Object.entries(options.env).filter(
      (entry): entry is [string, string] => entry[1] !== undefined,
    ),
  );
  let forget: (() => void) | undefined;
  const watchdog = HostProcess.Environment.defaultValue().T3CODE_RUST_CLAUDE_WATCHDOG;
  const nativeWatch = addon?.spawnClaudeWatchedProcess;
  if (!watchdog || !nativeWatch) recordRustFallback("provider.claude.shell-watchdog");
  const started =
    watchdog && nativeWatch
      ? nativeWatch(
          watchdog,
          ["__claude-watch-exec", options.cwd ?? ".", options.command, ...options.args],
          environment,
        )
      : spawn(claudeGroupArgs(options), environment);
  const launch = started.then(async (proc) => {
    try {
      forget = register?.(proc.pid);
      proc.releaseClaudeGate();
      return proc;
    } catch (cause) {
      await proc.stopWithGrace(0);
      forget?.();
      throw cause;
    }
  });
  const child = new ClaudeChild(launch, options.signal);
  child.once("exit", () => {
    // An unavailable registry must not prevent scope and descendant cleanup.
    try {
      forget?.();
    } catch {}
  });
  return child;
}

export function spawnClaudeUnixProbe(options: SpawnOptions) {
  const spawn = addon?.spawnCodexProcess;
  if (!spawn || !addon?.NativeCodexProcess?.prototype.signalLeader) {
    recordRustFallback("provider.claude.unix-probe");
    return undefined;
  }
  // Enter the workspace after exec so a disconnected mount cannot stall the server.
  const cwd = options.cwd ?? ".";
  const args = [
    "-c",
    'cd -P -- "$1" || exit 125; shift; exec "$@"',
    "t3-claude",
    cwd.startsWith("/") ? cwd : `./${cwd}`,
    options.command,
    ...options.args,
  ];
  const environment = Object.fromEntries(
    Object.entries(options.env).filter(
      (entry): entry is [string, string] => entry[1] !== undefined,
    ),
  );
  const child = new ClaudeChild(spawn("/bin/sh", args, environment), options.signal);
  child.stderr.resume();
  return child;
}
