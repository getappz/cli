#!/usr/bin/env node
import * as NodeRuntime from "@effect/platform-node/NodeRuntime";
import * as NodeServices from "@effect/platform-node/NodeServices";
import * as NodeEvents from "node:events";
import * as Duration from "effect/Duration";
import * as Effect from "effect/Effect";
import * as Fiber from "effect/Fiber";
import * as FileSystem from "effect/FileSystem";
import * as Layer from "effect/Layer";
import * as Logger from "effect/Logger";
import * as Option from "effect/Option";
import * as Path from "effect/Path";
import * as Schedule from "effect/Schedule";
import * as Schema from "effect/Schema";
import * as Stream from "effect/Stream";
import { Command, Flag } from "effect/cli";
import { ChildProcess, ChildProcessSpawner } from "effect/process";

import * as NetService from "@t3tools/shared/Net";
import * as HostProcess from "@t3tools/shared/HostProcess";
import { windowsSystemTar } from "./lib/windows-tar.ts";
import { FetchHttpClient, HttpClient, HttpClientRequest } from "effect/http";

export class CliArchiveSmokeError extends Schema.TaggedError<CliArchiveSmokeError>()(
  "CliArchiveSmokeError",
  { step: Schema.String, detail: Schema.String },
) {
  override get message(): string {
    return `CLI archive smoke test failed while ${this.step}: ${this.detail}`;
  }
}

const collect = <E>(stream: Stream.Stream<Uint8Array, E>) =>
  stream.pipe(
    Stream.decodeText(),
    Stream.runFold(
      () => "",
      (acc, chunk) => acc + chunk,
    ),
  );

async function checkAuthenticatedRpc(origin: string, credential: string) {
  const signal = AbortSignal.timeout(10_000);
  const request = (path: string, init: RequestInit) =>
    // @effect-diagnostics-next-line globalFetch:off -- The HTTP bootstrap shares a native AbortSignal with the WebSocket probe.
    fetch(new URL(path, origin), { ...init, signal });
  const session = await request("/api/auth/browser-session", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ credential }),
  });
  const cookie = session.headers
    .getSetCookie()
    .map((value) => value.split(";", 1)[0])
    .join("; ");
  await session.body?.cancel();
  if (session.status !== 200 || !cookie) throw new Error("Browser session bootstrap failed");
  const grant = await request("/api/auth/websocket-ticket/rpc", {
    method: "POST",
    headers: { cookie },
  });
  if (grant.status !== 200) throw new Error(`WebSocket ticket returned ${grant.status}`);
  const { ticket } = (await grant.json()) as { ticket?: string };
  if (!ticket) throw new Error("Missing WebSocket ticket");
  const url = new URL("/ws", origin);
  url.protocol = "ws:";
  url.search = new URLSearchParams({ orchestrationProtocol: "2", wsTicket: ticket }).toString();
  const socket = new WebSocket(url);
  try {
    await NodeEvents.EventEmitter.once(socket, "open", { signal });
    const reply = NodeEvents.EventEmitter.once(socket, "message", { signal });
    socket.send(JSON.stringify({ _tag: "Ping" }));
    if (JSON.parse((await reply)[0].data)._tag !== "Pong") throw new Error("Expected RPC pong");
  } finally {
    socket.close();
  }
}

const runExecutable = Effect.fn("runExecutable")(function* (
  executable: string,
  args: ReadonlyArray<string>,
  cwd: string,
  input?: string,
) {
  const spawner = yield* ChildProcessSpawner.ChildProcessSpawner;
  const child = yield* spawner.spawn(
    ChildProcess.make(executable, args, {
      cwd,
      // Isolate system Node and inherited launcher context from the archive smoke check.
      env: { PATH: "", HOME: cwd, USERPROFILE: cwd, TMPDIR: cwd, TEMP: cwd },
      extendEnv: false,
      ...(input === undefined
        ? {}
        : { stdin: { stream: Stream.encodeText(Stream.make(input)), endOnDone: false } }),
    }),
  );
  const [stdout, stderr, exitCode] = yield* Effect.all(
    [collect(child.stdout), collect(child.stderr), child.exitCode.pipe(Effect.map(Number))],
    { concurrency: "unbounded" },
  );
  return { stdout, stderr, exitCode };
});

