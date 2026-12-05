import assert from "node:assert/strict";
import { resolve } from "node:path";
import { readlinkSync } from "node:fs";
import * as NodeServices from "@effect/platform-node/NodeServices";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Stream from "effect/Stream";
import { ChildProcess, ChildProcessSpawner } from "effect/process";
import * as Launcher from "../src/process/ProcessLauncher.ts";
import * as Runner from "../src/processRunner.ts";

process.env.T3CODE_RUST_PROCESS_PROXY = resolve(process.argv[2]);
const services = Runner.layer.pipe(
  Layer.provideMerge(Launcher.layerServer),
  Layer.provide(NodeServices.layer),
);
await Effect.runPromise(
  Effect.scoped(
    Effect.gen(function* () {
      const runner = yield* Runner.ProcessRunner;
      const launcher = yield* Launcher.ProcessLauncher;
      const output = yield* runner.run({
        command: "/bin/sh",
        args: ["-c", 'printf "%s\\n" "$PPID"; cat; printf "%s" "$X" >&2; exit 7'],
        env: { X: "café" },
        stdin: "stdin payload",
      });
      const pid = yield* launcher.currentPid;
      assert.ok(pid && pid !== process.pid);
      assert.equal(output.stdout, `${pid}\nstdin payload`);
      assert.equal(output.stderr, "café");
      assert.equal(output.code, 7);
      assert.equal(readlinkSync(`/proc/${pid}/exe`), process.env.T3CODE_RUST_PROCESS_PROXY);
      const spawner = yield* ChildProcessSpawner.ChildProcessSpawner;
      const child = yield* spawner.spawn(
        ChildProcess.make("/bin/sh", ["-c", "cat <&3 >&4"], {
          additionalFds: {
            fd3: { type: "input", stream: Stream.encodeText(Stream.make("extra descriptor")) },
            fd4: { type: "output" },
          },
        }),
      );
      const received = yield* Stream.mkString(Stream.decodeText(child.getOutputFd(4)));
      assert.equal(received, "extra descriptor");
      assert.equal(yield* child.exitCode, 0);
      const jobs = yield* Effect.forEach(
        Array.from({ length: 10 }, (_, i) => String(i)),
        (i) => runner.run({ command: "/bin/echo", args: [i] }),
        { concurrency: 10 },
      );
      assert.deepEqual(
        jobs.map((job) => job.stdout.trim()),
        Array.from({ length: 10 }, (_, i) => String(i)),
      );
      const timeout = yield* runner.run({
        command: "/bin/sleep",
        args: ["10"],
        timeout: "100 millis",
        timeoutBehavior: "timedOutResult",
      });
      assert.equal(timeout.timedOut, true);
    }),
  ).pipe(Effect.provide(services)),
);
console.log(
  "Native process launcher passed PID, environment, EOF, exit code, concurrency and timeout checks",
);
