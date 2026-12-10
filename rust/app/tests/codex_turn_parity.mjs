import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeEvents from "node:events";
import * as NodeFS from "node:fs";
import * as NodeNet from "node:net";
import * as NodeOS from "node:os";
import * as NodeSqlite from "node:sqlite";
import * as NodePath from "node:path";
import * as NodeTimersPromises from "node:timers/promises";
import * as NodeURL from "node:url";
import { checkQueueSteering } from "./queue_steering_cases.mjs";

const queue = process.argv.includes("--queue");
const forceStop = process.argv.includes("--force-stop");
const [build] = process.argv.slice(2).filter((arg) => !arg.startsWith("--"));
const original = NodeURL.fileURLToPath(new URL("../../../apps/server/src/bin.ts", import.meta.url));
const peer = NodeURL.fileURLToPath(
  new URL(
    queue ? "./fixtures/queue_steering_peer.mjs" : "./fixtures/codex_turn_peer.mjs",
    import.meta.url,
  ),
);
const scratch = NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "t3-codex-turn-"));
const cwd = NodePath.join(scratch, "workspace");
NodeFS.mkdirSync(cwd);
const home = NodePath.join(scratch, "home");
NodeFS.mkdirSync(NodePath.join(home, "userdata"), { recursive: true });
const trace = NodePath.join(scratch, "trace.jsonl");
NodeFS.writeFileSync(trace, "");
const gate = NodePath.join(scratch, "release");
const startTool = NodePath.join(scratch, "start-tool");
const provider = NodePath.join(scratch, "codex" + NodePath.extname(process.execPath));
const launcher = NodePath.join(scratch, "launcher.rs");
NodeFS.writeFileSync(
  launcher,
  `fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--version") {
        println!("codex-cli 0.159.0");
        return;
    }
    if args.first().map(String::as_str) != Some("app-server") {
        eprintln!("fixture requires codex app-server");
        std::process::exit(42);
    }
    let status = std::process::Command::new(std::env::var_os("T3_CODEX_TURN_NODE").unwrap())
        .arg(std::env::var_os("T3_CODEX_TURN_PEER").unwrap()).status().unwrap();
    std::process::exit(status.code().unwrap_or(1));
}`,
);
NodeChildProcess.execFileSync("rustc", [launcher, "-o", provider]);
const siblingProvider = NodePath.join(
  scratch,
  "codex-sibling" + NodePath.extname(process.execPath),
);
if (forceStop) NodeFS.copyFileSync(provider, siblingProvider);
const env = {
  ...Object.fromEntries(
    Object.entries(process.env).filter(([key]) =>
      /^(PATH|SYSTEMROOT|WINDIR|SYSTEMDRIVE|COMSPEC|PATHEXT|TEMP|TMP|TMPDIR)$/i.test(key),
    ),
  ),
  HOME: home,
  USERPROFILE: home,
  T3CODE_HOME: home,
  CODEX_HOME: NodePath.join(home, "codex"),
  PATH: scratch + NodePath.delimiter + process.env.PATH,
  NO_COLOR: "1",
  CI: "1",
  T3CODE_TELEMETRY_ENABLED: "false",
  ...(forceStop ? { T3_CODEX_FORCE_STOP: "1" } : {}),
  T3_CODEX_TURN_NODE: process.execPath,
  T3_CODEX_TURN_PEER: peer,
  T3_CODEX_TURN_TRACE: trace,
  T3_CODEX_TURN_GATE: gate,
  T3_CODEX_START_TOOL: startTool,
};
const fallback = NodePath.join(scratch, "fallback.log");
if (build) {
  NodeFS.writeFileSync(fallback, "");
  env.RUST_ANYTHING_FALLBACK_LOG = fallback;
  env.T3_OBSCURA_EXE = provider;
}
NodeFS.writeFileSync(
  NodePath.join(home, "userdata", "settings.json"),
  JSON.stringify({
    defaultRuntimeMode: "approval-required",
    ...(forceStop
      ? {
          providerInstances: {
            "codex-sibling": {
              driver: "codex",
              enabled: true,
              config: { binaryPath: siblingProvider },
            },
          },
        }
      : {}),
  }),
);
const executable = build ? NodePath.resolve(build) : process.execPath;
const prefix = build ? [] : [original];
const cli = (...args) =>
  JSON.parse(
    NodeChildProcess.execFileSync(executable, [...prefix, ...args, "--json"], {
      env,
      cwd,
      encoding: "utf8",
      timeout: 45_000,
      windowsHide: true,
    }),
  );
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
  {
    env,
    cwd,
    stdio: ["ignore", "pipe", "pipe"],
    windowsHide: true,
  },
);
const closed = NodeEvents.once(child, "close");
const origin = `http://127.0.0.1:${port}`;
let logs = "";
for (const stream of [child.stdout, child.stderr]) {
  stream.setEncoding("utf8").on("data", (chunk) => {
    logs = (logs + chunk).slice(-4000);
  });
}
try {
  const deadline = Date.now() + 90_000;
  while (true) {
    const response = await fetch(`${origin}/.well-known/t3/environment`, {
      signal: AbortSignal.timeout(1000),
    }).catch(() => null);
    await response?.body?.cancel();
    if (response?.ok) break;
    NodeAssert.default.ok(
      child.exitCode === null && Date.now() < deadline,
      logs || "Server did not start",
    );
    await NodeTimersPromises.setTimeout(100);
  }
  NodeChildProcess.execFileSync(executable, [...prefix, "project", "add", cwd], {
    env,
    cwd,
    timeout: 45000,
  });
  using db = new NodeSqlite.DatabaseSync(NodePath.join(home, "userdata", "statev2.sqlite"), {
    readOnly: true,
  });
  db.exec("PRAGMA busy_timeout=5000");
  const status = (runId) =>
    db.prepare("SELECT status FROM orchestration_v2_projection_runs WHERE run_id=?").get(runId)
      ?.status;
  let observation;
  async function waitFor(read, label) {
    const end = Date.now() + 20_000;
    for (;;) {
      const value = read();
      if (value) return value;
      NodeAssert.default.ok(Date.now() < end, `${label}\n${JSON.stringify(observation)}\n${logs}`);
      await NodeTimersPromises.setTimeout(30);
    }
  }
  if (queue) {
    await checkQueueSteering({ build, cli, cwd, gate, home, status, trace, waitFor });
    if (build) NodeAssert.default.equal(NodeFS.readFileSync(fallback, "utf8"), "");
  } else if (forceStop) {
    await checkForceStop(db, status, waitFor);
    if (build) NodeAssert.default.equal(NodeFS.readFileSync(fallback, "utf8"), "");
  } else {
    await checkTurn(db, status, waitFor, (value) => {
      observation = value;
    });
  }
} finally {
  NodeFS.writeFileSync(startTool, "");
  NodeFS.writeFileSync(gate, "");
  child.kill();
  await closed;
  await NodeFS.promises
    .rm(scratch, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 })
    .catch((error) => {
      if (error.code !== "EBUSY" && error.code !== "EPERM") throw error;
    });
}

