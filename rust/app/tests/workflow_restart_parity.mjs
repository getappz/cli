import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeEvents from "node:events";
import * as NodeFSP from "node:fs/promises";
import * as NodeNet from "node:net";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import * as NodeTimersPromises from "node:timers/promises";
import * as NodeURL from "node:url";
import * as NodeUtil from "node:util";

// node rust/app/tests/workflow_restart_parity.mjs [--compare|--native|--cutover|--incompatible <appz-code>]
const [mode, binary] = process.argv.slice(2);
NodeAssert.ok(
  !mode || (["--native", "--compare", "--cutover", "--incompatible"].includes(mode) && binary),
);
const run = NodeUtil.promisify(NodeChildProcess.execFile);
if (mode === "--compare") {
  const script = NodeURL.fileURLToPath(import.meta.url);
  const node = await run(process.execPath, [script]);
  console.log(`Node: ${node.stdout.trim()}`);
  const rust = await run(process.execPath, [script, "--native", binary]);
  NodeAssert.deepEqual(JSON.parse(rust.stdout), JSON.parse(node.stdout));
  console.log(`Rust: ${rust.stdout.trim()}`);
  process.exit(0);
}

let native = mode === "--native" ? NodePath.resolve(binary) : undefined;
const entry = NodeURL.fileURLToPath(new URL("../../../apps/server/src/bin.ts", import.meta.url));
const home = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-workflow-restart-"));
const definitions = NodePath.join(home, mode === "--native" ? "probe-definitions" : "workflows");
const fallbackLog = NodePath.join(home, "fallback.log");
const env = Object.fromEntries(
  Object.entries(process.env).filter(([key]) => !/^T3CODE_/i.test(key)),
);
Object.assign(env, {
  T3CODE_HOME: home,
  T3CODE_WORKFLOWS: mode === "--native" ? NodePath.join(definitions, "restart.ts") : definitions,
  T3CODE_DEV_AUTH_TOKEN: "workflow-restart-parity-dev-credential",
  T3CODE_TELEMETRY_ENABLED: "false",
  CI: "1",
  NO_COLOR: "1",
});
const options = () => ({
  env: native ? { ...env, RUST_ANYTHING_FALLBACK_LOG: fallbackLog } : env,
  cwd: home,
  windowsHide: true,
});
const location = ["--base-dir", home];
let stopServer;
let socket;
let frames;
let logs = "";

async function cli(...args) {
  const command = native || process.execPath;
  const prefix = native ? [] : [entry];
  const { stdout } = await run(command, [...prefix, ...args, ...location], {
    ...options(),
    timeout: 60_000,
  });
  return stdout;
}

async function start() {
  const command = native || process.execPath;
  const prefix = native ? [] : [entry];
  const reservation = NodeNet.createServer().listen(0, "127.0.0.1");
  await NodeEvents.once(reservation, "listening");
  const { port } = reservation.address();
  await new Promise((done) => reservation.close(done));
  const origin = `http://127.0.0.1:${port}`;
  const child = NodeChildProcess.spawn(
    command,
    [
      ...prefix,
      "serve",
      ...location,
      "--host",
      "127.0.0.1",
      "--port",
      String(port),
      "--no-browser",
      "--dev-url",
      "http://127.0.0.1:1",
    ],
    { ...options(), stdio: ["ignore", "pipe", "pipe"] },
  );
  const closed = new Promise((done) => child.once("close", done));
  logs = "";
  child.on("error", (error) => {
    logs += error.message;
  });
  for (const stream of [child.stdout, child.stderr]) {
    stream.setEncoding("utf8").on("data", (text) => {
      logs = (logs + text).slice(-4000);
    });
  }
  stopServer = async () => {
    await frames?.return();
    socket?.close();
    frames = socket = undefined;
    child.kill();
    await closed;
  };
  const deadline = Date.now() + 60_000;
  while (true) {
    const response = await fetch(`${origin}/.well-known/t3/environment`, {
      signal: AbortSignal.timeout(1000),
    }).catch(() => null);
    await response?.body?.cancel();
    if (response?.ok) break;
    NodeAssert.ok(
      child.exitCode === null && child.signalCode === null && Date.now() < deadline,
      `${native ? "Rust" : "Node"} server failed to become ready on ${origin} (exit ${child.exitCode}, signal ${child.signalCode})\n${logs}`,
    );
    await NodeTimersPromises.setTimeout(100);
  }

  let credential = env.T3CODE_DEV_AUTH_TOKEN;
  if (native) {
    const paired = await cli("pair", "--scope", "orchestration:read");
    credential = /^Token: (.+)$/m.exec(paired)?.[1];
    NodeAssert.ok(credential, paired);
  }
  const session = await fetch(`${origin}/api/auth/browser-session`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ credential }),
    signal: AbortSignal.timeout(5000),
  });
  NodeAssert.equal(session.status, 200);
  const cookie = session.headers.getSetCookie()[0].split(";", 1)[0];
  await session.body.cancel();
  const response = await fetch(`${origin}/api/auth/websocket-ticket/rpc`, {
    method: "POST",
    headers: { cookie },
    signal: AbortSignal.timeout(5000),
  });
  NodeAssert.equal(response.status, 200);
  const { ticket } = await response.json();
  socket = new WebSocket(
    `ws://127.0.0.1:${port}/ws?orchestrationProtocol=2&wsTicket=${encodeURIComponent(ticket)}`,
  );
  await NodeEvents.once(socket, "open", { signal: AbortSignal.timeout(5000) });
  frames = NodeEvents.on(socket, "message", { signal: AbortSignal.timeout(120_000) });
  socket.send(
    JSON.stringify({
      _tag: "Request",
      id: "1",
      tag: "workflows.subscribe",
      payload: {},
      headers: [],
    }),
  );
}

