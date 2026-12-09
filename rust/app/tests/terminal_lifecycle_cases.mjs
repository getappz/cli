import * as NodeAssert from "node:assert/strict";
import * as NodeFSP from "node:fs/promises";
import * as NodePath from "node:path";
import * as NodeTimersPromises from "node:timers/promises";

export async function terminalLifecycleCases({ rpc, success, workspace }) {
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
        marker: process.env.T3_PARITY_TERMINAL_MARKER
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
  const open = () =>
    success("terminal.open", {
      ...ids,
      cwd: workspace,
      cols: 90,
      rows: 24,
      env: {
        NODE_OPTIONS: `--require "${shell.split(NodePath.sep).join("/")}"`,
        T3_PARITY_TERMINAL_MARKER: "disposable",
      },
    });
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
    NodeAssert.equal(listener.marker, "disposable");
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

    const removed = await watchMetadata((event) => event.type === "remove");
    await success("terminal.close", { ...ids, deleteHistory: true });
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
  } finally {
    await rpc("terminal.close", { ...ids, deleteHistory: true });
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
  ];
}
