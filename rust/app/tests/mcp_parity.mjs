// Shared harness for paired Node/Rust cases over MCP and the browser RPC socket. Each server runs
// on disposable state with no provider; cases seed the projection database directly.
import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeCrypto from "node:crypto";
import * as NodeEvents from "node:events";
import * as NodeFSP from "node:fs/promises";
import * as NodeNet from "node:net";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import * as NodeTest from "node:test";
import * as NodeTimersPromises from "node:timers/promises";
import * as NodeURL from "node:url";

const root = NodeURL.fileURLToPath(new URL("../../../", import.meta.url));
const source = NodePath.join(root, "apps/server/src/bin.ts");
const read = "orchestration:read";
const operate = "orchestration:operate";
const devCredential = "mcp-parity-disposable-credential";

// Recent, so that Node does not settle the seeded threads as inactive.
export const seededAt = new Date(Date.now() - 120_000).toISOString();

async function withServer(native, run) {
  const reservation = NodeNet.createServer().listen(0, "127.0.0.1");
  await NodeEvents.once(reservation, "listening");
  const { port } = reservation.address();
  await new Promise((done) => reservation.close(done));
  const origin = "http://127.0.0.1:" + port;
  const home = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-mcp-parity-"));
  const fallback = NodePath.join(home, "fallback.log");
  const env = Object.fromEntries(
    Object.entries(process.env).filter(([key]) =>
      /^(PATH|SYSTEMROOT|WINDIR|SYSTEMDRIVE|COMSPEC|PATHEXT|TEMP|TMP|TMPDIR)$/i.test(key),
    ),
  );
  Object.assign(env, {
    HOME: home,
    USERPROFILE: home,
    T3CODE_HOME: home,
    T3CODE_TELEMETRY_ENABLED: "false",
    T3CODE_DEV_AUTH_TOKEN: devCredential,
    RUST_ANYTHING_FALLBACK_LOG: fallback,
    CI: "1",
  });
  const argv = ["serve", "--host", "127.0.0.1", "--port", String(port), "--base-dir", home];
  argv.push("--no-browser", "--dev-url", "http://127.0.0.1:1");
  const child = NodeChildProcess.spawn(
    native ?? process.execPath,
    native ? argv : [source, ...argv],
    { cwd: root, env, stdio: ["ignore", "pipe", "pipe"], windowsHide: true },
  );
  const closed = NodeEvents.once(child, "close");
  void closed.catch(() => {});
  let output = "";
  for (const stream of [child.stdout, child.stderr]) {
    stream.setEncoding("utf8").on("data", (chunk) => {
      output = (output + chunk).slice(-4096);
    });
  }
  const request = (path, options) =>
    fetch(origin + path, { signal: AbortSignal.timeout(20_000), ...options });
  try {
    const deadline = Date.now() + 300_000;
    for (;;) {
      await Promise.race([
        NodeTimersPromises.setTimeout(100),
        closed.then(([code, signal]) => {
          throw new Error(`Fixture server exited (${code ?? signal})\n${output}`);
        }),
      ]);
      try {
        const response = await request("/.well-known/t3/environment", {
          signal: AbortSignal.timeout(1000),
        });
        await response.body?.cancel();
        if (response.ok) break;
        throw new Error("Readiness response: " + response.status);
      } catch (error) {
        if (Date.now() >= deadline) {
          throw new Error("Fixture server did not start\n" + output, { cause: error });
        }
      }
    }
    const browser = await request("/api/auth/browser-session", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        credential: native
          ? NodeChildProcess.execFileSync(
              native,
              [
                "pair",
                "--base-dir",
                home,
                ...[read, operate, "preview:operate", "settings:write", "providers:manage"].flatMap(
                  (s) => ["--scope", s],
                ),
              ],
              { cwd: root, env, encoding: "utf8", timeout: 30_000, windowsHide: true },
            ).match(/^Token: (\S+)/m)[1]
          : devCredential,
      }),
    });
    NodeAssert.equal(browser.status, 200, await browser.text());
    const state = NodePath.join(home, "userdata");
    const cookie = browser.headers.getSetCookie()[0].split(";", 1)[0];
    await run({
      native: native !== null,
      home,
      state,
      request,
      client: async (access, thread, headers) =>
        client(request, await credential(state, access, thread), headers),
      rpc: (tag, payload) => rpc({ origin, request, cookie }, tag, payload),
    });
    if (native) {
      NodeAssert.equal(
        await NodeFSP.readFile(fallback, "utf8").catch((error) => {
          if (error.code !== "ENOENT") throw error;
          return "";
        }),
        "",
      );
    }
  } finally {
    if (child.exitCode === null && child.signalCode === null) child.kill();
    await closed.catch(() => {});
    await NodeFSP.rm(home, { recursive: true, force: true, maxRetries: 4, retryDelay: 100 });
  }
}

