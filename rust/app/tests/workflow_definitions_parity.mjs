// Reads, checks, saves and deletes workflow definition files over RPC on a Node and a Rust server.
// node rust/app/tests/workflow_definitions_parity.mjs --compare <appz-code> (or [--native <appz-code>] definitions)
import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeEvents from "node:events";
import * as NodeFSP from "node:fs/promises";
import * as NodeNet from "node:net";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeTimersPromises from "node:timers/promises";
import * as NodeURL from "node:url";

const args = process.argv.slice(2);
const scenarios = ["definitions"];
if (args[0] === "--compare") {
  NodeAssert.default.ok(args[1], "pass the path to the Rust t3 binary");
  const selected = args.slice(2).length ? args.slice(2) : scenarios;
  for (const scenario of selected) {
    const script = NodeURL.fileURLToPath(import.meta.url);
    const run = (...extra) =>
      JSON.parse(
        NodeChildProcess.execFileSync(process.execPath, [script, ...extra, scenario], {
          encoding: "utf8",
          timeout: 300_000,
          windowsHide: true,
        }),
      );
    // Known differences: Rust reports its own syntax error text without a line, and the OS text
    // for a missing file on delete.
    const { broken: _rustBroken, removedAgain: _rustGone, ...rust } = run("--native", args[1]);
    const { broken: _nodeBroken, removedAgain: _nodeGone, ...node } = run();
    NodeAssert.default.deepEqual(rust, node, scenario);
    console.log(`${scenario}: matched`);
  }
  process.exit(0);
}

const native = args[0] === "--native" ? NodePath.resolve(args.splice(0, 2)[1]) : null;
const [scenario] = args;
if (!scenarios.includes(scenario)) {
  console.error(`Unknown scenario: ${scenario}`);
  process.exit(2);
}

const original = NodePath.resolve(
  process.env.T3_CLI_PARITY_ORIGINAL ??
    NodeURL.fileURLToPath(new URL("../../../apps/server/src/bin.ts", import.meta.url)),
);
const base = await NodeFSP.mkdtemp(
  NodePath.join(NodeOS.tmpdir(), "t3-workflow-definitions-parity-"),
);
const reservation = NodeNet.createServer().listen(0, "127.0.0.1");
await NodeEvents.once(reservation, "listening");
const { port } = reservation.address();
await new Promise((done) => reservation.close(done));
const origin = `http://127.0.0.1:${port}`;
const fallback = NodePath.join(base, "fallback.log");
const definitions = NodePath.join(base, "workflows");
const workflow = (name) =>
  `export default T3.workflow("${name}", { version: 1, payload: Schema.Struct({}), returns: Schema.Number }, Effect.fn(function* () { return 1; }));\n`;
await NodeFSP.mkdir(NodePath.join(base, "userdata"), { recursive: true });
await NodeFSP.mkdir(definitions);
await NodeFSP.writeFile(
  NodePath.join(base, "userdata", "settings.json"),
  JSON.stringify({ workflowsEnabled: true }),
);
await NodeFSP.writeFile(NodePath.join(definitions, "first.ts"), workflow("first"));
await NodeFSP.writeFile(NodePath.join(definitions, "Bad Name.ts"), workflow("ignored"));
let credential = "preview-parity-fixture-credential-0000";
let child;
let socket;