const smokeCliArchive = Effect.fn("smokeCliArchive")(function* (input: {
  readonly archive: string;
  readonly expectVersion: string;
}) {
  const fs = yield* FileSystem.FileSystem;
  const path = yield* Path.Path;
  const platform = yield* HostProcess.Platform;
  const spawner = yield* ChildProcessSpawner.ChildProcessSpawner;
  const scratch = yield* fs.makeTempDirectory({ prefix: "t3-cli-smoke-" });
  // Windows can briefly retain executable locks; cleanup retries but must not fail a successful smoke check.
  yield* Effect.addFinalizer(() =>
    fs.remove(scratch, { recursive: true }).pipe(
      Effect.retry({ times: 10, schedule: Schedule.spaced("500 millis") }),
      Effect.catch((error) =>
        Effect.logWarning(`[cli-smoke] could not remove ${scratch}: ${error.message}`),
      ),
    ),
  );

  // Windows bsdtar reads zip; Git Bash's GNU tar does not.
  const tar = platform === "win32" ? windowsSystemTar() : "tar";
  const extract = yield* spawner
    .spawn(ChildProcess.make(tar, ["-xf", input.archive, "-C", scratch]))
    .pipe(Effect.flatMap((child) => child.exitCode));
  if (Number(extract) !== 0) {
    return yield* new CliArchiveSmokeError({
      step: "extracting the archive",
      detail: `tar exited with ${String(extract)}`,
    });
  }
  const [root] = yield* fs.readDirectory(scratch);
  if (root === undefined) {
    return yield* new CliArchiveSmokeError({
      step: "extracting the archive",
      detail: "the archive was empty",
    });
  }
  const contentDir = path.join(scratch, root);
  const executable = path.join(contentDir, platform === "win32" ? "t3.exe" : "t3");
  const bundledLibatomic = path.join(contentDir, "lib/libatomic.so.1");
  const nativeRuntime = path.join(contentDir, platform === "win32" ? "t3-native.exe" : "t3-native");
  const fullRuntime = yield* fs.exists(nativeRuntime);
  for (const required of [
    executable,
    fullRuntime
      ? nativeRuntime
      : path.join(contentDir, platform === "win32" ? "t3-http-frontend.exe" : "t3-http-frontend"),
    path.join(contentDir, "websocket_ticket_rs.node"),
    ...(fullRuntime
      ? ["asset_byte_range_rs", "gitpatchpath_rs", "imagemime_rs"].map((name) =>
          path.join(contentDir, `${name}.node`),
        )
      : []),
    path.join(contentDir, "client/index.html"),
    path.join(contentDir, "client/.vite/manifest.json"),
    ...(platform === "linux" ? [bundledLibatomic, `${bundledLibatomic}.LICENSE`] : []),
  ]) {
    if (!(yield* fs.exists(required))) {
      return yield* new CliArchiveSmokeError({
        step: "checking the archive layout",
        detail: `missing ${path.relative(contentDir, required)}`,
      });
    }
  }

  // The runner has libatomic installed; fresh Ubuntu servers do not.
  if (platform === "linux") {
    const ldd = yield* spawner.string(ChildProcess.make("ldd", [executable]));
    // Older glibc prints the path as given, newer prints it resolved; compare both resolved.
    const loaded = /libatomic\.so\.1 => (\/.*) \(0x[0-9a-f]+\)/.exec(ldd)?.[1];
    if (
      loaded === undefined ||
      (yield* fs.realPath(loaded)) !== (yield* fs.realPath(bundledLibatomic))
    ) {
      return yield* new CliArchiveSmokeError({
        step: "checking that t3 loads the bundled libatomic",
        detail: ldd,
      });
    }
  }

  if (fullRuntime) {
    const result = yield* runExecutable(nativeRuntime, ["serve", "--help"], contentDir);
    if (result.exitCode !== 0 || !result.stdout.includes("t3 serve")) {
      return yield* new CliArchiveSmokeError({
        step: "running native serve help",
        detail: result.stderr,
      });
    }
  }
  const version = yield* runExecutable(executable, ["--version"], contentDir);
  if (version.exitCode !== 0 || !version.stdout.includes(input.expectVersion)) {
    return yield* new CliArchiveSmokeError({
      step: "running --version",
      detail: `exit ${String(version.exitCode)}\n${version.stdout}${version.stderr}`,
    });
  }

  if (fullRuntime) {
    const request = '{"type":"close","id":1}\n';
    const response = '{"type":"response","id":1,"ok":true,"result":null}';
    const worker = yield* runExecutable(
      executable,
      ["__cursor-sdk-worker"],
      contentDir,
      request,
    ).pipe(Effect.scoped, Effect.timeoutOption("15 seconds"));
    if (
      Option.isNone(worker) ||
      worker.value.exitCode !== 0 ||
      worker.value.stdout.trim() !== response
    ) {
      return yield* new CliArchiveSmokeError({
        step: "starting the bundled Cursor SDK worker",
        detail: Option.match(worker, {
          onNone: () => "the worker did not close after the protocol request",
          onSome: ({ exitCode, stdout, stderr }) => `exit ${String(exitCode)}\n${stdout}${stderr}`,
        }),
      });
    }
  }

  // The service launcher loads outside the embedded CLI; without T3CODE_HOME it exits right away.
  const launcher = yield* runExecutable(executable, ["__service-launcher"], contentDir);
  if (launcher.exitCode !== 1 || !launcher.stderr.includes("T3CODE_HOME is required")) {
    return yield* new CliArchiveSmokeError({
      step: "running __service-launcher",
      detail: `exit ${String(launcher.exitCode)}\n${launcher.stdout}${launcher.stderr}`,
    });
  }

  const net = yield* NetService.NetService;
  const port = yield* net.findAvailablePort(47700);
  const home = path.join(scratch, "home");
  const fallbackLog = path.join(scratch, "rust-fallback.log");
  const server = yield* spawner.spawn(
    ChildProcess.make(
      executable,
      ["serve", "--host", "127.0.0.1", "--port", String(port), "--no-browser"],
      {
        cwd: contentDir,
        env: {
          PATH: "",
          HOME: home,
          USERPROFILE: home,
          TMPDIR: scratch,
          TEMP: scratch,
          T3CODE_HOME: home,
          RUST_ANYTHING_FALLBACK_LOG: fallbackLog,
          // The archive has a release channel built in, so its events would
          // look like a real new install.
          T3CODE_TELEMETRY_ENABLED: "false",
        },
        extendEnv: false,
      },
    ),
  );
  const output = yield* Effect.forkScoped(
    Effect.all([collect(server.stdout), collect(server.stderr)]),
  );
  const httpClient = yield* HttpClient.HttpClient;
  const origin = `http://127.0.0.1:${String(port)}`;
  const environmentPath = "/.well-known/t3/environment";
  const associationPaths = [
    "/.well-known/apple-app-site-association.json",
    "/.well-known/assetlinks.json",
  ];
  const associationFiles = yield* Effect.forEach(associationPaths, (pathname) =>
    fs
      .readFileString(path.join(contentDir, "client", pathname.slice(1)))
      .pipe(Effect.map((body) => [pathname, body] as const)),
  );
  const readFallbacks = fs.readFileString(fallbackLog).pipe(Effect.orElseSucceed(() => ""));
  // Probes can hang during server initialization; bound each request as SSH readiness does.
  const probe = (pathname: string, expectedJson?: string) =>
    httpClient.execute(HttpClientRequest.get(`${origin}${pathname}`)).pipe(
      Effect.flatMap((response) => {
        if (response.status !== 200) return Effect.succeed(false);
        if (expectedJson === undefined) return Effect.succeed(true);
        return response.text.pipe(Effect.map((body) => body === expectedJson));
      }),
      Effect.timeout(Duration.seconds(2)),
      Effect.orElseSucceed(() => false),
    );
  const probeAssociations = Effect.gen(function* () {
    const before = yield* readFallbacks;
    for (const [pathname, body] of associationFiles) {
      if (!(yield* probe(pathname, body))) return false;
    }
    return (yield* readFallbacks) === before;
  });
  const pollUntilReady = Effect.gen(function* () {
    while (
      !(yield* probe("/")) ||
      !(yield* probe(environmentPath)) ||
      !(yield* probeAssociations)
    ) {
      yield* Effect.sleep(Duration.millis(250));
    }
    return true;
  });
  const ready = yield* pollUntilReady.pipe(
    Effect.timeout(Duration.seconds(30)),
    Effect.orElseSucceed(() => false),
  );
  if (ready && fullRuntime) {
    const pairing = yield* runExecutable(executable, ["pair", "--base-dir", home], contentDir);
    const credential = /^Token: (\S+)\s*$/m.exec(pairing.stdout)?.[1];
    if (pairing.exitCode !== 0 || !credential) {
      return yield* new CliArchiveSmokeError({
        step: "pairing with the server",
        detail: `exit ${pairing.exitCode}`,
      });
    }
    yield* Effect.tryPromise({
      try: () => checkAuthenticatedRpc(origin, credential),
      catch: () =>
        new CliArchiveSmokeError({
          step: "checking authenticated WebSocket RPC",
          detail: "session, ticket, upgrade or ping failed",
        }),
    });
  }
  yield* server.kill({ killSignal: "SIGTERM" }).pipe(Effect.ignore);
  yield* server.exitCode.pipe(Effect.timeout(Duration.seconds(10)), Effect.ignore);
  const [stdout, stderr] = yield* Fiber.join(output).pipe(
    Effect.timeout(Duration.seconds(5)),
    Effect.orElseSucceed(() => ["", ""] as const),
  );
  if (!ready) {
    return yield* new CliArchiveSmokeError({
      step: "serving from the extracted archive",
      detail: `did not get HTTP 200 from / and ${environmentPath} and both app association files through Rust within 30s\n${stdout}${stderr}`,
    });
  }
  if (!(yield* fs.exists(fallbackLog))) {
    return yield* new CliArchiveSmokeError({
      step: "checking the Rust frontend",
      detail: "Rust frontend did not initialize its fallback log",
    });
  }
  yield* Effect.log(
    `[cli-smoke] ${root}: --version and __service-launcher passed, and serve answered through Rust on ${String(port)}.`,
  );
});

const command = Command.make(
  "smoke-cli-archive",
  {
    archive: Flag.String("archive"),
    expectVersion: Flag.String("expect-version"),
  },
  (input) => smokeCliArchive(input).pipe(Effect.scoped),
).pipe(Command.withDescription("Extract a CLI archive and run its executable."));

if (import.meta.main) {
  Command.run(command, { version: "0.0.0" }).pipe(
    Effect.provide(
      Layer.mergeAll(
        Logger.layer([Logger.consolePretty()]),
        NodeServices.layer,
        NetService.layer,
        FetchHttpClient.layer,
      ),
    ),
    NodeRuntime.runMain,
  );
}
