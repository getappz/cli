import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeCrypto from "node:crypto";
import * as NodeEvents from "node:events";
import * as NodeFS from "node:fs";
import * as NodeFSP from "node:fs/promises";
import * as NodeModule from "node:module";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeStreamConsumers from "node:stream/consumers";
import * as NodeTest from "node:test";
import * as NodeTimersPromises from "node:timers/promises";
import * as NodeURL from "node:url";

const linux = process.platform === "linux";
const transport = () => import("../../apps/server/src/provider/claudeProcess.ts");
const requireServer = NodeModule.createRequire(
  new URL("../../apps/server/package.json", import.meta.url),
);

NodeTest.test(
  "procfs tracker follows a detached tool across its CLI's exit",
  { skip: !linux },
  async () => {
    const { readClaudeLinuxProcessTable, spawnClaudeUnixProcess } = await transport();
    const { makeClaudeDescendantPoll } =
      await import("../../apps/server/src/orchestration-v2/Adapters/ClaudeAdapterV2.ts");
    const Effect = await import(NodeURL.pathToFileURL(requireServer.resolve("effect/Effect")));
    const script = `
    const child = require("node:child_process").spawn("/bin/sleep",["60"],{detached:true,stdio:"ignore"});
    child.unref(); process.stdout.write(String(child.pid)); process.stdin.resume();
  `;
    const child = spawnClaudeUnixProcess({
      command: process.execPath,
      args: ["-e", script],
      env: {},
      signal: new AbortController().signal,
    });
    const exit = NodeEvents.once(child, "exit");
    const [data] = await NodeEvents.once(child.stdout, "data");
    const pid = Number(String(data));
    NodeAssert.default.ok(pid > 1);
    try {
      const poll = makeClaudeDescendantPoll(Effect.promise(readClaudeLinuxProcessTable));
      const tracker = poll.track(child.pid);
      tracker.work();
      await Effect.runPromise(poll.poll);
      const row = tracker.tracked.get(pid);
      NodeAssert.default.equal(row.ppid, child.pid);
      NodeAssert.default.equal(row.pgid, pid);
      NodeAssert.default.equal(Math.floor(row.startTimeMicros / 1_000_000), row.startTimeSeconds);
      NodeAssert.default.ok(Math.abs(Date.now() / 1000 - row.startTimeSeconds) < 30);
      child.stdin.end();
      await exit;
      const left = (await Effect.runPromise(tracker.leftovers)).find((item) => item.pid === pid);
      NodeAssert.default.equal(left.startTimeMicros, row.startTimeMicros);
    } finally {
      child.kill("SIGKILL");
      try {
        process.kill(pid, "SIGKILL");
      } catch {}
    }
  },
);

NodeTest.test(
  "Unix capability probes run with EOF, cwd and cancellation on the native launcher",
  { skip: !linux },
  async () => {
    const { spawnClaudeProbeThroughLauncher } =
      await import("../../apps/server/src/provider/ClaudeProvider.ts");
    const probe = spawnClaudeProbeThroughLauncher(() => {
      throw Error("unexpected Node probe launch");
    }, true);
    const controller = new AbortController();
    const child = probe({
      command: process.execPath,
      args: ["-e", "process.stdout.write(process.cwd());process.stdin.resume()"],
      cwd: "/tmp",
      env: {},
      signal: controller.signal,
    });
    const exit = NodeEvents.once(child, "exit");
    const [data] = await NodeEvents.once(child.stdout, "data");
    NodeAssert.default.equal(String(data), "/tmp");
    controller.abort();
    NodeAssert.default.deepEqual(await exit, [null, "SIGTERM"]);
  },
);