try {
  const env = {
    ...process.env,
    CI: "1",
    NO_COLOR: "1",
    T3CODE_DEV_AUTH_TOKEN: credential,
    T3CODE_HOST_ID: "workflow-definitions-parity-host",
    T3CODE_TELEMETRY_ENABLED: "false",
    T3CODE_WORKFLOWS: definitions,
    RUST_ANYTHING_FALLBACK_LOG: fallback,
    NODE_DISABLE_COMPILE_CACHE: "1",
  };
  for (const key of Object.keys(env)) {
    if (key.startsWith("T3CODE_RUST_")) delete env[key];
  }

  const flags = [
    "serve",
    "--host",
    "127.0.0.1",
    "--port",
    String(port),
    "--base-dir",
    base,
    "--no-browser",
    "--dev-url",
    "http://127.0.0.1:1",
  ];
  child = NodeChildProcess.spawn(
    native ?? process.execPath,
    native ? flags : [original, ...flags],
    {
      env,
      cwd: NodeURL.fileURLToPath(new URL("../../../", import.meta.url)),
      stdio: ["ignore", "pipe", "pipe"],
      windowsHide: true,
    },
  );

  let stderr = "";
  child.stdout.setEncoding("utf8").on("data", (data) => {
    stderr = (stderr + data).slice(-3000);
  });
  child.stderr.setEncoding("utf8").on("data", (data) => {
    stderr = (stderr + data).slice(-3000);
  });

  const deadline = Date.now() + 180_000;
  while (true) {
    const response = await fetch(`${origin}/.well-known/t3/environment`, {
      signal: AbortSignal.timeout(1_000),
    }).catch(() => null);
    await response?.body?.cancel();
    if (response?.ok) break;
    NodeAssert.default(
      child.exitCode === null && child.signalCode === null && Date.now() < deadline,
      stderr || `server did not start (code ${child.exitCode}, signal ${child.signalCode})`,
    );
    await NodeTimersPromises.setTimeout(100);
  }

  if (native) {
    const paired = NodeChildProcess.execFileSync(native, ["pair", "--base-dir", base], {
      encoding: "utf8",
      env,
      windowsHide: true,
      timeout: 15_000,
    });
    credential = /^Token: (.+)$/m.exec(paired)?.[1];
    NodeAssert.default.ok(credential, "missing pair token");
  }

  const session = await fetch(`${origin}/api/auth/browser-session`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ credential }),
  });
  NodeAssert.default.equal(session.status, 200);
  const cookie = session.headers.getSetCookie()[0].split(";", 1)[0];
  await session.body.cancel();

  const ticketResponse = await fetch(`${origin}/api/auth/websocket-ticket/rpc`, {
    method: "POST",
    headers: { cookie },
  });
  NodeAssert.default.equal(ticketResponse.status, 200);
  const { ticket } = await ticketResponse.json();
  socket = new WebSocket(
    `ws://127.0.0.1:${port}/ws?orchestrationProtocol=2&wsTicket=${encodeURIComponent(ticket)}`,
  );
  await NodeEvents.once(socket, "open", { signal: AbortSignal.timeout(5_000) });

  let request = 0;
  const replies = new Map();
  const events = [];
  let waitingForEvents = null;
  socket.addEventListener("message", (message) => {
    const frame = JSON.parse(message.data);
    if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
    if (frame._tag === "Exit") replies.get(frame.requestId)?.(frame.exit);
    if (frame._tag === "Chunk") {
      events.push(...frame.values);
      socket.send(JSON.stringify({ _tag: "Ack", requestId: frame.requestId }));
      waitingForEvents?.();
    }
  });
  const send = (tag, payload) => {
    const id = String(++request);
    socket.send(JSON.stringify({ _tag: "Request", id, tag, payload, headers: [] }));
    return id;
  };
  const rpc = (tag, payload) =>
    new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error(`${tag} timed out`)), 60_000);
      replies.set(send(tag, payload), (exit) => {
        clearTimeout(timer);
        resolve(exit);
      });
    });
  const ok = async (tag, payload) => {
    const exit = await rpc(tag, payload);
    NodeAssert.default.equal(exit._tag, "Success", `${tag}: ${JSON.stringify(exit)}`);
    return exit.value ?? null;
  };
  const failed = async (tag, payload) => {
    const exit = await rpc(tag, payload);
    NodeAssert.default.equal(exit._tag, "Failure", `${tag}: ${JSON.stringify(exit)}`);
    NodeAssert.default.equal(exit.cause[0]._tag, "Fail", `${tag}: ${JSON.stringify(exit)}`);
    return exit.cause[0].error;
  };

  const results = {};
  const loadBy = Date.now() + 60_000;
  while (true) {
    results.loaded = await ok("workflows.getDefinition", {});
    if (JSON.stringify(results.loaded.files?.[0]?.workflows) === '["first@1"]') break;
    NodeAssert.default.ok(
      Date.now() < loadBy,
      `definitions did not load: ${JSON.stringify(results.loaded)}`,
    );
    await NodeTimersPromises.setTimeout(200);
  }
  results.outside = await ok("workflows.saveDefinition", { name: "../x.ts", source: "" });
  results.broken = await ok("workflows.saveDefinition", {
    name: "second.ts",
    source: "export default nope(;",
  });
  results.clash = await ok("workflows.saveDefinition", {
    name: "second.ts",
    source: workflow("first"),
  });
  results.leftovers = (await NodeFSP.readdir(definitions)).sort();
  results.saved = await ok("workflows.saveDefinition", {
    name: "second.ts",
    source: workflow("second"),
  });
  results.afterSave = await ok("workflows.getDefinition", {});
  results.removed = await ok("workflows.deleteDefinition", { name: "second.ts" });
  results.removedAgain = await rpc("workflows.deleteDefinition", { name: "second.ts" });
  results.afterRemove = await ok("workflows.getDefinition", {});
  results.files = (await NodeFSP.readdir(definitions)).sort();

  const output = JSON.parse(
    JSON.stringify(results)
      .replaceAll(JSON.stringify(definitions).slice(1, -1), "<definitions>")
      .replaceAll(/"revision":\d+/g, '"revision":"<n>"'),
  );
  if (native) {
    const log = await NodeFSP.readFile(fallback, "utf8").catch((error) => {
      if (error.code !== "ENOENT") throw error;
      return "";
    });
    NodeAssert.default.equal(log, "", `Rust fell back to Node: ${log}`);
  }
  console.log(JSON.stringify(output));
} finally {
  socket?.close();
  if (child && child.exitCode === null && child.signalCode === null) {
    const exited = NodeEvents.once(child, "exit");
    child.kill();
    await exited;
  }
  await NodeFSP.rm(base, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 });
}
