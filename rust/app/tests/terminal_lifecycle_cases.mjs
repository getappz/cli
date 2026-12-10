import * as NodeAssert from "node:assert/strict";
import * as NodeFSP from "node:fs/promises";
import * as NodePath from "node:path";
import * as NodeTimersPromises from "node:timers/promises";

import { ghosttyReplayCases } from "./ghostty_replay_cases.mjs";

export async function terminalLifecycleCases({ base, rpc, success, workspace, ghostty }) {
  await success("server.reportClientActivity", {
    clientId: "terminal-parity",
    clientKind: "desktop-renderer",
    visible: true,
    focused: true,
    recentlyInteracted: true,
    appState: "active",
    scopes: [],
    ttlMs: 60_000,
    observedAt: new Date().toISOString(),
  });
  const ids = { threadId: "terminal-parity-thread", terminalId: "term-1" };
  await success("projects.mutate", {
    type: "project.create",
    commandId: "terminal-parity-project",
    projectId: "terminal-parity-project",
    title: "Terminal parity",
    workspaceRoot: workspace,
  });
  await success("orchestration.launchThread", {
    commandId: "terminal-parity-launch",
    projectId: "terminal-parity-project",
    threadId: ids.threadId,
    title: "Terminal parity",
    modelSelection: { instanceId: "codex", model: "gpt-5.4" },
    runtimeMode: "full-access",
    interactionMode: "default",
    workspaceStrategy: { type: "root" },
  });
  const script = NodePath.join(workspace, "listener.cjs");
  const ready = NodePath.join(workspace, "listener.json");
  const shell = NodePath.join(workspace, "fixture-shell.cjs");
  const launcher = NodePath.join(workspace, "launcher.cjs");
  // Node treats a same-name leaf child of a shell as a prompt helper.
  await NodeFSP.writeFile(
    launcher,
    `require("node:child_process").spawn(process.execPath, [${JSON.stringify(script)}], {
      stdio: "ignore"
    }).once("exit", (code) => { process.exitCode = code ?? 1; });`,
  );
  await NodeFSP.writeFile(
    shell,
    `
    const child = require("node:child_process");
    let input = "";
    process.stdin.on("data", (data) => {
      input += data.toString();
      if (!input.includes("fixture-start")) return;
      input = "";
      console.log("fixture-history-marker");
      const env = { ...process.env };
      delete env.NODE_OPTIONS;
      child.spawn(process.execPath, [${JSON.stringify(launcher)}], { stdio: "ignore", env }).unref();
    });
    console.log("fixture-shell-ready");
  `,
  );
  await NodeFSP.writeFile(
    script,
    `const server = require("node:http").createServer((_, response) =>
      response.writeHead(200, { "content-type": "text/html" }).end("<title>fixture</title>")
    );
    server.listen(0, "127.0.0.1", () =>
      require("node:fs").writeFileSync(${JSON.stringify(ready)}, JSON.stringify({
        port: server.address().port, pid: process.pid, cwd: process.cwd(),
        marker: process.env.T3_PARITY_TERMINAL_MARKER,
        codexHome: process.env.CODEX_HOME, grokHome: process.env.GROK_HOME
      }))
    );
    setTimeout(() => server.close(), 60_000).unref();`,
  );
  const until = async (read) => {
    const deadline = Date.now() + 12_000;
    for (;;) {
      const value = await read();
      if (value) return value;
      NodeAssert.ok(Date.now() < deadline, "Terminal fixture did not reach the expected state");
      await NodeTimersPromises.setTimeout(100);
    }
  };
  const waitForExit = (pid) =>
    until(() => {
      try {
        process.kill(pid, 0);
        return false;
      } catch (error) {
        if (error.code === "ESRCH") return true;
        throw error;
      }
    });
  const launch = {
    ...ids,
    cwd: workspace,
    providerInstanceId: "fixture-provider",
    cols: 90,
    rows: 24,
    env: {
      NODE_OPTIONS: `--require "${shell.split(NodePath.sep).join("/")}"`,
      T3_PARITY_TERMINAL_MARKER: "disposable",
    },
  };
  const open = (changes = {}) => success("terminal.open", { ...launch, ...changes });
  async function watchMetadata(predicate) {
    const ready = Promise.withResolvers();
    const change = rpc("subscribeTerminalMetadata", {}, (event) => {
      if (event.type === "snapshot") ready.resolve();
      return predicate(event);
    });
    change.catch(ready.reject);
    await ready.promise;
    return { change };
  }
  const metadata = await watchMetadata(
    (event) => event.type === "upsert" && event.terminal.status === "running",
  );
  const first = await open();
  try {
    NodeAssert.equal(first.status, "running");
    NodeAssert.ok(Number.isInteger(first.pid) && first.pid > 0);
    NodeAssert.equal((await open()).pid, first.pid);
    NodeAssert.equal(first.cwd, workspace);
    NodeAssert.equal(first.cols, 90);
    NodeAssert.equal(first.rows, 24);
    await success("terminal.resize", { ...ids, cols: 96, rows: 28 });
    const attached = await rpc("terminal.attach", ids, true);
    NodeAssert.equal(attached.type, "snapshot");
    NodeAssert.equal(attached.snapshot.pid, first.pid);
    NodeAssert.equal(attached.snapshot.cols, 96);
    NodeAssert.equal(attached.snapshot.rows, 28);

    const staleWrite = await rpc("terminal.write", {
      ...ids,
      data: "fixture-start\r",
      expectedPid: first.pid + 1,
    });
    NodeAssert.equal(staleWrite._tag, "Failure");
    NodeAssert.match(JSON.stringify(staleWrite), /TerminalProcessChangedError/);

    const upsert = await metadata.change;
    NodeAssert.equal(upsert.terminal.pid, first.pid);
    NodeAssert.equal(upsert.terminal.terminalId, ids.terminalId);

    const missing = await rpc("terminal.open", { ...ids, cwd: NodePath.join(workspace, "absent") });
    NodeAssert.equal(missing._tag, "Failure");
    NodeAssert.match(JSON.stringify(missing), /TerminalCwdNotFoundError/);

    let shellState;
    const observed = await until(async () => {
      const result = await rpc("terminal.observe", ids, true);
      shellState = result;
      NodeAssert.equal(result.type, "snapshot");
      NodeAssert.equal(result.snapshot.pid, first.pid);
      return result.snapshot.history.includes("fixture-shell-ready") ? result : null;
    }).catch((error) => {
      throw new Error("Waiting for fake shell: " + JSON.stringify(shellState), { cause: error });
    });
    NodeAssert.match(observed.snapshot.history, /fixture-shell-ready/);

    await success("terminal.write", { ...ids, data: "fixture-start\r" });
    const listener = await until(() =>
      NodeFSP.readFile(ready, "utf8").then(JSON.parse, (error) => {
        if (error.code === "ENOENT") return null;
        throw error;
      }),
    ).catch(async (error) => {
      const state = await rpc("terminal.observe", ids, true);
      throw new Error(JSON.stringify(state), { cause: error });
    });
    NodeAssert.notEqual(listener.pid, first.pid);
    NodeAssert.equal(listener.cwd, workspace);
    NodeAssert.equal(listener.marker, "from-provider");
    NodeAssert.equal(listener.codexHome, NodePath.join(base, "codex-shadow"));
    NodeAssert.equal(listener.grokHome, NodePath.join(base, "fixture-grok"));
    const unknown = await rpc("terminal.open", {
      ...launch,
      providerInstanceId: "missing-instance",
    });
    NodeAssert.match(JSON.stringify(unknown), /TerminalProviderInstanceNotFoundError/);
    const url = `http://127.0.0.1:${listener.port}/`;
    const discovered = await rpc("subscribeDiscoveredLocalServers", {}, (snapshot) =>
      snapshot.servers.some(({ pid, terminal }) => pid === listener.pid && terminal),
    );
    NodeAssert.equal(discovered.configuredUrlProbing, true);
    const owner = discovered.servers.find(({ pid }) => pid === listener.pid);
    NodeAssert.deepEqual(owner.terminal, ids);
    NodeAssert.equal(owner.agent ?? null, null);

    const liveResponse = await fetch(url);
    NodeAssert.equal(liveResponse.status, 200);
    await liveResponse.body.cancel();

    NodeAssert.equal(
      (await rpc("terminal.attach", { ...launch, stopOnSettle: true }, true)).snapshot.pid,
      first.pid,
    );
    NodeAssert.equal((await open({ stopOnSettle: false })).pid, first.pid);
    NodeAssert.equal(
      (await rpc("terminal.attach", { ...launch, stopOnSettle: true, resume: true }, true)).snapshot
        .pid,
      first.pid,
    );
    const settle = (commandId) =>
      success("orchestration.dispatchCommand", {
        type: "thread.settle",
        commandId,
        threadId: ids.threadId,
      });
    const managedId = "managed-terminal";
    const managed = await rpc(
      "terminal.attach",
      {
        ...launch,
        terminalId: managedId,
        stopOnSettle: true,
      },
      true,
    );
    NodeAssert.equal(managed.snapshot.status, "running");
    const settled = await watchMetadata(
      (event) => event.type === "remove" && event.terminalId === managedId,
    );
    await settle("terminal-parity-settle");
    await settled.change;
    const resumedClosed = await rpc(
      "terminal.attach",
      {
        ...launch,
        terminalId: managedId,
        stopOnSettle: true,
        resume: true,
      },
      true,
    );
    NodeAssert.equal(resumedClosed.type, "closed");
    NodeAssert.equal((await rpc("terminal.observe", ids, true)).snapshot.pid, first.pid);
    await success("orchestration.dispatchCommand", {
      type: "thread.unsettle",
      commandId: "terminal-parity-unsettle",
      threadId: ids.threadId,
      reason: "user",
    });
    NodeAssert.equal(
      (await rpc("terminal.attach", { ...ids, stopOnSettle: true }, true)).snapshot.pid,
      first.pid,
    );

    const removed = await watchMetadata((event) => event.type === "remove");
    await settle("terminal-parity-settle-again");
    const { threadId, terminalId } = await removed.change;
    NodeAssert.deepEqual({ threadId, terminalId }, ids);
    const closed = await rpc("subscribeTerminalMetadata", {}, true);
    NodeAssert.deepEqual(closed.terminals, []);
    await until(() =>
      fetch(url).then(
        (response) => response.body.cancel().then(() => false),
        () => true,
      ),
    );
    const history = NodePath.join(
      base,
      "userdata",
      "logs",
      "terminals",
      `terminal_${Buffer.from(ids.threadId).toString("base64url")}.log`,
    );
    NodeAssert.match(await NodeFSP.readFile(history, "utf8"), /fixture-history-marker/);
    const reopened = await open();
    NodeAssert.match(reopened.history, /fixture-history-marker/);
    await success("terminal.close", { ...ids, deleteHistory: true });
    await waitForExit(reopened.pid);
    await NodeAssert.rejects(NodeFSP.access(history), { code: "ENOENT" });
    const afterDelete = await open();
    NodeAssert.doesNotMatch(afterDelete.history, /fixture-history-marker/);
    await success("terminal.close", { ...ids, deleteHistory: true });
    await waitForExit(afterDelete.pid);

    if (ghostty) {
      return await ghosttyReplayCases(history, open, async ({ pid }) => {
        await success("terminal.close", { ...ids, deleteHistory: true });
        await waitForExit(pid);
      });
    }

    const reset =
      "\x1b[?1049h\x1b[<100u\x1b[=0;1u\x1b[?1049l" +
      "\x1b[?1;9;66;67;1000;1002;1003;1004;1005;1006;1015;2004l" +
      "\x1b[?25;1035;1036h\x1b[<100u\x1b[=0;1u\x1b[>4m";
    const display = "main\x1b[2J\x1b[3;4H\x1b[4 q\x1b[32m\x1b]0;title\x07";
    for (const mode of [47, 1047, 1049, null]) {
      const inherited =
        display +
        (mode === null ? "" : `\x1b[?${mode}halt`) +
        "\x1b[?1004;2004h\x1b[?25l\x1b[>3u\x1b[>4;2m";
      await NodeFSP.writeFile(history, inherited);
      const cold = await open();
      NodeAssert.ok(
        cold.history.startsWith(inherited + (mode === null ? "" : `\x1b7\x1b[?${mode}l`) + reset),
        `Cold replay must preserve display controls and neutralize inherited modes (screen ${mode})`,
      );
      await success("terminal.close", { ...ids, deleteHistory: true });
      await waitForExit(cold.pid);
    }

    const oversizedTitle = "\x1b]0;" + "cut-control".repeat(50_000);
    const bounded = [
      [oversizedTitle + "\x07" + display, display + reset],
      ["discard-line\n".repeat(5_000) + display, "discard-line\n".repeat(4_999) + display + reset],
      [oversizedTitle, null],
    ];
    for (const [inherited, expected] of bounded) {
      await NodeFSP.writeFile(history, inherited);
      const cold = await open();
      NodeAssert.doesNotMatch(cold.history, /cut-control/);
      if (expected !== null) {
        NodeAssert.ok(
          cold.history.startsWith(expected),
          "Cold replay must start at a safe boundary",
        );
      }
      await success("terminal.close", { ...ids, deleteHistory: true });
      await waitForExit(cold.pid);
    }
  } finally {
    await rpc("terminal.close", { threadId: ids.threadId, deleteHistory: true });
  }
  return [
    "open-reuse",
    "attach-resize",
    "stale-pid-write",
    "cwd-error",
    "metadata-upsert-remove",
    "observe",
    "descendant-owner",
    "dispose",
    "provider-environment-selection",
    "unknown-provider-error",
    "settle-and-resumed-opt-out",
    "retained-and-deleted-history",
    "cold-display-and-inherited-input-modes",
    "bounded-cold-history",
  ];
}
