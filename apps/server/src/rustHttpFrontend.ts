// @effect-diagnostics nodeBuiltinImport:off -- The frontend's shutdown contract uses raw stdin EOF and observes the captured child's close event.
import * as NodeChildProcess from "node:child_process";
import type * as NodeStream from "node:stream";
import * as Effect from "effect/Effect";
import * as Option from "effect/Option";
import * as Schema from "effect/Schema";

interface RustHttpFrontendConfig {
  readonly host: string;
  readonly port: number;
  readonly backendPort: number;
  readonly token: string;
  readonly browserOrigins: readonly string[];
  readonly staticBuild: unknown;
}

class RustHttpFrontendError extends Schema.TaggedError<
  RustHttpFrontendError,
  { readonly brand: unique symbol }
>()("RustHttpFrontendError", { reason: Schema.String, cause: Schema.optional(Schema.Defect()) }) {
  override get message(): string {
    return this.reason;
  }
}

async function readFrontendPort(
  stdout: NodeStream.Readable,
  requestedPort: number,
): Promise<number> {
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
    const port =
      typeof response === "object" && response !== null && "port" in response
        ? response.port
        : undefined;
    if (
      typeof port !== "number" ||
      !Number.isInteger(port) ||
      port < 1 ||
      port > 65535 ||
      (requestedPort !== 0 && port !== requestedPort)
    ) {
      throw new Error("Rust HTTP startup response has an invalid port.");
    }
    return port;
  }
  throw new Error("Rust HTTP frontend closed its output before reporting a port.");
}

export const startRustHttpFrontend = Effect.fn("RustHttpFrontend.start")(function* (
  executable: string,
  config: RustHttpFrontendConfig,
) {
  const { child, stopped, startupLine } = yield* Effect.acquireRelease(
    Effect.try({
      try: () => {
        // @effect-diagnostics-next-line globalJsonInEffect:off -- Effect.try captures serialization failures before spawning.
        const startupLine = `${JSON.stringify(config)}\n`;
        const child = NodeChildProcess.spawn(executable, ["--attach"], {
          stdio: ["pipe", "pipe", "inherit"],
          windowsHide: true,
        });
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
  const port = yield* Effect.tryPromise({
    try: async () => {
      child.stdin.write(startupLine);
      try {
        return await readFrontendPort(child.stdout, config.port);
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
  return { port, awaitExit };
});
