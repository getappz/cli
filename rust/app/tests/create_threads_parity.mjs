// Paired Node/Rust cases for `create_threads`, called as a thread over disposable state. The only
// provider is a fixture Codex that hands the test the thread's MCP server. Needs rustc.
//
//   node rust/app/tests/create_threads_parity.mjs <Rust binary> [node|rust]
import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeEvents from "node:events";
import * as NodeFSP from "node:fs/promises";
import * as NodeNet from "node:net";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeReadline from "node:readline";
import * as NodeSqlite from "node:sqlite";
import * as NodeTest from "node:test";
import * as NodeTimersPromises from "node:timers/promises";
import * as NodeURL from "node:url";
import * as NodeUtil from "node:util";

const [binary, selected] = process.argv.slice(2);
NodeAssert.ok(binary, "Usage: node create_threads_parity.mjs <Rust binary> [node|rust]");
const root = NodeURL.fileURLToPath(new URL("../../../", import.meta.url));
const source = NodePath.join(root, "apps/server/src/bin.ts");
const peer = NodeURL.fileURLToPath(new URL("./fixtures/mcp_session_peer.mjs", import.meta.url));
const scratch = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-create-threads-"));
const codex = NodePath.join(scratch, "codex" + NodePath.extname(process.execPath));
const outcomes = new Map();

await NodeFSP.writeFile(
  NodePath.join(scratch, "codex.rs"),
  `fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--version") { println!("codex-cli 0.159.0"); return; }
    if args.windows(3).any(|args| args == ["mcp", "list", "--json"]) { println!("[]"); return; }
    if args.first().map(String::as_str) != Some("app-server") { std::process::exit(42); }
    let status = std::process::Command::new(${JSON.stringify(process.execPath)})
        .arg(${JSON.stringify(peer)}).status().unwrap();
    std::process::exit(status.code().unwrap_or(1));
}`,
);
NodeChildProcess.execFileSync("rustc", [NodePath.join(scratch, "codex.rs"), "-o", codex]);
NodeTest.after(() =>
  NodeFSP.rm(scratch, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 }),
);

async function waitFor(read, label) {
  const deadline = Date.now() + 60_000;
  for (;;) {
    const value = await read();
    if (value) return value;
    NodeAssert.ok(Date.now() < deadline, label());
    await NodeTimersPromises.setTimeout(100);
  }
}

async function dispatch({ origin, cookie }, tag, payload) {
  const ticketResponse = await fetch(origin + "/api/auth/websocket-ticket/rpc", {
    method: "POST",
    headers: { cookie },
  });
  NodeAssert.equal(ticketResponse.status, 200);
  const { ticket } = await ticketResponse.json();
  const socket = new WebSocket(
    origin.replace("http:", "ws:") +
      "/ws?orchestrationProtocol=2&wsTicket=" +
      encodeURIComponent(ticket),
  );
  const signal = AbortSignal.timeout(30_000);
  try {
    await NodeEvents.once(socket, "open", { signal });
    const messages = NodeEvents.on(socket, "message", { signal });
    socket.send(JSON.stringify({ _tag: "Request", id: "1", tag, headers: [], payload }));
    for await (const [event] of messages) {
      const frame = JSON.parse(event.data);
      if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
      if (frame._tag === "Exit" && frame.requestId === "1") {
        NodeAssert.equal(frame.exit._tag, "Success", JSON.stringify(frame.exit));
        return;
      }
    }
  } finally {
    socket.close();
  }
}

/** The HTTP server Node gives a provider. */
function overHttp({ url, http_headers }) {
  let session;
  return async (method, params) => {
    const response = await fetch(url, {
      method: "POST",
      headers: {
        ...http_headers,
        accept: "application/json, text/event-stream",
        "content-type": "application/json",
        "mcp-protocol-version": "2025-06-18",
        ...(session ? { "mcp-session-id": session } : {}),
      },
      body: JSON.stringify({ jsonrpc: "2.0", id: 1, method, params }),
      signal: AbortSignal.timeout(60_000),
    });
    const text = await response.text();
    NodeAssert.equal(response.status, 200, text);
    session ??= response.headers.get("mcp-session-id");
    return response.headers.get("content-type").startsWith("text/event-stream")
      ? JSON.parse(
          text
            .split("\n")
            .find((line) => line.startsWith("data: "))
            .slice(6),
        )
      : JSON.parse(text);
  };
}

