// Serves the same schedule and hook triggers with the Node server and with the Rust server, on
// disposable homes, and compares hook answers, the runs they start and a scheduled run.
// node rust/app/tests/workflow_triggers_parity.mjs [--compare|--native <appz-code>]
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
const home = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-workflow-triggers-"));
const definitions = NodePath.join(home, "workflows");
const env = Object.fromEntries(
  Object.entries(process.env).filter(([key]) => !/^T3CODE_/i.test(key)),
);
Object.assign(env, {
  T3CODE_HOME: home,
  T3CODE_WORKFLOWS: definitions,
  T3CODE_TELEMETRY_ENABLED: "false",
  CI: "1",
  NO_COLOR: "1",
});
const options = { env, cwd: home, windowsHide: true };
const location = ["--base-dir", home];
const command = native || process.execPath;
const prefix = native ? [] : [entry];
let child;
let logs = "";

async function workflow(...args) {
  try {
    const { stdout } = await run(command, [...prefix, "workflow", ...args, "--json", ...location], {
      ...options,
      timeout: 60_000,
    });
    return JSON.parse(stdout);
  } catch (error) {
    throw new Error(`workflow ${args.join(" ")}: ${error.stderr?.trim() || error.message}`, {
      cause: error,
    });
  }
}

async function start() {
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
    if (response?.ok) return origin;
    NodeAssert.ok(
      child.exitCode === null && Date.now() < deadline,
      `${native ? "Rust" : "Node"} server did not start on ${origin}\n${logs}`,
    );
    await NodeTimersPromises.setTimeout(100);
  }
}

async function send(url, init) {
  const response = await fetch(url, { ...init, signal: AbortSignal.timeout(30_000) });
  const text = await response.text();
  return {
    status: response.status,
    outcome: response.headers.get("x-t3-hook-outcome"),
    retryAfter: response.headers.get("retry-after"),
    body: text === "" ? null : JSON.parse(text),
  };
}

async function settled(runId) {
  const deadline = Date.now() + 60_000;
  while (true) {
    const detail = await workflow("show", runId);
    if (detail.run.status !== "running") return detail.run;
    NodeAssert.ok(Date.now() < deadline, `run ${runId} did not finish\n${logs}`);
    await NodeTimersPromises.setTimeout(250);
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
    NodePath.join(definitions, "triggers.ts"),
    `export default [
  T3.workflow("hook-probe", {
    version: 1,
    payload: T3.WebhookRequest,
    returns: Schema.String,
    triggers: [
      T3.webhook("inbound", { key: (request) => request.headers["x-probe-key"] }),
      T3.webhook("unkeyed"),
    ],
  }, (request) => Effect.succeed([request.method, request.query, request.body, request.headers["x-probe"] ?? "", "cookie" in request.headers].join("|"))),
  T3.workflow("tick-probe", {
    version: 1,
    payload: T3.Tick,
    returns: Schema.String,
    triggers: [T3.every("1 minute")],
  }, (tick) => Effect.succeed(typeof tick.scheduledAt)),
];
`,
  );
  const origin = await start();
  const result = {};
  const hooks = await workflow("hooks");
  result.hooks = hooks
    .map(({ workflow, name, path }) => ({
      workflow,
      name,
      path: path.replace(/\/[^/]+$/, "/<token>"),
    }))
    .toSorted((a, b) => a.name.localeCompare(b.name));
  const inbound = hooks.find((hook) => hook.name === "inbound").path;
  const unkeyed = hooks.find((hook) => hook.name === "unkeyed").path;

  const post = (path, headers, body = "hello") =>
    send(`${origin}${path}?a=1`, { method: "POST", headers, body });
  const first = await post(inbound, { "x-probe-key": "one", "x-probe": "p", cookie: "c=1" });
  const again = await post(inbound, { "x-probe-key": "one" }, "changed");
  const second = await post(unkeyed, { "x-github-delivery": "d-1" });
  const secondAgain = await post(unkeyed, { "x-github-delivery": "d-1" });
  const shape = (answer) => ({ ...answer, body: answer.body && Object.keys(answer.body) });
  result.answers = {
    first: shape(first),
    again: shape(again),
    sameKeySameRun: again.body.runId === first.body.runId,
    deliveryHeaderSameRun: secondAgain.body.runId === second.body.runId,
    differentHooksDifferentRuns: second.body.runId !== first.body.runId,
    wrongToken: await post(inbound.replace(/\/[^/]+$/, "/wrong"), {}),
    unknownHook: await post("/api/hooks/wf-missing.hook/token", {}),
    head: await send(`${origin}${inbound}`, { method: "HEAD" }),
  };
  const keyed = await settled(first.body.runId);
  result.hookRun = { workflow: keyed.workflow, status: keyed.status, result: keyed.result };

  // A new schedule's first run is one interval away; the sweep looks every 15 seconds.
  const deadline = Date.now() + 120_000;
  let ticks;
  while (true) {
    ticks = await workflow("list");
    ticks = ticks.filter((entry) => entry.workflow === "tick-probe");
    if (ticks.length > 0) break;
    NodeAssert.ok(Date.now() < deadline, `no scheduled run\n${logs}`);
    await NodeTimersPromises.setTimeout(1000);
  }
  const tick = await settled(ticks[0].runId);
  result.scheduledRun = { count: ticks.length, status: tick.status, result: tick.result };
  console.log(JSON.stringify(result));
} finally {
  child?.kill();
  if (child) await NodeEvents.once(child, "close").catch(() => {});
  await NodeFSP.rm(home, { recursive: true, force: true }).catch(() => {});
}
