// Answers a run's question and resumes a paused run over workflows.answer and workflows.resume,
// against a Node server and a Rust server on disposable homes, and compares what each run returns.
// node rust/app/tests/workflow_answer_parity.mjs [--compare|--native <appz-code>]
import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeEvents from "node:events";
import * as NodeFSP from "node:fs/promises";
import * as NodeNet from "node:net";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeTimersPromises from "node:timers/promises";
import * as NodeURL from "node:url";
import * as NodeUtil from "node:util";

const [mode, binary] = process.argv.slice(2);
NodeAssert.ok(!mode || (["--native", "--compare"].includes(mode) && binary));
const run = NodeUtil.promisify(NodeChildProcess.execFile);
if (mode === "--compare") {
  const script = NodeURL.fileURLToPath(import.meta.url);
  const node = await run(process.execPath, [script], { timeout: 600_000 });
  const rust = await run(process.execPath, [script, "--native", binary], { timeout: 600_000 });
  console.log(`Node: ${node.stdout.trim()}`);
  console.log(`Rust: ${rust.stdout.trim()}`);
  NodeAssert.deepEqual(JSON.parse(rust.stdout), JSON.parse(node.stdout));
  process.exit(0);
}

const native = mode === "--native" ? NodePath.resolve(binary) : undefined;
const entry = NodeURL.fileURLToPath(new URL("../../../apps/server/src/bin.ts", import.meta.url));
const home = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-workflow-answer-"));
const definitions = NodePath.join(home, "workflows");
let credential = "workflow-answer-parity-credential";
const env = Object.fromEntries(
  Object.entries(process.env).filter(([key]) => !/^T3CODE_/i.test(key)),
);
Object.assign(env, {
  T3CODE_HOME: home,
  T3CODE_WORKFLOWS: definitions,
  T3CODE_DEV_AUTH_TOKEN: credential,
  T3CODE_TELEMETRY_ENABLED: "false",
  CI: "1",
  NO_COLOR: "1",
});
const options = { env, cwd: home, windowsHide: true };
const location = ["--base-dir", home];
const command = native || process.execPath;
const prefix = native ? [] : [entry];
let child;
let socket;
let logs = "";

async function workflow(...args) {
  const { stdout } = await run(command, [...prefix, "workflow", ...args, "--json", ...location], {
    ...options,
    timeout: 60_000,
  });
  return JSON.parse(stdout);
}

async function until(what, check) {
  const deadline = Date.now() + 60_000;
  while (true) {
    const value = await check();
    if (value) return value;
    NodeAssert.ok(
      Date.now() < deadline,
      `${typeof what === "function" ? what() : what} did not happen\n${logs}`,
    );
    await NodeTimersPromises.setTimeout(250);
  }
}

const source = `let tries = 0;
export default [
  T3.workflow("asks", { version: 1, payload: Schema.Struct({}), returns: Schema.String }, () =>
    T3.ask("approve", { title: "Ship it?", choices: ["yes", "no"] }).pipe(
      Effect.map((answer) => JSON.stringify(answer)),
    )),
  T3.workflow(
    "flaky",
    { version: 1, payload: Schema.Struct({}), returns: Schema.String, resumeAfter: ["Infinity"] },
    () => T3.step("try", { returns: Schema.String, retry: { times: 0 } },
      Effect.suspend(() => ++tries === 1 ? Effect.fail("first try fails") : Effect.succeed("ok")))),
];
`;