async function snapshot(match, caseId) {
  while (true) {
    const {
      value: [event],
    } = await frames.next().catch((error) => {
      throw new Error(`${caseId}: waiting for workflow subscription`, { cause: error });
    });
    const frame = JSON.parse(event.data);
    if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
    if (frame.requestId !== "1") continue;
    if (frame._tag === "Exit") throw new Error(`${caseId}: ${JSON.stringify(frame.exit)}`);
    if (frame._tag === "Chunk") {
      socket.send(JSON.stringify({ _tag: "Ack", requestId: frame.requestId }));
      if (frame.values.some(match)) return;
    }
  }
}

async function workflow(caseId, ...args) {
  try {
    return JSON.parse(await cli("workflow", ...args, "--json"));
  } catch (error) {
    throw new Error(`${caseId}: ${error.stderr?.trim() || error.message}`, { cause: error });
  }
}

try {
  await NodeFSP.mkdir(definitions);
  await NodeFSP.mkdir(NodePath.join(home, "userdata"));
  await NodeFSP.writeFile(
    NodePath.join(home, "userdata", "settings.json"),
    '{"workflowsEnabled":true}',
  );
  await NodeFSP.writeFile(
    NodePath.join(definitions, "_helper.ts"),
    'export const marker: string = "imported";\n',
  );
  await NodeFSP.writeFile(
    NodePath.join(definitions, "restart.ts"),
    `import { marker } from "./_helper.ts";
export default T3.workflow("restart-probe", {
  version: 1,
  payload: Schema.Struct({ name: Schema.String }),
  resumeAfter: ["Infinity"],
  returns: Schema.String,
  onEnd: (input, end) => T3.store.entry("cleanup/" + input.name, Schema.String).set(end.outcome),
}, Effect.fn(function* (input) {
  const value = yield* T3.step("prepare", { returns: Schema.String },
    input.name === "retry" ? Effect.fail("retry probe") : Effect.succeed(marker + ":" + input.name));
  const answer = yield* T3.ask("review", { title: "Continue?", choices: ["Yes", "No"] });
  return value + ":" + Option.match(answer, { onNone: () => "withdrawn", onSome: (it) => it.choice });
}));
`,
  );
  const result = {};
  const launch = async (name) => {
    const { run } = await workflow(
      "definition-executes",
      "start",
      "restart-probe",
      "--key",
      name,
      "--input",
      JSON.stringify({ name }),
    );
    NodeAssert.equal(run.workflow, "restart-probe");
    NodeAssert.equal(run.version, 1);
    return run.runId;
  };
  const ready = (runId) =>
    snapshot(
      (state) =>
        state.questions.some((question) => question.runId === runId && question.name === "review"),
      "wait-open",
    );

  await start();
  const runId = await launch("continue");
  await ready(runId);
  result["definition-executes"] = true;
  await stopServer();
  if (mode === "--cutover" || mode === "--incompatible") {
    const db = new NodeSqlite.DatabaseSync(NodePath.join(home, "userdata", "statev2.sqlite"), {
      readOnly: mode !== "--incompatible",
    });
    try {
      const journal = db
        .prepare(`
        SELECT count(DISTINCT m.id) AS messages, count(r.id) AS replies
        FROM cluster_messages m LEFT JOIN cluster_replies r ON r.request_id = m.id
        WHERE m.entity_id = ? AND m.entity_type = ?
      `)
        .get(runId, "Workflow/restart-probe@1");
      NodeAssert.ok(journal.messages > 0 && journal.replies > 0, JSON.stringify(journal));
      console.error(`Node journal for the waiting run: ${JSON.stringify(journal)}`);
      if (mode === "--incompatible") {
        db.exec("ALTER TABLE cluster_messages ADD COLUMN future_format TEXT");
      }
    } finally {
      db.close();
    }
    native = NodePath.resolve(binary);
  }
  await start();
  await ready(runId);
  if (mode === "--incompatible") {
    const readBefore = await workflow("incompatible-read", "show", runId);
    await NodeAssert.rejects(
      () => workflow("incompatible-withdraw", "withdraw", "--run", runId, "--wait", "review"),
      /incompatible cluster_messages schema/,
    );
    await NodeAssert.rejects(
      () => workflow("incompatible-cancel", "cancel", runId),
      /incompatible cluster_messages schema/,
    );
    NodeAssert.deepEqual(await workflow("incompatible-read", "show", runId), readBefore);
    console.log(JSON.stringify({ "incompatible-journal-preserved": true }));
  } else {
    if (mode !== "--cutover") {
      NodeAssert.equal(
        await launch("continue"),
        runId,
        "restart must preserve the idempotency key",
      );
    }
    await workflow(
      mode === "--cutover" ? "cutover-withdraw" : "restart-withdraw",
      "withdraw",
      "--run",
      runId,
      "--wait",
      "review",
      "--reason",
      "probe",
    );
    await snapshot(
      (state) => state.runs.some((run) => run.runId === runId && run.status === "completed"),
      "restart-withdraw",
    );
    const ended = await workflow("restart-withdraw", "show", runId);
    NodeAssert.equal(ended.run.result, "imported:continue:withdrawn");
    NodeAssert.equal(ended.steps.find((step) => step.name === "prepare")?.attempts, 1);
    NodeAssert.equal(ended.steps.find((step) => step.name === "onEnd")?.status, "completed");
    result["restart-withdraw"] = ended.run.result;
    if (mode === "--cutover") {
      NodeAssert.equal(
        await launch("continue"),
        runId,
        "cutover must preserve the idempotency key",
      );
    }

    const cancelId = await launch("cancel");
    await ready(cancelId);
    const cancelled = await workflow("cancel-cleanup", "cancel", cancelId, "--reason", "probe");
    NodeAssert.equal(cancelled.run.status, "cancelled");
    NodeAssert.equal(cancelled.run.detail, "probe");
    NodeAssert.equal(cancelled.steps.find((step) => step.name === "onEnd")?.status, "completed");
    const entries = await workflow("cancel-cleanup", "store", "list", "cleanup/");
    NodeAssert.deepEqual(entries, [
      { key: "cleanup/cancel", value: "cancelled" },
      { key: "cleanup/continue", value: "completed" },
    ]);
    result["cancel-cleanup"] = entries;
    const signalId = await launch("signal");
    await ready(signalId);
    await cli(
      "workflow",
      "signal",
      '{"choice":"Yes"}',
      "--run",
      signalId,
      "--wait",
      "review",
      "--id",
      "probe-signal",
    );
    await snapshot(
      (state) => state.runs.some((run) => run.runId === signalId && run.status === "completed"),
      "signal-answer",
    );
    NodeAssert.equal(
      (await workflow("signal-answer", "show", signalId)).run.result,
      "imported:signal:Yes",
    );

    const pausedId = await launch("retry");
    await snapshot(
      (state) => state.runs.some((run) => run.runId === pausedId && run.status === "paused"),
      "resume-paused",
    );
    await workflow("resume-paused", "resume", pausedId);
    await snapshot(
      (state) =>
        state.runs.some(
          (run) => run.runId === pausedId && run.status === "paused" && run.pauses === 2,
        ),
      "resume-paused",
    );
    const paused = await workflow("resume-paused", "show", pausedId);
    NodeAssert.equal(paused.steps.find((step) => step.name === "prepare")?.attempts, 2);
    if (native) {
      const fallback = await NodeFSP.readFile(fallbackLog, "utf8").catch((error) => {
        if (error.code !== "ENOENT") throw error;
        return "";
      });
      NodeAssert.equal(fallback, "", "The native server must execute the workflow itself");
    }
    console.log(JSON.stringify(result));
  }
} catch (error) {
  if (logs) console.error(logs);
  throw error;
} finally {
  await stopServer?.();
  await NodeFSP.rm(home, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 });
}
