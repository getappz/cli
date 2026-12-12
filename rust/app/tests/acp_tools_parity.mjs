// Runs one ACP turn full of tool calls on the Node server and on the Rust server, against the
// same stand-in agent, and compares the work items each stored.
//   node rust/app/tests/acp_tools_parity.mjs rust/app/target/debug/appz-code[.exe]
import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeEvents from "node:events";
import * as NodeFS from "node:fs";
import * as NodeNet from "node:net";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import * as NodeTimersPromises from "node:timers/promises";
import * as NodeURL from "node:url";

const [build] = process.argv.slice(2);
NodeAssert.ok(build, "Pass the Rust server binary");
const here = (path) => NodeURL.fileURLToPath(new URL(path, import.meta.url));
const scratch = NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "t3-acp-tools-"));

async function run(executable, prefix, name) {
  const home = NodePath.join(scratch, name);
  const cwd = NodePath.join(home, "workspace");
  NodeFS.mkdirSync(cwd, { recursive: true });
  NodeFS.mkdirSync(NodePath.join(home, "userdata"));
  NodeFS.writeFileSync(
    NodePath.join(home, "userdata", "settings.json"),
    JSON.stringify({
      // The native server runs local ACP agents only supervised.
      defaultRuntimeMode: "approval-required",
      providerInstances: {
        fake: {
          driver: "acpRegistry",
          enabled: true,
          config: {
            source: "local",
            commandPath: process.execPath,
            commandArgs: [here("./fixtures/acp_tools_peer.mjs")],
          },
        },
      },
    }),
  );
  const env = {
    ...Object.fromEntries(
      Object.entries(process.env).filter(([key]) =>
        /^(PATH|SYSTEMROOT|WINDIR|SYSTEMDRIVE|COMSPEC|PATHEXT|TEMP|TMP|TMPDIR)$/i.test(key),
      ),
    ),
    HOME: home,
    USERPROFILE: home,
    T3CODE_HOME: home,
    NO_COLOR: "1",
    CI: "1",
    T3CODE_TELEMETRY_ENABLED: "false",
  };
  const cli = (...args) =>
    NodeChildProcess.execFileSync(executable, [...prefix, ...args], {
      env,
      cwd,
      encoding: "utf8",
      timeout: 45_000,
      windowsHide: true,
    });
  const reservation = NodeNet.createServer().listen(0, "127.0.0.1");
  await NodeEvents.once(reservation, "listening");
  const { port } = reservation.address();
  await new Promise((done) => reservation.close(done));
  const child = NodeChildProcess.spawn(
    executable,
    [
      ...prefix,
      "serve",
      "--host",
      "127.0.0.1",
      "--port",
      String(port),
      "--no-browser",
      "--dev-url",
      "http://127.0.0.1:1",
    ],
    { env, cwd, stdio: ["ignore", "pipe", "pipe"], windowsHide: true },
  );
  const closed = NodeEvents.once(child, "close");
  let logs = "";
  for (const stream of [child.stdout, child.stderr]) {
    stream.setEncoding("utf8").on("data", (chunk) => {
      logs = (logs + chunk).slice(-8000);
    });
  }
  try {
    const deadline = Date.now() + 90_000;
    for (;;) {
      const response = await fetch(`http://127.0.0.1:${port}/.well-known/t3/environment`, {
        signal: AbortSignal.timeout(1000),
      }).catch(() => null);
      await response?.body?.cancel();
      if (response?.ok) break;
      NodeAssert.ok(child.exitCode === null && Date.now() < deadline, logs || "No server");
      await NodeTimersPromises.setTimeout(100);
    }
    cli("project", "add", cwd);
    const started = JSON.parse(
      cli(
        "thread",
        "start",
        cwd,
        "use your tools",
        "--provider",
        "fake",
        "--model",
        "default",
        "--json",
      ),
    );
    using db = new NodeSqlite.DatabaseSync(NodePath.join(home, "userdata", "statev2.sqlite"), {
      readOnly: true,
    });
    db.exec("PRAGMA busy_timeout=5000");
    const status = db.prepare("SELECT status FROM orchestration_v2_projection_runs WHERE run_id=?");
    const end = Date.now() + 60_000;
    let current;
    while ((current = status.get(started.runId)?.status) !== "completed") {
      NodeAssert.ok(current !== "failed" && Date.now() < end, `${name} turn ${current}\n${logs}`);
      await NodeTimersPromises.setTimeout(50);
    }
    const items = db
      .prepare(
        `SELECT i.payload_json AS item, n.kind, n.status AS nodeStatus
         FROM orchestration_v2_projection_turn_items i
         LEFT JOIN orchestration_v2_projection_nodes n ON n.node_id=i.node_id
         WHERE i.run_id=? AND i.type IN
           ('assistant_message','command_execution','file_change','file_search','web_search','dynamic_tool')
         ORDER BY i.ordinal`,
      )
      .all(started.runId);
    const stored = items.map(({ item, kind, nodeStatus }) => {
      const {
        id: _id,
        threadId: _threadId,
        runId: _runId,
        nodeId: _nodeId,
        providerThreadId,
        providerTurnId,
        ordinal: _ordinal,
        startedAt,
        completedAt,
        updatedAt: _updatedAt,
        messageId: _messageId,
        nativeItemRef,
        ...rest
      } = JSON.parse(item);
      if (rest.type === "assistant_message") return { type: rest.type, text: rest.text };
      return {
        ...rest,
        nativeId: nativeItemRef?.nativeId,
        node: `${kind}:${nodeStatus}`,
        linked: Boolean(providerThreadId && providerTurnId),
        timed: Boolean(startedAt && completedAt),
      };
    });
    // Node also shows its workspace preparation as a command with no native id.
    return stored.filter((item) => item.type === "assistant_message" || item.nativeId);
  } finally {
    child.kill();
    await closed;
  }
}

try {
  const original = [here("../../../apps/server/src/bin.ts")];
  const node = await run(process.execPath, original, "node");
  const rust = await run(NodePath.resolve(build), [], "rust");
  const tools = (items) => items.filter((item) => item.nativeId);
  NodeAssert.equal(tools(node).length, 25, `Node stored ${tools(node).length} tool items`);
  NodeAssert.deepEqual(tools(rust), tools(node));
  // Replies and tool calls keep their order.
  const order = (items) => items.map((item) => item.nativeId ?? item.text);
  NodeAssert.deepEqual(order(rust), order(node));
  console.log(`ok: ${tools(node).length} tool items match`);
} finally {
  await NodeFS.promises
    .rm(scratch, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 })
    .catch((error) => {
      if (error.code !== "EBUSY" && error.code !== "EPERM") throw error;
    });
}
