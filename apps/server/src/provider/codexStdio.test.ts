import * as NodeServices from "@effect/platform-node/NodeServices";
import { expect, it } from "@effect/vitest";
import * as HostProcess from "@t3tools/shared/HostProcess";
import { resolveSpawnCommand } from "@t3tools/shared/shell";
import * as CodexClient from "effect-codex-app-server/client";
import * as Effect from "effect/Effect";
import * as FileSystem from "effect/FileSystem";
import * as Fiber from "effect/Fiber";
import * as Layer from "effect/Layer";
import * as Path from "effect/Path";
import * as Stream from "effect/Stream";
import * as Option from "effect/Option";
import * as Result from "effect/Result";
import * as TestClock from "effect/testing/TestClock";
import { ChildProcess, ChildProcessSpawner } from "effect/process";
import { layerCodexChildProcess, spawnCodexChild } from "./codexStdio.ts";

const testSpawner = Effect.gen(function* () {
  if ((yield* HostProcess.Environment).T3CODE_TEST_REQUIRE_NATIVE_CODEX === "1") {
    return ChildProcessSpawner.make(() => Effect.die("unexpected Node provider spawn"));
  }
  return yield* ChildProcessSpawner.ChildProcessSpawner;
});

const peer = `
require("node:readline").createInterface({input: process.stdin}).on("line", (line) => {
  const { id, method } = JSON.parse(line);
  if (method === "wait") return;
  if (method === "crash") { process.stderr.write("fixture failure\\n"); process.exit(7); }
  const result = { args: process.argv.slice(1), text: "水🐟" };
  const bytes = Buffer.from(JSON.stringify({ id, result }) + "\\r\\n");
  const cut = bytes.indexOf(Buffer.from("🐟")) + 1;
  process.stdout.write(bytes.subarray(0, cut));
  setTimeout(() => process.stdout.write(bytes.subarray(cut)), 10);
});
`;

if (HostProcess.Platform.defaultValue() === "win32") {
  it.effect("launches cmd and bat providers with the original resolver's exact arguments", () =>
    Effect.gen(function* () {
      const fs = yield* FileSystem.FileSystem;
      const path = yield* Path.Path;
      const cwd = yield* fs.makeTempDirectoryScoped({ prefix: "t3 shim fixture " });
      const real = yield* ChildProcessSpawner.ChildProcessSpawner;
      const native = yield* testSpawner;
      yield* fs.writeFileString(
        path.join(cwd, "peer.cjs"),
        "process.stdout.write(JSON.stringify(process.argv.slice(2)))",
      );
      const args = [
        "app-server",
        "spaces ok",
        "R&D",
        "(literal)",
        "50%",
        "a^b",
        "",
        "C:\\trailing slash\\",
        'a"b',
      ];
      for (const suffix of ["cmd", "bat"]) {
        const file = path.join(cwd, "provider." + suffix);
        yield* fs.writeFileString(
          file,
          '@echo off\r\n@"%T3_FIXTURE_NODE%" "%~dp0peer.cjs" %*\r\n@exit /b %errorlevel%\r\n',
        );
        const resolved = yield* resolveSpawnCommand(file, args);
        expect(resolved.shell).toBe(true);
        const command = ChildProcess.make(resolved.command, resolved.args, {
          shell: true,
          cwd,
          env: { T3_FIXTURE_NODE: process.execPath },
          extendEnv: true,
        });
        const reference = yield* real.spawn(command);
        const child = yield* spawnCodexChild(native, command);
        const collect = (handle: CodexClient.CodexChildProcessHandle) =>
          Effect.all(
            [
              handle.stdout.pipe(Stream.decodeText(), Stream.mkString),
              handle.stderr.pipe(Stream.decodeText(), Stream.mkString),
              handle.exitCode,
            ],
            { concurrency: "unbounded" },
          );
        const expected = yield* collect(reference);
        expect(expected[2]).toBe(0);
        expect(JSON.parse(expected[0])).toEqual(args);
        expect(yield* collect(child)).toEqual(expected);
      }
      yield* fs.writeFileString(
        path.join(cwd, "peer.cjs"),
        "require('node:readline').createInterface({input:process.stdin}).on('line',line=>console.log(JSON.stringify({id:JSON.parse(line).id,result:process.pid})))",
      );
      const [shellPid, providerPid] = yield* Effect.gen(function* () {
        const resolved = yield* resolveSpawnCommand(path.join(cwd, "provider.cmd"), args);
        const child = yield* spawnCodexChild(
          native,
          ChildProcess.make(resolved.command, resolved.args, {
            cwd,
            shell: resolved.shell,
            env: { T3_FIXTURE_NODE: process.execPath },
            extendEnv: true,
          }),
        );
        const context = yield* Layer.build(layerCodexChildProcess(child));
        const client = yield* CodexClient.CodexAppServerClient.pipe(Effect.provide(context));
        const providerPid = yield* client.raw.request("pid");
        expect(typeof providerPid).toBe("number");
        return [child.pid, Number(providerPid)] as const;
      }).pipe(Effect.scoped);
      expect(shellPid).not.toBe(providerPid);
      for (const pid of [shellPid, providerPid]) expect(() => process.kill(pid, 0)).toThrow();
    }).pipe(Effect.scoped, Effect.provide(NodeServices.layer)),
  );
}

it.effect("routes split UTF-8 provider replies and releases timed-out and cancelled requests", () =>
  Effect.gen(function* () {
    const args = ["space arg", 'quote"&', ""];
    let pid = 0;
    yield* Effect.gen(function* () {
      const spawner = yield* testSpawner;
      const child = yield* spawnCodexChild(
        spawner,
        ChildProcess.make(process.execPath, ["-e", peer, ...args], { forceKillAfter: "2 seconds" }),
      );
      pid = child.pid;
      const context = yield* Layer.build(layerCodexChildProcess(child));
      const client = yield* CodexClient.CodexAppServerClient.pipe(Effect.provide(context));
      const echo = client.raw.request("echo");
      expect(yield* echo).toEqual({ args, text: "水🐟" });
      const wait = client.raw.request("wait");
      const cancelled = yield* Effect.forkScoped(wait);
      yield* Fiber.interrupt(cancelled);
      const deadline = yield* Effect.forkScoped(wait.pipe(Effect.timeoutOption("1 second")));
      yield* TestClock.adjust("1 second");
      expect(Option.isNone(yield* Fiber.join(deadline))).toBe(true);
      expect(yield* echo).toEqual({ args, text: "水🐟" });
    }).pipe(Effect.scoped);
    expect(() => process.kill(pid, 0)).toThrow();
  }).pipe(Effect.provide(NodeServices.layer)),
);

it.effect("reports a synthetic provider exit while waiting for its reply", () =>
  Effect.gen(function* () {
    const spawner = yield* testSpawner;
    const child = yield* spawnCodexChild(
      spawner,
      ChildProcess.make(process.execPath, ["-e", peer], { forceKillAfter: "2 seconds" }),
    );
    const context = yield* Layer.build(layerCodexChildProcess(child));
    const client = yield* CodexClient.CodexAppServerClient.pipe(Effect.provide(context));
    const result = yield* client.raw.request("crash").pipe(Effect.result);
    expect(Option.getOrThrow(Result.getFailure(result)).message).toContain("7");
  }).pipe(Effect.scoped, Effect.provide(NodeServices.layer)),
);