async function checkTurn(db, status, waitFor, observe) {
  const fresh = cli(
    "thread",
    "start",
    cwd,
    "parity first",
    "--provider",
    "codex",
    "--model",
    "gpt-5.6-luna",
  );
  const text = await waitFor(() => {
    NodeAssert.default.notEqual(
      status(fresh.runId),
      "failed",
      "Fresh turn failed before app-server progress",
    );
    return db
      .prepare(`SELECT json_extract(payload_json,'$.text') AS text
      FROM orchestration_v2_projection_turn_items WHERE run_id=? AND type='assistant_message' AND status='running'`)
      .get(fresh.runId)?.text;
  }, "Assistant delta did not reach the projection");
  NodeAssert.default.equal(text, "Codex ");
  NodeFS.writeFileSync(startTool, "");
  const commandItem = () =>
    db
      .prepare(`SELECT status,json_extract(payload_json,'$.output') AS output
    FROM orchestration_v2_projection_turn_items WHERE run_id=? AND type='command_execution'
    AND json_extract(payload_json,'$.input')='echo fixture'`)
      .get(fresh.runId);
  const progress = await waitFor(() => {
    const command = commandItem();
    observe(command);
    if (command?.status === "running" && (!build || command.output === "fixture\n")) {
      return { text, tool: "running" };
    }
  }, "Running command did not reach the projection");
  NodeFS.writeFileSync(gate, "");
  await waitFor(() => status(fresh.runId) === "completed", "Fresh turn did not complete");
  const tool = commandItem();
  NodeAssert.default.equal(tool?.status, "completed");
  NodeAssert.default.equal(tool?.output, "fixture\n");
  const resumed = cli("thread", "send", fresh.threadId, "parity resumed", "--wait");
  const cancelled = cli("thread", "send", fresh.threadId, "parity cancel");
  const requests = () =>
    NodeFS.readFileSync(trace, "utf8").trim().split("\n").filter(Boolean).map(JSON.parse);
  await waitFor(
    () => requests().some(({ prompt }) => prompt === "parity cancel"),
    "Cancel turn did not start",
  );

  const stopped = await rpc("orchestration.dispatchCommand", {
    type: "run.interrupt",
    commandId: "fixture-interrupt",
    threadId: fresh.threadId,
    runId: cancelled.runId,
  });
  NodeAssert.default.equal(stopped._tag, "Success", JSON.stringify(stopped));
  const interrupt = await waitFor(
    () => requests().find(({ method }) => method === "turn/interrupt"),
    "Codex did not receive turn/interrupt",
  );
  await waitFor(() => status(cancelled.runId) === "interrupted", "Cancellation did not settle");
  const calls = requests();
  const native = calls.filter(({ method }) => method === "turn/start");
  NodeAssert.default.equal(native.length, 3);
  NodeAssert.default.equal(new Set(native.map(({ threadId }) => threadId)).size, 1);
  NodeAssert.default.equal(calls.filter(({ method }) => method === "thread/start").length, 1);
  NodeAssert.default.ok(
    calls
      .filter(({ method }) => method === "thread/resume")
      .every(({ threadId }) => threadId === native[0].threadId),
  );
  if (build) {
    NodeAssert.default.equal(new Set(native.map(({ pid }) => pid)).size, 1);
    const opened = calls.filter(({ method }) => ["thread/start", "thread/resume"].includes(method));
    NodeAssert.default.deepEqual(
      opened.map(({ deliveryRun }) => deliveryRun),
      [fresh.runId, resumed.runId, cancelled.runId],
    );
    NodeAssert.default.deepEqual(
      opened.map(({ previewStatus }) => previewStatus),
      [200, 200, 200],
    );
    NodeAssert.default.deepEqual(
      opened.map(({ previousPreviewStatus }) => previousPreviewStatus),
      [undefined, 401, 401],
    );
    const recovered = cli("thread", "send", fresh.threadId, "parity resumed", "--wait");
    NodeAssert.default.equal(status(recovered.runId), "completed");
    NodeAssert.default.notEqual(
      requests()
        .filter(({ method }) => method === "turn/start")
        .at(-1).pid,
      native[0].pid,
    );
  }
  NodeAssert.default.equal(interrupt.threadId, native[0].threadId);
  NodeAssert.default.equal(interrupt.turnId, "12345678-1234-4abc-8123-123456789ab2");
  const replies = db
    .prepare(`SELECT json_extract(payload_json,'$.text') AS text
    FROM orchestration_v2_projection_turn_items WHERE run_id IN (?,?) AND type='assistant_message'
    ORDER BY ordinal`)
    .all(fresh.runId, resumed.runId)
    .map(({ text }) => text);
  NodeAssert.default.deepEqual(replies, ["Codex parity", "Codex parity"]);
  if (build)
    NodeAssert.default.equal(NodeFS.readFileSync(fallback, "utf8"), "", "Rust delegated to Node");
  const outcome = {
    statuses: [status(fresh.runId), resumed.status, status(cancelled.runId)],
    prompts: native.map(({ prompt }) => prompt),
    progress,
    toolOutput: tool.output,
    replies,
    interrupt,
  };
  const expected = JSON.parse(
    NodeFS.readFileSync(new URL("./fixtures/codex_turn_oracle.json", import.meta.url)),
  );
  NodeAssert.default.deepEqual(outcome, expected);
  console.log(JSON.stringify(outcome, null, 2));
}

