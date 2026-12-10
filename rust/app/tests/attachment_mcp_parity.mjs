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

const [binary, selected] = process.argv.slice(2);
NodeAssert.ok(
  binary,
  "Usage: node rust/app/tests/attachment_mcp_parity.mjs <Rust binary> [node|rust]",
);
const root = NodeURL.fileURLToPath(new URL("../../../", import.meta.url));
const source = NodePath.join(root, "apps/server/src/bin.ts");
const prepare = "t3_attachment_prepare_upload";
const discard = "t3_attachment_discard";
const read = "orchestration:read";
const operate = "orchestration:operate";
const devCredential = "attachment-mcp-parity-disposable-credential";
const bytes = "attachment parity fixture";
const upload = {
  type: "file",
  name: "fixture.txt",
  mimeType: "text/plain",
  sizeBytes: Buffer.byteLength(bytes),
};

async function withServer(native, run) {
  const reservation = NodeNet.createServer().listen(0, "127.0.0.1");
  await NodeEvents.once(reservation, "listening");
  const { port } = reservation.address();
  await new Promise((done) => reservation.close(done));
  const origin = "http://127.0.0.1:" + port;
  const home = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-attachment-mcp-"));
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
  const argv = [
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
  ];
  const child = NodeChildProcess.spawn(
    native ?? process.execPath,
    native ? argv : [source, ...argv],
    {
      cwd: root,
      env,
      stdio: ["ignore", "pipe", "pipe"],
      windowsHide: true,
    },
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
    fetch(origin + path, { signal: AbortSignal.timeout(10_000), ...options });
  try {
    const deadline = Date.now() + 300_000;
    for (;;) {
      await Promise.race([
        NodeTimersPromises.setTimeout(100),
        closed.then(([code, signal]) => {
          throw new Error(`Attachment fixture server exited (${code ?? signal})\n${output}`);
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
          throw new Error("Attachment fixture server did not start\n" + output, { cause: error });
        }
      }
    }
    const state = NodePath.join(home, "userdata");
    await NodeFSP.writeFile(
      NodePath.join(state, "settings.json"),
      '{"linkedEnvironmentsEnabled":true}',
    );
    const browser = await request("/api/auth/browser-session", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        credential: native
          ? NodeChildProcess.execFileSync(
              native,
              ["pair", "--base-dir", home, "--scope", read, "--scope", operate],
              { cwd: root, env, encoding: "utf8", timeout: 30_000, windowsHide: true },
            )
              .match(/^Token: (.+)$/m)?.[1]
              .trim()
          : devCredential,
      }),
    });
    NodeAssert.equal(browser.status, 200, await browser.text());
    await run({
      state,
      origin,
      request,
      cookie: browser.headers.getSetCookie()[0].split(";", 1)[0],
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

async function credential(state, access, { linked = false, thread } = {}) {
  const sid = NodeCrypto.randomUUID();
  const scopes =
    access === "read-only" ? [read] : [read, operate, "settings:write", "source-control:write"];
  const iat = Date.now();
  const exp = iat + 120_000;
  using db = new NodeSqlite.DatabaseSync(NodePath.join(state, "statev2.sqlite"));
  db.exec("PRAGMA busy_timeout=3000");
  db.prepare(
    `INSERT INTO auth_sessions
      (session_id,subject,scopes,method,client_label,client_device_type,issued_at,expires_at)
      VALUES (?,'mcp-client',?,'bearer-access-token','Attachment fixture','bot',?,?)`,
  ).run(sid, JSON.stringify(scopes), new Date(iat).toISOString(), new Date(exp).toISOString());
  if (thread) {
    // Seed only the authorization rows. There is no provider process or queued job.
    db.exec(`CREATE TABLE IF NOT EXISTS native_agent_mcp_sessions(
      session_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, run_id TEXT NOT NULL)`);
    db.prepare(`INSERT OR IGNORE INTO native_provider_jobs
      (run_id,thread_id,project_id,selection,mode,prompt,state)
      VALUES (?,?,'fixture','{}','full-access','','running')`).run(thread, thread);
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
    ...(linked ? { plk: 1 } : {}),
    iat,
    exp,
  };
  const payload = Buffer.from(JSON.stringify(claims)).toString("base64url");
  return payload + "." + NodeCrypto.createHmac("sha256", key).update(payload).digest("base64url");
}

async function mcp(request, token, method, params, sessionId) {
  const response = await request("/mcp", {
    method: "POST",
    headers: {
      authorization: "Bearer " + token,
      accept: "application/json, text/event-stream",
      "content-type": "application/json",
      "mcp-protocol-version": "2025-06-18",
      ...(sessionId ? { "mcp-session-id": sessionId } : {}),
    },
    body: JSON.stringify({ jsonrpc: "2.0", id: 1, method, params }),
  });
  const text = await response.text();
  NodeAssert.equal(response.status, 200, text);
  const data = response.headers.get("content-type").startsWith("text/event-stream")
    ? JSON.parse(
        text
          .split("\n")
          .find((line) => line.startsWith("data: "))
          .slice(6),
      )
    : JSON.parse(text);
  NodeAssert.equal(data.error, undefined, JSON.stringify(data.error));
  return method === "initialize" ? response.headers.get("mcp-session-id") : data.result;
}

async function claimThroughQueuedEdit({ state, origin, request, cookie }, native, attachment) {
  const threadId = "attachment-thread";
  const projectId = "attachment-project";
  const runId = "attachment-queued";
  const messageId = "attachment-message";
  const at = new Date().toISOString();
  const modelSelection = { instanceId: "codex", model: "gpt-5.4" };
  using db = new NodeSqlite.DatabaseSync(NodePath.join(state, "statev2.sqlite"));
  db.exec("PRAGMA busy_timeout=3000; BEGIN IMMEDIATE");
  db.prepare(
    `INSERT INTO projection_projects
      (project_id,title,workspace_root,scripts_json,created_at,updated_at)
      VALUES (?,'Attachment fixture',?,'[]',?,?)`,
  ).run(projectId, NodePath.dirname(state), at, at);
  db.prepare(
    `INSERT INTO orchestration_v2_projection_threads
      (thread_id,project_id,title,default_provider,provider_instance_id,runtime_mode,
       interaction_mode,created_at,updated_at,payload_json)
      VALUES (?,?,'Attachment fixture','codex','codex','full-access','default',?,?,?)`,
  ).run(
    threadId,
    projectId,
    at,
    at,
    JSON.stringify({
      id: threadId,
      projectId,
      title: "Attachment fixture",
      modelSelection,
      providerInstanceId: "codex",
      createdBy: "user",
      creationSource: "web",
      runtimeMode: "full-access",
      interactionMode: "default",
      branch: null,
      worktreePath: null,
      activeProviderThreadId: null,
      forkedFrom: null,
      createdAt: at,
      updatedAt: at,
      archivedAt: null,
      deletedAt: null,
      lineage: { rootThreadId: threadId, parentThreadId: null, relationshipToParent: null },
    }),
  );
  db.prepare(
    `INSERT INTO orchestration_v2_projection_runs
      (run_id,thread_id,ordinal,provider,provider_instance_id,status,requested_at,payload_json)
      VALUES (?,?,1,'codex','codex','queued',?,?)`,
  ).run(
    runId,
    threadId,
    at,
    JSON.stringify({
      id: runId,
      threadId,
      ordinal: 1,
      queuePosition: 1,
      queueHeld: true,
      providerInstanceId: "codex",
      modelSelection,
      providerThreadId: null,
      userMessageId: messageId,
      rootNodeId: null,
      activeAttemptId: null,
      status: "queued",
      requestedAt: at,
      startedAt: null,
      completedAt: null,
      checkpointId: null,
      contextHandoffId: null,
    }),
  );
  db.prepare(
    `INSERT INTO orchestration_v2_projection_messages
      (message_id,thread_id,run_id,role,streaming,created_at,updated_at,payload_json)
      VALUES (?,?,?,'user',0,?,?,?)`,
  ).run(
    messageId,
    threadId,
    runId,
    at,
    at,
    JSON.stringify({
      id: messageId,
      threadId,
      runId,
      nodeId: null,
      role: "user",
      text: "Held fixture",
      createdBy: "user",
      creationSource: "web",
      attachments: [],
      streaming: false,
      createdAt: at,
      updatedAt: at,
    }),
  );
  if (native) {
    db.prepare(
      `INSERT INTO native_provider_jobs(run_id,thread_id,project_id,selection,mode,prompt,state)
        VALUES (?,?,?,?,'full-access','Held fixture','queued')`,
    ).run(runId, threadId, projectId, JSON.stringify(modelSelection));
  }
  db.exec("COMMIT");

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
  const signal = AbortSignal.timeout(10_000);
  try {
    await NodeEvents.once(socket, "open", { signal });
    const messages = NodeEvents.on(socket, "message", { signal });
    socket.send(
      JSON.stringify({
        _tag: "Request",
        id: "1",
        tag: "orchestration.dispatchCommand",
        headers: [],
        payload: {
          type: "queued-run.edit",
          commandId: "claim-attachment",
          threadId,
          runId,
          text: "Held fixture with attachment",
          attachments: [attachment],
        },
      }),
    );
    for await (const [event] of messages) {
      const frame = JSON.parse(event.data);
      if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
      if (frame._tag !== "Exit" || frame.requestId !== "1") continue;
      NodeAssert.equal(frame.exit._tag, "Success", JSON.stringify(frame.exit));
      break;
    }
  } finally {
    socket.close();
  }
  const row = db
    .prepare("SELECT payload_json FROM orchestration_v2_projection_messages WHERE message_id=?")
    .get(messageId);
  const [claimed] = JSON.parse(row.payload_json).attachments;
  NodeAssert.match(claimed.id, /^attachment-thread-[a-f0-9-]+-txt$/);
  return claimed.id;
}

async function expireUrl(state, native, relativeUrl) {
  const [payload] = relativeUrl.split("/").at(-1).split(".");
  const claims = JSON.parse(Buffer.from(payload, "base64url"));
  if (native) {
    claims.iat = Date.now() - 2000;
    claims.exp = Date.now() - 1000;
  } else {
    claims.expiresAt = Date.now() - 1000;
  }
  const key = await NodeFSP.readFile(
    NodePath.join(
      state,
      "secrets",
      native ? "server-signing-key.bin" : "asset-access-signing-key.bin",
    ),
  );
  const expired = Buffer.from(JSON.stringify(claims)).toString("base64url");
  const signature = NodeCrypto.createHmac("sha256", key).update(expired).digest("base64url");
  return "/api/attachments/upload/" + expired + "." + signature;
}

for (const [name, native] of [
  ["node", null],
  ["rust", NodePath.resolve(binary)],
]) {
  if (selected && name !== selected) continue;
  NodeTest.test(name + " MCP attachment preparation and scoped discard", (test) =>
    withServer(native, async (context) => {
      const { state, origin, request } = context;
      const owner = await credential(state, "full-access", { linked: true });
      const foreign = await credential(state, "full-access");
      const readOnly = await credential(state, "read-only", { linked: true });
      const sessions = new Map();
      const initialize = async (token) => {
        sessions.set(
          token,
          await mcp(request, token, "initialize", {
            protocolVersion: "2025-06-18",
            capabilities: {},
            clientInfo: { name: "attachment parity", version: "1" },
          }),
        );
      };
      await Promise.all([owner, foreign, readOnly].map(initialize));
      const call = (token, name, args) =>
        mcp(request, token, "tools/call", { name, arguments: args }, sessions.get(token));
      const { tools } = await mcp(request, owner, "tools/list", {}, sessions.get(owner));
      for (const tool of [prepare, discard]) {
        NodeAssert.ok(
          tools.some(({ name }) => name === tool),
          tool + " must be listed",
        );
      }
      const issued = await call(owner, prepare, { upload });
      NodeAssert.ok(!issued.isError, JSON.stringify(issued));
      const { attachmentId, relativeUrl, uploadUrl, expiresAt } = issued.structuredContent;
      NodeAssert.match(attachmentId, /^pending-[a-f0-9-]+-txt$/);
      NodeAssert.match(relativeUrl, /^\/api\/attachments\/upload\/[\w.-]+$/);
      NodeAssert.equal(uploadUrl, origin + relativeUrl);
      NodeAssert.ok(expiresAt > Date.now() && expiresAt <= Date.now() + 600_000);
      const expired = await request(await expireUrl(state, native, relativeUrl), {
        method: "POST",
        body: bytes,
      });
      NodeAssert.equal(expired.status, 404);
      await expired.body?.cancel();
      const transfer = await request(relativeUrl, { method: "POST", body: bytes });
      NodeAssert.equal(transfer.status, 204, await transfer.text());
      const pending = NodePath.join(state, "attachments", attachmentId + ".txt");
      NodeAssert.equal(await NodeFSP.readFile(pending, "utf8"), bytes);
      const denied = await call(foreign, discard, { attachmentId });
      NodeAssert.equal(denied.isError, true);
      NodeAssert.match(denied.content[0].text, /Only the caller that prepared a pending upload/);
      NodeAssert.equal((await call(readOnly, prepare, { upload })).isError, true);
      NodeAssert.equal((await call(readOnly, discard, { attachmentId })).isError, true);
      NodeAssert.equal(await NodeFSP.readFile(pending, "utf8"), bytes);
      const claimedId = await claimThroughQueuedEdit(context, native, {
        ...upload,
        id: attachmentId,
      });
      for (const token of [owner, foreign]) {
        NodeAssert.equal((await call(token, discard, { attachmentId: claimedId })).isError, true);
      }
      const removed = await call(owner, discard, { attachmentId });
      NodeAssert.ok(!removed.isError, JSON.stringify(removed));
      await NodeAssert.rejects(NodeFSP.stat(pending), { code: "ENOENT" });
      NodeAssert.equal(
        await NodeFSP.readFile(NodePath.join(state, "attachments", claimedId + ".txt"), "utf8"),
        bytes,
      );
      if (native) {
        await test.test("thread ownership spans MCP sessions", async () => {
          const first = await credential(state, "full-access", { thread: "owner-thread" });
          const second = await credential(state, "full-access", { thread: "owner-thread" });
          const other = await credential(state, "full-access", { thread: "other-thread" });
          await Promise.all([first, second, other].map(initialize));

          const issued = await call(first, prepare, { upload });
          NodeAssert.ok(!issued.isError, JSON.stringify(issued));
          const { attachmentId, relativeUrl } = issued.structuredContent;
          const transfer = await request(relativeUrl, { method: "POST", body: bytes });
          NodeAssert.equal(transfer.status, 204, await transfer.text());
          const pending = NodePath.join(state, "attachments", attachmentId + ".txt");

          const denied = await call(other, discard, { attachmentId });
          NodeAssert.equal(denied.isError, true);
          NodeAssert.equal(await NodeFSP.readFile(pending, "utf8"), bytes);
          const removed = await call(second, discard, { attachmentId });
          NodeAssert.ok(!removed.isError, JSON.stringify(removed));
          await NodeAssert.rejects(NodeFSP.stat(pending), { code: "ENOENT" });
        });
      }
    }),
  );
}
