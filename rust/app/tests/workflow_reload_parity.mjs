// Edits, breaks, adds and removes workflow definition files under a running Node server and a
// running Rust server, on disposable homes, and compares what each then runs.
// node rust/app/tests/workflow_reload_parity.mjs [--compare|--native <appz-code>]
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
  // With one file broken, Node still takes another file's change; Rust keeps the whole last set.
  const { brokenWithNewFile: _rust, ...rustCompared } = JSON.parse(rust.stdout);
  const { brokenWithNewFile: _node, ...nodeCompared } = JSON.parse(node.stdout);
  NodeAssert.deepEqual(rustCompared, nodeCompared);
  process.exit(0);
}

const native = mode === "--native" ? NodePath.resolve(binary) : undefined;
const entry = NodeURL.fileURLToPath(new URL("../../../apps/server/src/bin.ts", import.meta.url));
const home = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-workflow-reload-"));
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

async function settled(runId) {
  const deadline = Date.now() + 60_000;
  while (true) {
    const detail = await workflow("show", runId);
    if (detail.run.status !== "running") return detail.run;
    NodeAssert.ok(Date.now() < deadline, `run ${runId} did not finish\n${logs}`);
    await NodeTimersPromises.setTimeout(250);
  }
}

const SETTLE = 4000;
const probe = (version, helper = "./helper.ts") => `import { tag } from "${helper}";
export default T3.workflow("reload-probe", {
  version: ${version},
  payload: Schema.Struct({}),
  returns: Schema.String,
}, () => Effect.succeed("v${version}|" + tag));
`;
const second = `export default T3.workflow("second-probe", {
  version: 1,
  payload: Schema.Struct({}),
  returns: Schema.String,
}, () => Effect.succeed("second"));
`;
let keys = 0;
async function attempt(name) {
  try {
    const started = await workflow("start", name, "--key", `k${++keys}`);
    const done = await settled(started.runId ?? started.run?.runId);
    return { status: done.status, result: done.result };
  } catch {
    return { refused: true };
  }
}
async function edit(file, source) {
  const path = NodePath.join(definitions, file);
  if (source === null) await NodeFSP.rm(path);
  else await NodeFSP.writeFile(path, source);
  await NodeTimersPromises.setTimeout(SETTLE);
}

try {
  await NodeFSP.mkdir(definitions);
  await NodeFSP.mkdir(NodePath.join(home, "userdata"));
  await NodeFSP.writeFile(
    NodePath.join(home, "userdata", "settings.json"),
    '{"workflowsEnabled":true}',
  );
  await NodeFSP.mkdir(NodePath.join(definitions, "lib"));
  await NodeFSP.writeFile(
    NodePath.join(definitions, "lib", "helper.ts"),
    'export const tag = "h1";\n',
  );
  await NodeFSP.writeFile(NodePath.join(definitions, "probe.ts"), probe(1, "./lib/helper.ts"));
  await start();
  const result = {};
  result.initial = await attempt("reload-probe");
  await edit("probe.ts", probe(2, "./lib/helper.ts"));
  result.definitionEdited = await attempt("reload-probe");
  await edit("lib/helper.ts", 'export const tag = "h2";\n');
  result.helperEdited = await attempt("reload-probe");
  await edit("probe.ts", "export default T3.workflow(\n");
  result.brokenKeepsLastGood = await attempt("reload-probe");
  await edit("second.ts", second);
  result.brokenWithNewFile = await attempt("second-probe");
  await edit("probe.ts", probe(3, "./lib/helper.ts"));
  result.repaired = await attempt("reload-probe");
  result.added = await attempt("second-probe");
  await edit("second.ts", null);
  result.removed = await attempt("second-probe");
  result.remaining = await attempt("reload-probe");
  console.log(JSON.stringify(result));
} finally {
  child?.kill();
  if (child) await NodeEvents.once(child, "close").catch(() => {});
  await NodeFSP.rm(home, { recursive: true, force: true }).catch(() => {});
}