export function open(state) {
  const db = new NodeSqlite.DatabaseSync(NodePath.join(state, "statev2.sqlite"));
  db.exec("PRAGMA busy_timeout=3000");
  return db;
}

async function credential(state, access, thread) {
  const sid = NodeCrypto.randomUUID();
  // Rust takes only the exact scopes of an access level.
  const scopes = access === "read-only" ? [read] : [read, operate];
  if (access === "full-access") scopes.push("settings:write", "source-control:write");
  const iat = Date.now();
  const exp = iat + 600_000;
  using db = open(state);
  db.prepare(
    `INSERT INTO auth_sessions
      (session_id,subject,scopes,method,client_label,client_device_type,issued_at,expires_at)
      VALUES (?,'mcp-client',?,'bearer-access-token','Parity fixture','bot',?,?)`,
  ).run(sid, JSON.stringify(scopes), new Date(iat).toISOString(), new Date(exp).toISOString());
  if (thread) {
    // Rust only: the rows that bind an MCP session to the thread whose turn issued it.
    db.exec(`CREATE TABLE IF NOT EXISTS native_agent_mcp_sessions(
      session_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, run_id TEXT NOT NULL)`);
    db.prepare(`INSERT OR IGNORE INTO native_provider_jobs
      (run_id,thread_id,project_id,selection,mode,prompt,state)
      VALUES (?,?,'parity-project','{}','full-access','','running')`).run(thread, thread);
    db.prepare("INSERT INTO native_agent_mcp_sessions VALUES (?,?,?)").run(sid, thread, thread);
  }
  const key = await NodeFSP.readFile(NodePath.join(state, "secrets/server-signing-key.bin"));
  const claims = {
    v: 1,
    kind: "session",
    sid,
    sub: "mcp-client",
    scopes,
    method: "bearer-access-token",
    rtc: access === "read-only" ? undefined : access,
    // A limited access level below full needs the OAuth grant marker.
    ...(access === "approval-required" ? { mcp: 1 } : {}),
    iat,
    exp,
  };
  const payload = Buffer.from(JSON.stringify(claims)).toString("base64url");
  return payload + "." + NodeCrypto.createHmac("sha256", key).update(payload).digest("base64url");
}

async function mcp(request, token, method, params, sessionId, headers, notified = []) {
  const response = await request("/mcp", {
    method: "POST",
    headers: {
      authorization: "Bearer " + token,
      accept: "application/json, text/event-stream",
      "content-type": "application/json",
      "mcp-protocol-version": "2025-06-18",
      ...(sessionId ? { "mcp-session-id": sessionId } : {}),
      ...headers,
    },
    body: JSON.stringify({ jsonrpc: "2.0", id: 1, method, params }),
  });
  const text = await response.text();
  NodeAssert.equal(response.status, 200, text);
  const messages = response.headers.get("content-type").startsWith("text/event-stream")
    ? text
        .split("\n")
        .filter((line) => line.startsWith("data: "))
        .map((line) => JSON.parse(line.slice(6)))
    : [JSON.parse(text)];
  notified.push(...messages.filter((message) => !("id" in message)).map(({ method }) => method));
  const data = messages.find((message) => "id" in message);
  if (data.error) return { rpcError: data.error };
  return method === "initialize" ? response.headers.get("mcp-session-id") : data.result;
}

async function client(request, token, headers) {
  const notified = [];
  const send = (method, params, sessionId) =>
    mcp(request, token, method, params, sessionId, headers, notified);
  const sessionId = await send("initialize", {
    protocolVersion: "2025-06-18",
    capabilities: {},
    clientInfo: { name: "mcp parity", version: "1" },
  });
  return {
    tools: async () => (await send("tools/list", {}, sessionId)).tools,
    call: (name, args) => send("tools/call", { name, arguments: args }, sessionId),
    notified,
  };
}