/** The stdio bridge Rust gives a provider. */
function overStdio({ command, args }, env, children) {
  const child = NodeChildProcess.spawn(command, args, {
    env,
    stdio: ["pipe", "pipe", "inherit"],
    windowsHide: true,
  });
  children.push(child);
  const lines = NodeReadline.createInterface({ input: child.stdout })[Symbol.asyncIterator]();
  return async (method, params) => {
    child.stdin.write(JSON.stringify({ jsonrpc: "2.0", id: 1, method, params }) + "\n");
    const { value } = await lines.next();
    NodeAssert.ok(value, "The MCP bridge closed");
    return JSON.parse(value);
  };
}

async function mcpClient(post) {
  await post("initialize", {
    protocolVersion: "2025-06-18",
    capabilities: {},
    clientInfo: { name: "create threads parity", version: "1" },
  });
  return {
    tools: async () => (await post("tools/list", {})).result.tools,
    create: async (args) => {
      const data = await post("tools/call", { name: "create_threads", arguments: args });
      return data.error ? { isError: true, rpcError: data.error } : data.result;
    },
  };
}

/** Starts one server with one running parent thread and runs `run` as that thread. */
async function withParent(native, run) {
  const reservation = NodeNet.createServer().listen(0, "127.0.0.1");
  await NodeEvents.once(reservation, "listening");
  const { port } = reservation.address();
  await new Promise((done) => reservation.close(done));
  const origin = "http://127.0.0.1:" + port;
  const home = await NodeFSP.mkdtemp(NodePath.join(scratch, "home-"));
  const state = NodePath.join(home, "userdata");
  const workspace = NodePath.join(home, "workspace");
  await NodeFSP.mkdir(state, { recursive: true });
  await NodeFSP.mkdir(workspace);
  await NodeFSP.writeFile(
    NodePath.join(state, "settings.json"),
    JSON.stringify({
      providerInstances: {
        codex: { driver: "codex", enabled: true, config: { binaryPath: codex } },
        off: { driver: "codex", enabled: false, config: { binaryPath: codex } },
        // Each names a CLI that is not there.
        ...Object.fromEntries(
          ["pi", "opencode", "muse"].map((driver) => [
            "no-" + driver,
            { driver, enabled: true, config: { binaryPath: NodePath.join(home, "no-" + driver) } },
          ]),
        ),
      },
    }),
  );
  const env = Object.fromEntries(
    Object.entries(process.env).filter(([key]) =>
      /^(PATH|SYSTEMROOT|WINDIR|SYSTEMDRIVE|COMSPEC|PATHEXT|TEMP|TMP|TMPDIR)$/i.test(key),
    ),
  );
  const fallback = NodePath.join(home, "fallback.log");
  const mcpFile = NodePath.join(home, "mcp.json");
  Object.assign(env, {
    HOME: home,
    USERPROFILE: home,
    T3CODE_HOME: home,
    CODEX_HOME: NodePath.join(home, "codex"),
    T3CODE_TELEMETRY_ENABLED: "false",
    RUST_ANYTHING_FALLBACK_LOG: fallback,
    T3_PEER_MCP: mcpFile,
    // Rust queues new turns on a loaded host; Node has no such gate.
    T3CODE_IGNORE_HOST_LOAD: "1",
    CI: "1",
  });
  const command = native ?? process.execPath;
  const prefix = native ? [] : [source];
  const child = NodeChildProcess.spawn(
    command,
    [
      ...prefix,
      "serve",
      "--host",
      "127.0.0.1",
      "--port",
      String(port),
      "--base-dir",
      home,
      "--no-browser",
      "--dev-url",
      "http://127.0.0.1:1",
    ],
    { cwd: root, env, stdio: ["ignore", "pipe", "pipe"], windowsHide: true },
  );
  const closed = NodeEvents.once(child, "close");
  void closed.catch(() => {});
  let logs = "";
  for (const stream of [child.stdout, child.stderr]) {
    stream.setEncoding("utf8").on("data", (chunk) => {
      logs = (logs + chunk).slice(-4096);
    });
  }
  const cli = (...args) =>
    NodeChildProcess.execFileSync(command, [...prefix, ...args, "--base-dir", home], {
      cwd: root,
      env,
      encoding: "utf8",
      timeout: 60_000,
      windowsHide: true,
    });
  const children = [];
  try {
    await waitFor(
      async () => {
        NodeAssert.equal(child.exitCode, null, logs);
        const response = await fetch(origin + "/.well-known/t3/environment", {
          signal: AbortSignal.timeout(1000),
        }).catch(() => null);
        await response?.body?.cancel();
        return response?.ok;
      },
      () => "Server did not start\n" + logs,
    );
    cli("project", "add", workspace);
    const credential = cli(
      "pair",
      "--scope",
      "orchestration:read",
      "--scope",
      "orchestration:operate",
    )
      .match(/^Token: (.+)$/m)[1]
      .trim();
    const browser = await fetch(origin + "/api/auth/browser-session", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ credential }),
    });
    NodeAssert.equal(browser.status, 200);
    await browser.body.cancel();
    using db = new NodeSqlite.DatabaseSync(NodePath.join(state, "statev2.sqlite"), {
      readOnly: true,
    });
    db.exec("PRAGMA busy_timeout=5000");
    const { project_id: projectId } = db
      .prepare("SELECT project_id FROM projection_projects")
      .get();
    await dispatch(
      { origin, cookie: browser.headers.getSetCookie()[0].split(";", 1)[0] },
      "orchestration.launchThread",
      {
        commandId: "parent",
        threadId: "parent",
        projectId,
        title: "Parent",
        modelSelection: { instanceId: "codex", model: "gpt-5.4" },
        runtimeMode: "auto-accept-edits",
        interactionMode: "default",
        workspaceStrategy: { type: "root" },
        initialMessage: { text: "hold", attachments: [] },
      },
    );
    const mcp = await waitFor(
      () => NodeFSP.readFile(mcpFile, "utf8").then(JSON.parse, () => undefined),
      () => "The provider was not opened\n" + logs,
    );
    const post = mcp.url ? overHttp(mcp) : overStdio(mcp, env, children);
    await run({ agent: await mcpClient(post), db });
    if (native) {
      NodeAssert.equal(await NodeFSP.readFile(fallback, "utf8").catch(() => ""), "");
    }
  } finally {
    for (const bridge of children) bridge.kill();
    if (child.exitCode === null && child.signalCode === null) child.kill();
    await closed.catch(() => {});
  }
}