NodeTest.test(
  "Claude launch registers the PID before entering cwd and keeps argv and env exact",
  { skip: !linux },
  async () => {
    const { spawnClaudeUnixProcess } = await transport();
    const dir = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-claude-gate-"));
    const args = ["", 'space " 水', "trailing\\"];
    const script = `
    const fs = require("node:fs");
    let input = "";
    process.stdin.setEncoding("utf8").on("data", b => input += b).on("end", () => {
      process.stdout.write(JSON.stringify([fs.readFileSync("registered", "utf8"),process.cwd(),process.argv.slice(1),process.env.Case,process.env.CASE,input]));
      process.stderr.write("last diagnostic"); process.exitCode = 7;
    });
  `;
    try {
      let forgotten = false;
      const child = spawnClaudeUnixProcess(
        {
          command: process.execPath,
          args: ["-e", script, "--", ...args],
          cwd: dir,
          env: { Case: "lower", CASE: "upper" },
          signal: new AbortController().signal,
        },
        (pid) => {
          requireServer("node:fs").writeFileSync(NodePath.join(dir, "registered"), String(pid));
          return () => {
            forgotten = true;
          };
        },
      );
      NodeAssert.default.ok(child, "Rust Unix Claude entry point must be available");
      const exit = NodeEvents.once(child, "exit"),
        stdout = NodeStreamConsumers.text(child.stdout),
        stderr = NodeStreamConsumers.text(child.stderr);
      child.stdin.end("hello🐟");
      NodeAssert.default.deepEqual(await exit, [7, null]);
      NodeAssert.default.deepEqual(JSON.parse(await stdout), [
        String(child.pid),
        dir,
        args,
        "lower",
        "upper",
        "hello🐟",
      ]);
      NodeAssert.default.equal(await stderr, "last diagnostic");
      NodeAssert.default.equal(forgotten, true);
      const blocked = spawnClaudeUnixProcess(
        {
          command: "/bin/sh",
          args: ["-c", "touch ran"],
          cwd: dir,
          env: {},
          signal: new AbortController().signal,
        },
        () => {
          throw Error("registration failed");
        },
      );
      NodeAssert.default.match(
        String((await NodeEvents.once(blocked, "error"))[0]),
        /registration failed/,
      );
      NodeAssert.default.equal(NodeFS.existsSync(NodePath.join(dir, "ran")), false);
    } finally {
      await NodeFSP.rm(dir, { recursive: true, force: true });
    }
  },
);

NodeTest.test(
  "reports the Unix CLI's actual exit after abort and after a forced kill",
  { skip: !linux },
  async () => {
    const { spawnClaudeUnixProcess } = await transport();
    for (const graceful of [true, false]) {
      const controller = new AbortController();
      const child = spawnClaudeUnixProcess({
        command: process.execPath,
        args: [
          "-e",
          `process.on("SIGTERM", () => { ${graceful ? "process.exit(9)" : ""} }); process.stdout.write("ready"); setInterval(() => {}, 1000);`,
        ],
        env: {},
        signal: controller.signal,
      });
      const exit = NodeEvents.once(child, "exit");
      await NodeEvents.once(child.stdout, "data");
      controller.abort();
      if (!graceful) child.kill("SIGKILL");
      NodeAssert.default.deepEqual(await exit, graceful ? [9, null] : [null, "SIGKILL"]);
    }
  },
);

NodeTest.test("Claude SDK initializes against a synthetic Unix CLI", { skip: !linux }, async () => {
  const { spawnClaudeProcessGroup } =
    await import("../../apps/server/src/orchestration-v2/Adapters/ClaudeAdapterV2.ts");
  const { query } = await import(
    NodeURL.pathToFileURL(requireServer.resolve("@anthropic-ai/claude-agent-sdk"))
  );
  const script = `
    require("node:readline").createInterface({input: process.stdin}).on("line", line => {
      const frame = JSON.parse(line);
      if (frame.request?.subtype !== "initialize") return;
      const response = {subtype:"success", request_id: frame.request_id, response:{commands:[], models:[], agents:[], output_style:"native-fixture"}};
      process.stdout.write(JSON.stringify({type:"control_response",response}) + "\\n");
    });
  `;
  let finish;
  const finished = new Promise((resolve) => {
    finish = resolve;
  });
  const q = query({
    prompt: (async function* () {
      await finished;
    })(),
    options: {
      pathToClaudeCodeExecutable: process.execPath,
      env: {},
      spawnClaudeCodeProcess: (opts) => {
        return spawnClaudeProcessGroup(
          { ...opts, command: process.execPath, args: ["-e", script], env: {} },
          undefined,
          undefined,
          undefined,
          undefined,
          () => {
            throw Error("unexpected Node launcher");
          },
          true,
        );
      },
    },
  });
  try {
    NodeAssert.default.equal((await q.initializationResult()).output_style, "native-fixture");
  } finally {
    finish();
    q.close();
  }
});

