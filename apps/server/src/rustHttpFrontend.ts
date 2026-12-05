// @effect-diagnostics nodeBuiltinImport:off -- The frontend's shutdown contract uses raw stdin EOF and observes the captured child's close event.
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodeNet from "node:net";
import * as NodePath from "node:path";
import * as NodeSea from "node:sea";
import type * as NodeStream from "node:stream";
import type { DatabaseMigrationProgress } from "@t3tools/contracts";
import * as Effect from "effect/Effect";
import * as Option from "effect/Option";
import * as Schema from "effect/Schema";
import { collectNativeHttpTraces, NativeHttpTrace } from "./observability/NativeHttpTrace.ts";

interface RustHttpFrontendConfig {
  readonly readySignal?: boolean;
  readonly host: string | null;
  readonly port: number;
  readonly backendPort: number;
  readonly token: string;
  readonly browserOrigins: readonly string[];
  readonly devServer?: { readonly url: string; readonly allowedOrigins: readonly string[] };
  readonly sessionConfig: {
    readonly untracedProtocolVersion: number | undefined;
    readonly localTraceProtocolVersion: number | undefined;
    readonly mode: "web" | "desktop";
    readonly host: string | undefined;
    readonly port: number;
    readonly stateDir: string;
    readonly development: boolean;
    readonly environmentId: string;
  };
  readonly devRedirectOrigin: string | undefined;
  readonly devProxiedPathPrefixes: readonly string[] | undefined;
  readonly staticDir?: string | undefined;
  readonly staticBuild?: unknown;
  readonly privateNetworkOnly: boolean;
}

export function bundledRustHttpFrontend(platform: NodeJS.Platform): string | undefined {
  if (!NodeSea.isSea()) return undefined;
  const name = platform === "win32" ? "t3-http-frontend.exe" : "t3-http-frontend";
  const executable = NodePath.join(NodePath.dirname(process.execPath), name);
  return NodeFS.existsSync(executable) ? executable : undefined;
}

export class RustHttpFrontendError extends Schema.TaggedError<
  RustHttpFrontendError,
  { readonly brand: unique symbol }
>()("RustHttpFrontendError", { reason: Schema.String, cause: Schema.optional(Schema.Defect()) }) {
  override get message(): string {
    return this.reason;
  }
}

async function readFrontendAddress(stdout: NodeStream.Readable, requestedPort: number) {
  const chunks: AsyncIterable<string> = stdout
    .setEncoding("utf8")
    .iterator({ destroyOnReturn: false });
  let line = "";
  for await (const chunk of chunks) {
    const newline = chunk.indexOf("\n");
    const length = newline === -1 ? chunk.length : newline;
    if (line.length + length > 256) throw new Error("Rust HTTP startup response is too large.");
    line += chunk.slice(0, length);
    if (newline === -1) continue;

    const response: unknown = JSON.parse(line);
    const address = typeof response === "object" && response !== null ? response : {};
    const port = "port" in address ? address.port : undefined;
    const host = "host" in address ? address.host : undefined;
    if (
      typeof port !== "number" ||
      !Number.isInteger(port) ||
      port < 1 ||
      port > 65535 ||
      typeof host !== "string" ||
      NodeNet.isIP(host) === 0 ||
      (requestedPort !== 0 && port !== requestedPort)
    ) {
      throw new Error("Rust HTTP startup response has an invalid address.");
    }
    return { host, port };
  }
  throw new Error("Rust HTTP frontend closed its output before reporting an address.");
}

export const startRustHttpFrontend = Effect.fn("RustHttpFrontend.start")(function* (
  executable: string,
  config: RustHttpFrontendConfig,
) {
  const sink =
    config.sessionConfig.localTraceProtocolVersion !== undefined
      ? Option.getOrUndefined(yield* Effect.serviceOption(NativeHttpTrace))
      : undefined;
  const { child, stopped, startupLine } = yield* Effect.acquireRelease(
    Effect.try({
      try: () => {
        // @effect-diagnostics-next-line globalJsonInEffect:off -- Effect.try captures serialization failures before spawning.
        const startupLine = `${JSON.stringify({ ...config, tracePipe: Boolean(sink) })}\n`;
        const child = NodeChildProcess.spawn(executable, ["--attach"], {
          stdio: ["pipe", "pipe", "inherit", sink ? "pipe" : "ignore"],
          windowsHide: true,
        }) as NodeChildProcess.ChildProcessByStdio<NodeStream.Writable, NodeStream.Readable, null>;
        const traceStream = child.stdio[3];
        if (sink && traceStream && "read" in traceStream)
          collectNativeHttpTraces(traceStream, sink);
        const closeEvent = new Promise<void>((resolve) => child.once("close", () => resolve()));
        const stopped = new Promise<RustHttpFrontendError>((resolve) => {
          child.on("error", (cause) =>
            resolve(
              new RustHttpFrontendError({ reason: "Rust HTTP frontend process error.", cause }),
            ),
          );
          child.stdin.on("error", (cause) =>
            resolve(
              new RustHttpFrontendError({ reason: "Rust HTTP frontend input error.", cause }),
            ),
          );
          child.once("exit", (code, signal) =>
            resolve(
              new RustHttpFrontendError({
                reason: `Rust HTTP frontend exited (${signal ?? code}).`,
              }),
            ),
          );
        });
        return { child, closeEvent, stopped, startupLine };
      },
      catch: (cause) =>
        new RustHttpFrontendError({ reason: "Could not launch the Rust HTTP frontend.", cause }),
    }),
    ({ child, closeEvent }) =>
      Effect.gen(function* () {
        child.stdin.end();
        const waitForClose = Effect.promise(() => closeEvent).pipe(
          Effect.timeoutOption("2 seconds"),
        );
        if (Option.isSome(yield* waitForClose)) return;
        if (child.pid !== undefined && child.exitCode === null && child.signalCode === null) {
          child.kill("SIGKILL");
        }
        yield* waitForClose;
      }),
  );

  const awaitExit = Effect.promise(() => stopped).pipe(Effect.flatMap(Effect.fail));
  const address = yield* Effect.tryPromise({
    try: async () => {
      child.stdin.write(startupLine);
      try {
        return await readFrontendAddress(child.stdout, config.port);
      } finally {
        child.stdout.resume();
      }
    },
    catch: (cause) =>
      new RustHttpFrontendError({ reason: "Invalid Rust HTTP frontend startup response.", cause }),
  }).pipe(
    Effect.raceFirst(awaitExit),
    Effect.timeoutOrElse({
      duration: "10 seconds",
      orElse: () =>
        Effect.fail(new RustHttpFrontendError({ reason: "Rust HTTP frontend startup timed out." })),
    }),
  );
  const markServing = Effect.sync(() => {
    if (config.readySignal) child.stdin.write("ready\n");
  });
  const updateMigration = (progress: DatabaseMigrationProgress | null) =>
    Effect.sync(() => {
      child.stdin.write(
        progress ? `{"current":${progress.current},"total":${progress.total}}\n` : "null\n",
      );
    });
  return { ...address, awaitExit, markServing, updateMigration };
});