try {
  await NodeFSP.mkdir(definitions);
  await NodeFSP.mkdir(NodePath.join(home, "userdata"));
  await NodeFSP.writeFile(
    NodePath.join(home, "userdata", "settings.json"),
    '{"workflowsEnabled":true}',
  );
  await NodeFSP.writeFile(NodePath.join(definitions, "parity.ts"), source);

  const reservation = NodeNet.createServer().listen(0, "127.0.0.1");
  await NodeEvents.once(reservation, "listening");
  const { port } = reservation.address();
  await new Promise((done) => reservation.close(done));
  const origin = `http://127.0.0.1:${port}`;
  child = NodeChildProcess.spawn(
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
    { ...options, stdio: ["ignore", "pipe", "pipe"] },
  );
  for (const stream of [child.stdout, child.stderr]) {
    stream.setEncoding("utf8").on("data", (text) => {
      logs = (logs + text).slice(-4000);
    });
  }
  // A cold Node server runs well over a hundred migrations first.
  const deadline = Date.now() + 180_000;
  while (true) {
    const response = await fetch(`${origin}/.well-known/t3/environment`, {
      signal: AbortSignal.timeout(1000),
    }).catch(() => null);
    await response?.body?.cancel();
    if (response?.ok) break;
    NodeAssert.ok(
      child.exitCode === null && Date.now() < deadline,
      `server did not start\n${logs}`,
    );
    await NodeTimersPromises.setTimeout(100);
  }
  if (native) {
    const paired = NodeChildProcess.execFileSync(native, ["pair", ...location], {
      encoding: "utf8",
      env,
      windowsHide: true,
      timeout: 15_000,
    });
    credential = /^Token: (\S+)/m.exec(paired)?.[1];
    NodeAssert.ok(credential, "missing pair token");
  }
  const session = await fetch(`${origin}/api/auth/browser-session`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ credential }),
  });
  NodeAssert.equal(session.status, 200);
  const cookie = session.headers.getSetCookie()[0].split(";", 1)[0];
  await session.body.cancel();
  const ticketResponse = await fetch(`${origin}/api/auth/websocket-ticket/rpc`, {
    method: "POST",
    headers: { cookie },
  });
  const { ticket } = await ticketResponse.json();
  socket = new WebSocket(
    `ws://127.0.0.1:${port}/ws?orchestrationProtocol=2&wsTicket=${encodeURIComponent(ticket)}`,
  );
  await NodeEvents.once(socket, "open", { signal: AbortSignal.timeout(5_000) });
  let request = 0;
  const replies = new Map();
  socket.addEventListener("message", (message) => {
    const frame = JSON.parse(message.data);
    if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
    if (frame._tag === "Exit") replies.get(frame.requestId)?.(frame.exit);
  });
  const rpc = (tag, payload) =>
    new Promise((resolve, reject) => {
      const id = String(++request);
      const timer = setTimeout(() => reject(new Error(`${tag} timed out`)), 25_000);
      replies.set(id, (exit) => {
        clearTimeout(timer);
        resolve(exit);
      });
      socket.send(JSON.stringify({ _tag: "Request", id, tag, payload, headers: [] }));
    });
  // Only what both servers can agree on: the outcome, or the failure's tag and message.
  const outcome = (exit) =>
    exit._tag === "Success"
      ? { ok: exit.value ?? null }
      : { failed: exit.cause?.[0]?.error?._tag, message: exit.cause?.[0]?.error?.message };
  const show = async (runId) => (await workflow("show", runId)).run;
  const settled = (runId, status) => {
    let last;
    return until(
      () =>
        `run ${runId} ${status} (last ${JSON.stringify(last)}; so far ${JSON.stringify(result)})`,
      async () => {
        last = await show(runId);
        return last.status === status && last;
      },
    );
  };
  const result = {};

  const asked = (await workflow("start", "asks", "--key", "asks")).run.runId;
  await until("the question", async () => (await show(asked)).status === "waiting");
  result.badChoice = outcome(
    await rpc("workflows.answer", { runId: asked, name: "approve", choice: "maybe" }),
  );
  result.missingRun = outcome(
    await rpc("workflows.answer", { runId: "no-such-run", name: "approve", choice: "yes" }),
  );
  result.answered = outcome(
    await rpc("workflows.answer", { runId: asked, name: "approve", choice: "yes", reason: "ok" }),
  );
  result.answeredTwice = outcome(
    await rpc("workflows.answer", { runId: asked, name: "approve", choice: "no" }),
  );
  const answer = JSON.parse((await settled(asked, "completed")).result);
  const value = answer.value ?? answer;
  result.answer = {
    choice: value.choice,
    reason: value.reason,
    answeredBy: typeof value.answeredBy,
    answeredBySession: typeof value.answeredBySession,
  };

  const flaky = (await workflow("start", "flaky", "--key", "flaky")).run.runId;
  const paused = await settled(flaky, "paused");
  result.paused = { pauses: paused.pauses, resumesAt: paused.resumesAt };
  result.resumed = outcome(await rpc("workflows.resume", { runId: flaky }));
  const done = await settled(flaky, "completed");
  result.completed = { result: done.result, pauses: done.pauses };
  result.resumeMissing = outcome(await rpc("workflows.resume", { runId: "no-such-run" }));
  console.log(JSON.stringify(result));
} finally {
  socket?.close();
  child?.kill();
  if (child) await NodeEvents.once(child, "close").catch(() => {});
  await NodeFSP.rm(home, { recursive: true, force: true }).catch(() => {});
}