async function rpc(tag, payload, scope = "orchestration:operate") {
  const pair = NodeChildProcess.execFileSync(executable, [...prefix, "pair", "--scope", scope], {
    env,
    cwd,
    encoding: "utf8",
    timeout: 30_000,
  });
  const credential = /^Token: (.+)$/m.exec(pair)?.[1];
  NodeAssert.default.ok(credential);
  const session = await fetch(`${origin}/api/auth/browser-session`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ credential }),
  });
  NodeAssert.default.equal(session.status, 200);
  const cookie = session.headers.getSetCookie()[0].split(";", 1)[0];
  await session.body.cancel();
  const ticket = await fetch(`${origin}/api/auth/websocket-ticket/rpc`, {
    method: "POST",
    headers: { cookie },
  });
  NodeAssert.default.equal(ticket.status, 200);
  const { ticket: wsTicket } = await ticket.json();
  const socket = new WebSocket(
    `ws://127.0.0.1:${port}/ws?orchestrationProtocol=2&wsTicket=${encodeURIComponent(wsTicket)}`,
  );
  try {
    await NodeEvents.once(socket, "open", { signal: AbortSignal.timeout(5000) });
    const signal = AbortSignal.timeout(10_000);
    const messages = NodeEvents.on(socket, "message", { signal });
    socket.send(JSON.stringify({ _tag: "Request", id: "request", tag, headers: [], payload }));
    for await (const [event] of messages) {
      const frame = JSON.parse(event.data);
      if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
      if (frame._tag === "Exit" && frame.requestId === "request") return frame.exit;
    }
  } finally {
    socket.close();
  }
}