function failure(result) {
  const text = result.content?.[0]?.text ?? "";
  const body = result.structuredContent ?? (text.startsWith("{") ? JSON.parse(text) : {});
  // A schema refusal carries no code, and each server words it its own way.
  return body.code === undefined ? "rejected" : { code: body.code, message: body.message };
}

/** What a caller sees of a result, without generated ids. */
function outcome(result) {
  if (result.rpcError) return "rejected";
  if (result.isError) return failure(result);
  return result.structuredContent.threads.map(({ threadId: _, link: __, runId, ...rest }) => ({
    ...rest,
    ran: runId !== null,
  }));
}

async function cases({ agent, db }) {
  const seen = {};
  seen.listed = (await agent.tools()).some(({ name }) => name === "create_threads");
  const args = {
    clientRequestId: "one",
    threads: [
      {},
      { title: "Named", runtimeMode: "approval-required", interactionMode: "plan" },
      { prompt: "Go\nmore" },
      { prompt: "x".repeat(100), target: { driverKind: "codex", model: "gpt-5.4" } },
    ],
  };
  const first = await agent.create(args);
  // A prompted thread's run status at return depends on timing; the replay reads it once settled.
  seen.created = outcome(first).map((thread) =>
    thread.ran ? { ...thread, status: undefined } : thread,
  );
  const started = db.prepare(
    "SELECT count(*) AS count FROM orchestration_v2_projection_runs WHERE thread_id<>'parent' AND status='running'",
  );
  await waitFor(
    () => started.get().count === 2,
    () => "The prompted threads did not start",
  );
  const replay = await agent.create(args);
  seen.replayed = outcome(replay);
  const ids = (result) => result.structuredContent?.threads.map(({ threadId }) => threadId);
  seen["replay kept ids"] = NodeUtil.isDeepStrictEqual(ids(first), ids(replay));

  for (const [label, target] of Object.entries({
    "unknown instance": { providerInstanceId: "absent" },
    "disabled instance": { providerInstanceId: "off" },
    "missing Pi": { providerInstanceId: "no-pi" },
    "missing OpenCode": { providerInstanceId: "no-opencode" },
    "missing Muse": { providerInstanceId: "no-muse" },
    "unknown model": { model: "nope" },
    "unknown driver": { driverKind: "nothing" },
    "driver of another instance": { providerInstanceId: "codex", driverKind: "pi" },
    "unknown option": { options: { nope: "1" } },
    "bad option value": { options: { reasoningEffort: "nope" } },
  })) {
    seen[label] = outcome(await agent.create({ threads: [{ target }] }));
  }
  seen["broader runtime"] = outcome(
    await agent.create({ threads: [{ runtimeMode: "full-access" }] }),
  );
  // Node's schema refuses these before the tool runs, so only the refusal compares.
  for (const [label, count] of [
    ["no threads", 0],
    ["too many threads", 21],
  ]) {
    const result = await agent.create({ threads: Array.from({ length: count }, () => ({})) });
    seen[label] = Boolean(result.isError);
  }
  seen["partial failure"] = outcome(
    await agent.create({
      clientRequestId: "two",
      threads: [{ title: "Kept" }, { runtimeMode: "full-access" }],
    }),
  );

  seen.records = db
    .prepare(
      `SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id<>'parent'`,
    )
    .all()
    .map(({ payload_json }) => JSON.parse(payload_json))
    .map((thread) => ({
      title: thread.title,
      renamed: thread.titleRenamed ?? false,
      runtimeMode: thread.runtimeMode,
      interactionMode: thread.interactionMode,
      branch: thread.branch,
      worktreePath: thread.worktreePath,
      createdBy: thread.createdBy,
      creationSource: thread.creationSource,
      parent: thread.lineage.parentThreadId,
    }))
    .sort((left, right) => left.title.localeCompare(right.title));
  seen.timeline = db
    .prepare(
      `SELECT payload_json FROM orchestration_v2_projection_turn_items
        WHERE thread_id='parent' AND type='thread_created' ORDER BY ordinal`,
    )
    .all()
    .map(({ payload_json }) => JSON.parse(payload_json))
    .map((item) => ({
      title: item.title,
      status: item.status,
      model: item.targetModel,
      instance: item.targetProviderInstanceId,
      ran: item.targetRunId !== null,
    }));
  return seen;
}

for (const [name, native] of [
  ["node", undefined],
  ["rust", NodePath.resolve(binary)],
]) {
  if (selected && selected !== name) continue;
  NodeTest.test(name + " create_threads", { timeout: 600_000 }, () =>
    withParent(native, async (parent) => {
      const seen = await cases(parent);
      outcomes.set(name, seen);
      NodeAssert.equal(seen.listed, true);
      NodeAssert.equal(seen.created.length, 4, JSON.stringify(seen.created));
      if (selected || process.env.DUMP) console.log("SEEN " + JSON.stringify(seen));
    }),
  );
}

NodeTest.test("Node and Rust decided alike", { skip: selected !== undefined }, () => {
  const node = outcomes.get("node");
  const rust = outcomes.get("rust");
  NodeAssert.ok(node && rust, "both servers must have run");
  const differences = Object.keys(node)
    .filter((label) => !NodeUtil.isDeepStrictEqual(node[label], rust[label]))
    .map((label) => ({ label, node: node[label], rust: rust[label] }));
  NodeAssert.deepEqual(differences, []);
});