NodeTest.test(
  "stops a detached Claude tool in its user systemd scope on leader exit",
  { skip: !linux },
  async (t) => {
    const systemctl = (args) =>
      NodeChildProcess.spawnSync("systemctl", ["--user", ...args], { encoding: "utf8" });
    if (systemctl(["show-environment"]).status !== 0) return t.skip("no systemd user manager");
    const { spawnClaudeProcessGroup } =
      await import("../../apps/server/src/orchestration-v2/Adapters/ClaudeAdapterV2.ts");
    const unit = `t3-claude-native-test-${NodeCrypto.randomUUID()}.scope`;
    const script = `
    const child = require("node:child_process").spawn("/bin/sleep", ["60"], {detached:true, stdio:"ignore"});
    process.stdout.write(JSON.stringify([child.pid, require("node:fs").readFileSync("/proc/"+child.pid+"/cgroup","utf8")]));
    child.unref();
  `;
    const environment = Object.fromEntries(
      ["PATH", "XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"]
        .filter((k) => process.env[k])
        .map((k) => [k, process.env[k]]),
    );
    let stopped;
    try {
      const child = spawnClaudeProcessGroup(
        {
          command: "/usr/bin/systemd-run",
          args: [
            "--user",
            "--scope",
            "--quiet",
            "--unit",
            unit,
            "--",
            process.execPath,
            "-e",
            script,
          ],
          env: environment,
          signal: new AbortController().signal,
        },
        () => {
          stopped = systemctl(["stop", unit]);
        },
        undefined,
        undefined,
        undefined,
        () => {
          throw Error("unexpected Node launcher");
        },
        true,
      );
      const exit = NodeEvents.once(child, "exit");
      const output = NodeStreamConsumers.text(child.stdout);
      NodeAssert.default.deepEqual(await exit, [0, null]);
      NodeAssert.default.equal(stopped.status, 0, stopped.stderr);
      const [pid, group] = JSON.parse(await output);
      NodeAssert.default.ok(group.includes(unit), group);
      const stat = await NodeFSP.readFile(`/proc/${pid}/stat`, "utf8").catch(() => "");
      NodeAssert.default.ok(
        !stat || stat.split(") ").at(-1).startsWith("Z "),
        "detached tool remained alive after scope cleanup",
      );
    } finally {
      systemctl(["stop", unit]);
    }
  },
);

NodeTest.test(
  "the Unix watcher kills a TERM-resistant CLI after the hosting server dies",
  { skip: !linux, timeout: 20000 },
  async () => {
    const { claudeGroupArgs } = await transport();
    const dir = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-claude-crash-"));
    const ownerScript = `
    (async () => {
      const addon = require(process.argv[1]);
      const args = JSON.parse(process.argv[2]);
      const child = process.env.T3CODE_RUST_CLAUDE_WATCHDOG
        ? await addon.spawnClaudeWatchedProcess(process.env.T3CODE_RUST_CLAUDE_WATCHDOG, ["__claude-watch-exec", ...args.slice(3)], {})
        : await addon.spawnClaudeUnixProcess(args, {});
      child.releaseClaudeGate();
      process.stdout.write(await child.readStdout());
      await child.wait();
    })().catch(err=>{console.error(err);process.exitCode=1});
  `;
    const args = claudeGroupArgs({
      command: "/bin/sh",
      args: ["-c", "trap '' TERM; echo $$; exec sleep 60"],
      cwd: dir,
    });
    const owner = NodeChildProcess.spawn(
      process.execPath,
      ["-e", ownerScript, process.env.T3CODE_RUST_WEBSOCKET_TICKET, JSON.stringify(args)],
      { stdio: ["ignore", "pipe", "inherit"] },
    );
    let pid;
    try {
      const [chunk] = await NodeEvents.once(owner.stdout, "data");
      pid = Number(String(chunk).trim());
      NodeAssert.default.ok(pid > 1);
      if (process.env.T3CODE_RUST_CLAUDE_WATCHDOG) {
        const children = await NodeFSP.readFile(`/proc/${pid}/task/${pid}/children`, "utf8");
        const [watcher] = children.trim().split(/\s+/);
        NodeAssert.default.equal(
          await NodeFSP.realpath(`/proc/${watcher}/exe`),
          await NodeFSP.realpath(process.env.T3CODE_RUST_CLAUDE_WATCHDOG),
        );
      }
      const dead = NodeEvents.once(owner, "exit");
      owner.kill("SIGKILL");
      await dead;
      for (let retry = 0; retry < 100; retry++) {
        const stat = await NodeFSP.readFile(`/proc/${pid}/stat`, "utf8").catch(() => "");
        if (!stat || stat.split(") ").at(-1).startsWith("Z ")) {
          pid = undefined;
          return;
        }
        await NodeTimersPromises.setTimeout(100);
      }
      NodeAssert.default.fail("CLI remained alive after losing its server");
    } finally {
      owner.kill("SIGKILL");
      if (pid > 1) {
        try {
          process.kill(-pid, "SIGKILL");
        } catch {}
      }
      await NodeFSP.rm(dir, { recursive: true, force: true });
    }
  },
);