async function rpc({ origin, request, cookie }, tag, payload) {
  const ticketResponse = await request("/api/auth/websocket-ticket/rpc", {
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
  const signal = AbortSignal.timeout(20_000);
  const chunks = [];
  try {
    await NodeEvents.once(socket, "open", { signal });
    const messages = NodeEvents.on(socket, "message", { signal });
    socket.send(JSON.stringify({ _tag: "Request", id: "1", tag, headers: [], payload }));
    for await (const [event] of messages) {
      const frame = JSON.parse(event.data);
      if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
      // A server holds a stream's next chunk until this one is acknowledged.
      if (frame._tag === "Chunk" && frame.requestId === "1") {
        chunks.push(...frame.values);
        socket.send(JSON.stringify({ _tag: "Ack", requestId: "1" }));
      }
      if (frame._tag === "Exit" && frame.requestId === "1") {
        return chunks.length > 0 ? { ...frame.exit, chunks } : frame.exit;
      }
    }
  } finally {
    socket.close();
  }
}

export function seedProject(state, workspaceRoot, projectId = "parity-project") {
  using db = open(state);
  db.prepare(
    `INSERT OR IGNORE INTO projection_projects
      (project_id,title,workspace_root,scripts_json,created_at,updated_at)
      VALUES (?,'Parity fixture',?,'[]',?,?)`,
  ).run(projectId, workspaceRoot, seededAt, seededAt);
}

export function seedThread(state, threadId, thread = {}) {
  using db = open(state);
  const payload = {
    id: threadId,
    projectId: "parity-project",
    title: threadId,
    modelSelection: { instanceId: "codex", model: "gpt-5.4" },
    providerInstanceId: "codex",
    createdBy: "user",
    creationSource: "web",
    runtimeMode: "full-access",
    interactionMode: "default",
    branch: null,
    worktreePath: null,
    activeProviderThreadId: null,
    forkedFrom: null,
    createdAt: seededAt,
    updatedAt: seededAt,
    archivedAt: null,
    deletedAt: null,
    lineage: { rootThreadId: threadId, parentThreadId: null, relationshipToParent: null },
    ...thread,
  };
  db.prepare(
    `INSERT INTO orchestration_v2_projection_threads
      (thread_id,project_id,title,default_provider,provider_instance_id,runtime_mode,
       interaction_mode,created_at,updated_at,archived_at,payload_json)
      VALUES (?,?,?,'codex','codex',?,?,?,?,?,?)`,
  ).run(
    threadId,
    payload.projectId,
    threadId,
    payload.runtimeMode,
    payload.interactionMode,
    seededAt,
    seededAt,
    payload.archivedAt,
    JSON.stringify(payload),
  );
}

export function threadRow(state, threadId) {
  using db = open(state);
  const stored = db
    .prepare("SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?")
    .get(threadId);
  return JSON.parse(stored.payload_json);
}

/** A tool result without the fields that differ only by server. */
export function outcome(result) {
  if (result.rpcError) return { rpcError: result.rpcError.code };
  if (!result.isError) return result.structuredContent;
  // Effect's toolkit adds its own error tag in `_meta`; Rust sends the same message without it.
  const { content, _meta, ...rest } = result;
  return { ...rest, text: content[0].text };
}

/**
 * Runs `cases` against Node and the Rust binary, then compares what each recorded.
 * Usage: node <script> <Rust binary> [node|rust]
 */
export function paired(name, cases) {
  const [binary, selected] = process.argv.slice(2);
  NodeAssert.ok(binary, `Usage: node ${process.argv[1]} <Rust binary> [node|rust]`);
  const outcomes = new Map();
  for (const [side, native] of [
    ["node", null],
    ["rust", NodePath.resolve(binary)],
  ]) {
    if (selected && side !== selected) continue;
    NodeTest.test(`${side} ${name}`, () =>
      withServer(native, async (context) => {
        const seen = {};
        outcomes.set(side, seen);
        await cases(context, seen);
        if (process.env.PARITY_PRINT) console.log(JSON.stringify(seen, null, 1));
      }),
    );
  }
  NodeTest.test("Node and Rust agree", { skip: selected !== undefined }, () => {
    const node = outcomes.get("node");
    const rust = outcomes.get("rust");
    NodeAssert.ok(node && rust, "both servers must have run");
    const differences = [...new Set([...Object.keys(node), ...Object.keys(rust)])]
      .filter(
        (label) => JSON.stringify(sorted(node[label])) !== JSON.stringify(sorted(rust[label])),
      )
      .map((label) => ({ label, node: node[label], rust: rust[label] }));
    NodeAssert.deepEqual(differences, []);
  });
}

/** Key order is not part of the answer. */
function sorted(value) {
  if (Array.isArray(value)) return value.map(sorted);
  if (value === null || typeof value !== "object") return value;
  return Object.fromEntries(
    Object.keys(value)
      .sort()
      .map((key) => [key, sorted(value[key])]),
  );
}