async function checkForceStop(db, status, waitFor) {
  const assert = NodeAssert.default;
  const descriptor = await (await fetch(origin + "/.well-known/t3/environment")).json();
  assert.equal(descriptor.capabilities.threadForceStop, true);
  const active = cli(
    "thread",
    "start",
    cwd,
    "parity cancel",
    "--provider",
    "codex",
    "--model",
    "gpt-5.6-luna",
  );
  const requests = () =>
    NodeFS.readFileSync(trace, "utf8").trim().split("\n").filter(Boolean).map(JSON.parse);
  const started = await waitFor(
    () => requests().find(({ prompt }) => prompt === "parity cancel"),
    "Force-stop target did not start",
  );
  await waitFor(
    () =>
      db
        .prepare(
          `SELECT 1 FROM orchestration_v2_projection_provider_turns
       WHERE thread_id=? AND status='running'`,
        )
        .get(active.threadId),
    "Force-stop target has no running provider turn",
  );

  const sibling = cli(
    "thread",
    "start",
    cwd,
    "parity sibling",
    "--provider",
    "codex-sibling",
    "--model",
    "gpt-5.6-luna",
  );
  const other = await waitFor(
    () => requests().find(({ prompt }) => prompt === "parity sibling"),
    "Sibling turn did not start",
  );
  assert.notEqual(other.pid, started.pid);
  const followup = cli("thread", "send", active.threadId, "parity resumed");
  await waitFor(() => status(followup.runId) === "queued", "Follow-up was not queued");
  const force = (runId, scope) =>
    rpc("orchestration.forceStopThread", { threadId: active.threadId, runId }, scope);
  const denied = await force(active.runId, "orchestration:read");
  assert.equal(
    denied.cause?.[0]?.error?._tag,
    "EnvironmentAuthorizationError",
    JSON.stringify(denied),
  );
  const queued = await force(followup.runId);
  assert.deepEqual(queued, {
    _tag: "Failure",
    cause: [
      {
        _tag: "Fail",
        error: {
          _tag: "OrchestrationV2ForceStopThreadError",
          threadId: active.threadId,
          reason: "superseded",
        },
      },
    ],
  });
  assert.equal(status(active.runId), "running");
  assert.equal(status(followup.runId), "queued");

  const stopped = await force(active.runId);
  assert.equal(stopped._tag, "Success", JSON.stringify(stopped));
  assert.ok(
    ["killed", "released", "releasing"].includes(stopped.value.outcome),
    JSON.stringify(stopped),
  );
  assert.deepEqual(stopped.value.sharedWithThreadIds, []);
  await waitFor(
    () => status(active.runId) === "interrupted",
    "Force-stop did not settle the active run",
  );
  await waitFor(
    () => status(followup.runId) === "completed",
    "Queued follow-up did not complete after force-stop",
  );
  await waitFor(() => {
    try {
      process.kill(started.pid, 0);
      return false;
    } catch (error) {
      if (error.code === "ESRCH") return true;
      throw error;
    }
  }, "Force-stop did not reap the owned fixture process");
  assert.ok(
    !requests().some(({ method }) => method === "turn/interrupt"),
    "Force-stop sent a cooperative interrupt",
  );
  const stale = await force(active.runId);
  assert.deepEqual(stale, queued);
  assert.equal(status(followup.runId), "completed");
  assert.equal(status(sibling.runId), "running");
  assert.doesNotThrow(() => process.kill(other.pid, 0));
  const siblingStop = await rpc("orchestration.forceStopThread", {
    threadId: sibling.threadId,
    runId: sibling.runId,
  });
  assert.equal(siblingStop._tag, "Success", JSON.stringify(siblingStop));
  await waitFor(
    () => status(sibling.runId) === "interrupted",
    "Sibling did not settle during fixture cleanup",
  );
  console.log(
    "Force-stop reaps the owned provider process and preserves queued, newer, and sibling runs",
  );
}
