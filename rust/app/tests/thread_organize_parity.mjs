// Paired Node/Rust cases for `t3_thread_organize` and the browser commands behind it, over
// disposable state. No provider runs.
//
//   node rust/app/tests/thread_organize_parity.mjs <Rust binary> [node|rust]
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
import * as NodeUtil from "node:util";

const [binary, selected] = process.argv.slice(2);
NodeAssert.ok(
  binary,
  "Usage: node rust/app/tests/thread_organize_parity.mjs <Rust binary> [node|rust]",
);
const rootUrl = new URL("../../../", import.meta.url);
const root = NodeURL.fileURLToPath(rootUrl);
const source = NodePath.join(root, "apps/server/src/bin.ts");
const tool = "t3_thread_organize";
const read = "orchestration:read";
const operate = "orchestration:operate";
const devCredential = "thread-organize-parity-disposable-credential";

async function withServer(native, run) {
  const reservation = NodeNet.createServer().listen(0, "127.0.0.1");
  await NodeEvents.once(reservation, "listening");
  const { port } = reservation.address();
  await new Promise((done) => reservation.close(done));
  const origin = "http://127.0.0.1:" + port;
  const home = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-organize-"));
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
    fetch(origin + path, { signal: AbortSignal.timeout(10_000), ...options });
  try {
    const deadline = Date.now() + 300_000;
    for (;;) {
      await Promise.race([
        NodeTimersPromises.setTimeout(100),
        closed.then(([code, signal]) => {
          throw new Error(`Organize fixture server exited (${code ?? signal})\n${output}`);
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
          throw new Error("Organize fixture server did not start\n" + output, { cause: error });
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
                "--scope",
                read,
                "--scope",
                operate,
                "--scope",
                "settings:write",
                "--scope",
                "providers:manage",
              ],
              { cwd: root, env, encoding: "utf8", timeout: 30_000, windowsHide: true },
            )
              .match(/^Token: (.+)$/m)[1]
              .trim()
          : devCredential,
      }),
    });
    NodeAssert.equal(browser.status, 200, await browser.text());
    await run({
      state: NodePath.join(home, "userdata"),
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

function open(state) {
  const db = new NodeSqlite.DatabaseSync(NodePath.join(state, "statev2.sqlite"));
  db.exec("PRAGMA busy_timeout=3000");
  return db;
}

async function credential(state, access, thread, linked = false) {
  const sid = NodeCrypto.randomUUID();
  // Rust takes only the exact scopes of an access level.
  const scopes = access === "read-only" ? [read] : [read, operate];
  if (access === "full-access") scopes.push("settings:write", "source-control:write");
  const iat = Date.now();
  const exp = iat + 120_000;
  using db = open(state);
  db.prepare(
    `INSERT INTO auth_sessions
      (session_id,subject,scopes,method,client_label,client_device_type,issued_at,expires_at)
      VALUES (?,'mcp-client',?,'bearer-access-token','Organize fixture','bot',?,?)`,
  ).run(sid, JSON.stringify(scopes), new Date(iat).toISOString(), new Date(exp).toISOString());
  if (thread) {
    // Rust only: the rows that bind an MCP session to the thread whose turn issued it.
    db.exec(`CREATE TABLE IF NOT EXISTS native_agent_mcp_sessions(
      session_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, run_id TEXT NOT NULL)`);
    db.prepare(`INSERT OR IGNORE INTO native_provider_jobs
      (run_id,thread_id,project_id,selection,mode,prompt,state)
      VALUES (?,?,'organize-project','{}','full-access','','running')`).run(thread, thread);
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
  if (data.error) return { rpcError: data.error };
  return method === "initialize" ? response.headers.get("mcp-session-id") : data.result;
}

async function client(request, token) {
  const sessionId = await mcp(request, token, "initialize", {
    protocolVersion: "2025-06-18",
    capabilities: {},
    clientInfo: { name: "organize parity", version: "1" },
  });
  return {
    tools: async () => (await mcp(request, token, "tools/list", {}, sessionId)).tools,
    call: (args, name = tool) =>
      mcp(request, token, "tools/call", { name, arguments: args }, sessionId),
  };
}

async function dispatch(
  { origin, request, cookie },
  payload,
  tag = "orchestration.dispatchCommand",
) {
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
        tag,
        headers: [],
        payload,
      }),
    );
    for await (const [event] of messages) {
      const frame = JSON.parse(event.data);
      if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
      if (frame._tag === "Exit" && frame.requestId === "1") return frame.exit;
    }
  } finally {
    socket.close();
  }
}

// Recent, so that Node does not settle the seeded threads as inactive.
const seededAt = new Date(Date.now() - 120_000).toISOString();
const completedAt = new Date(Date.now() - 60_000).toISOString();

function seedThread(state, threadId, thread = {}) {
  using db = open(state);
  db.prepare(
    `INSERT OR IGNORE INTO projection_projects
      (project_id,title,workspace_root,scripts_json,created_at,updated_at)
      VALUES ('organize-project','Organize fixture',?,'[]',?,?)`,
  ).run(NodePath.dirname(state), seededAt, seededAt);
  const payload = {
    id: threadId,
    projectId: "organize-project",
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
      VALUES (?,'organize-project',?,'codex','codex','full-access','default',?,?,?,?)`,
  ).run(threadId, threadId, seededAt, seededAt, payload.archivedAt, JSON.stringify(payload));
}

function seedRun(state, threadId, status, runId = threadId + "-run", ordinal = 1) {
  using db = open(state);
  const done = status === "completed" ? completedAt : null;
  db.prepare(
    `INSERT INTO orchestration_v2_projection_runs
      (run_id,thread_id,ordinal,provider,provider_instance_id,status,requested_at,completed_at,payload_json)
      VALUES (?,?,?,'codex','codex',?,?,?,?)`,
  ).run(
    runId,
    threadId,
    ordinal,
    status,
    seededAt,
    done,
    JSON.stringify({
      id: runId,
      threadId,
      ordinal,
      providerInstanceId: "codex",
      modelSelection: { instanceId: "codex", model: "gpt-5.4" },
      providerThreadId: null,
      userMessageId: runId + "-message",
      rootNodeId: null,
      activeAttemptId: null,
      status,
      requestedAt: seededAt,
      startedAt: seededAt,
      completedAt: done,
      checkpointId: null,
      contextHandoffId: null,
    }),
  );
}

/** The provider session behind a running turn, which is what Node will not move a thread under. */
async function seedSession(state, threadId) {
  const { CodexProviderCapabilitiesV2 } = await import(
    new URL("apps/server/src/orchestration-v2/Adapters/CodexAdapterV2.ts", rootUrl)
  );
  const id = threadId + "-session";
  using db = open(state);
  db.prepare(
    `INSERT INTO orchestration_v2_projection_provider_sessions
      (provider_session_id,thread_id,provider,status,updated_at,payload_json)
      VALUES (?,?,'codex','running',?,?)`,
  ).run(
    id,
    threadId,
    seededAt,
    JSON.stringify({
      id,
      driver: "codex",
      providerInstanceId: "codex",
      status: "running",
      cwd: NodePath.dirname(state),
      model: "gpt-5.4",
      capabilities: CodexProviderCapabilitiesV2,
      createdAt: seededAt,
      updatedAt: seededAt,
      lastError: null,
    }),
  );
  db.prepare("INSERT INTO orchestration_v2_projection_provider_session_bindings VALUES (?,?)").run(
    id,
    threadId,
  );
}

/** A question left pending by a turn that has ended, as `thread.user-input.dismiss` finds it. */
function seedQuestion(state, threadId, responseCapability) {
  const runId = threadId + "-run";
  const nodeId = threadId + "-node";
  const requestId = threadId + "-request";
  using db = open(state);
  db.prepare(
    `INSERT INTO orchestration_v2_projection_nodes
      (node_id,thread_id,run_id,root_node_id,kind,status,runtime_request_id,started_at,payload_json)
      VALUES (?,?,?,?,'user_input_request','waiting',?,?,?)`,
  ).run(
    nodeId,
    threadId,
    runId,
    nodeId,
    requestId,
    seededAt,
    JSON.stringify({
      id: nodeId,
      threadId,
      runId,
      parentNodeId: null,
      rootNodeId: nodeId,
      kind: "user_input_request",
      status: "waiting",
      countsForRun: false,
      providerThreadId: null,
      providerTurnId: null,
      nativeItemRef: null,
      runtimeRequestId: requestId,
      checkpointScopeId: null,
      startedAt: seededAt,
      completedAt: null,
    }),
  );
  db.prepare(
    `INSERT INTO orchestration_v2_projection_runtime_requests
      (runtime_request_id,thread_id,node_id,kind,status,created_at,payload_json)
      VALUES (?,?,?,'user_input','pending',?,?)`,
  ).run(
    requestId,
    threadId,
    nodeId,
    seededAt,
    JSON.stringify({
      id: requestId,
      nodeId,
      providerTurnId: null,
      nativeRequestRef: null,
      kind: "user_input",
      status: "pending",
      responseCapability,
      createdAt: seededAt,
      resolvedAt: null,
    }),
  );
}

function requestState(state, threadId) {
  using db = open(state);
  const stored = db
    .prepare(
      "SELECT status, payload_json FROM orchestration_v2_projection_runtime_requests WHERE thread_id=?",
    )
    .get(threadId);
  return [stored.status, JSON.parse(stored.payload_json).decision ?? null];
}

function row(state, threadId) {
  using db = open(state);
  const stored = db
    .prepare(
      "SELECT payload_json, archived_at, title, runtime_mode, interaction_mode FROM orchestration_v2_projection_threads WHERE thread_id=?",
    )
    .get(threadId);
  return {
    ...JSON.parse(stored.payload_json),
    archivedColumn: stored.archived_at,
    columns: [stored.title, stored.runtime_mode, stored.interaction_mode],
  };
}

/** What a command decided, without the clock readings that differ between servers. */
function shape(state, threadId) {
  const thread = row(state, threadId);
  const set = (value) => value !== undefined && value !== null;
  return {
    pinned: set(thread.pinnedAt),
    pinOrderKey: thread.pinOrderKey ?? null,
    snoozedUntil: thread.snoozedUntil ?? null,
    snoozed: set(thread.snoozedAt),
    woke: set(thread.lastSnoozeWakeAt),
    settledOverride: thread.settledOverride ?? null,
    settled: set(thread.settledAt),
    archived: set(thread.archivedAt),
    archivedColumn: set(thread.archivedColumn),
    lastVisitedAt: thread.lastVisitedAt ?? null,
    activeOrderKey: thread.activeOrderKey ?? null,
    autoSettleDisabled: set(thread.autoSettleDisabledAt),
    tags: thread.tags ?? [],
    runtimeMode: thread.runtimeMode,
    interactionMode: thread.interactionMode,
    title: thread.title,
    titleRenamed: thread.titleRenamed === true,
    branch: thread.branch ?? null,
    worktreePath: thread.worktreePath ?? null,
    columns: thread.columns,
    touched: thread.updatedAt !== seededAt,
  };
}

const outcome = (result) => {
  if (result.rpcError) return { rpcError: result.rpcError.code };
  const content = result.structuredContent;
  if (content?.code) return { code: content.code, message: content.message };
  if (content?.sequence !== undefined) return { ok: "sequence" };
  if (content) return content;
  // Refusals arrive as JSON text. Node tags them; the escalation sentence is Node's own.
  const { code, message } = JSON.parse(result.content[0].text);
  return code === "runtime_mode_escalation_denied" ? { code } : { code, message };
};

const outcomes = new Map();
const wake = "2030-01-01T00:00:00.000Z";

for (const [name, native] of [
  ["node", null],
  ["rust", NodePath.resolve(binary)],
]) {
  if (selected && name !== selected) continue;
  NodeTest.test(name + " thread organize", (test) =>
    withServer(native, async (context) => {
      const { state, request } = context;
      const seen = {};
      outcomes.set(name, seen);
      seedThread(state, "pinned-first", { pinnedAt: seededAt, pinOrderKey: "n" });
      seedThread(state, "main");
      seedRun(state, "main", "completed");
      seedThread(state, "fresh");
      seedThread(state, "parent");
      seedThread(state, "side", {
        lineage: {
          rootThreadId: "parent",
          parentThreadId: "parent",
          relationshipToParent: "fork",
          sideChat: true,
        },
      });
      {
        using db = open(state);
        db.prepare(
          `INSERT INTO orchestration_v2_projection_context_transfers
            (context_transfer_id,source_thread_id,target_thread_id,type,status,updated_at,payload_json)
            VALUES ('side-transfer','parent','side','fork','consumed',?,?)`,
        ).run(
          seededAt,
          JSON.stringify({
            id: "side-transfer",
            type: "fork",
            sourceThreadId: "parent",
            targetThreadId: "side",
            sourcePoint: { threadId: "parent" },
            basePoint: null,
            sourceProviderInstanceId: "codex",
            targetProviderInstanceId: "codex",
            targetRunId: null,
            status: "consumed",
            resolution: null,
            error: null,
            consumedAt: seededAt,
            createdBy: "user",
            createdAt: seededAt,
            updatedAt: seededAt,
          }),
        );
      }
      const full = await client(request, await credential(state, "full-access"));
      const low = await client(request, await credential(state, "approval-required"));
      const readOnly = await client(request, await credential(state, "read-only"));
      NodeAssert.ok(
        (await full.tools()).some((listed) => listed.name === tool),
        tool + " must be listed",
      );

      const step = async (label, args, thread = "main", who = full) => {
        seen[label] = { result: outcome(await who.call(args)), thread: shape(state, thread) };
      };
      const on = (action, extra = {}) => ({ action, threadId: "main", ...extra });
      await step("no target", { action: "pin" });
      await step("unknown thread", { action: "pin", threadId: "nope" });
      await step("above ceiling", on("pin"), "main", low);
      await step("read only", on("pin"), "main", readOnly);
      await step("unknown argument", on("pin", { threadIds: ["main"] }));
      await step("pin", on("pin"));
      await step("pin again", on("pin"));
      await step("unpin", on("unpin"));
      await step("unpin again", on("unpin"));
      await step("snooze without time", on("snooze"));
      await step("snooze in the past", on("snooze", { snoozedUntil: seededAt }));
      await step("snooze", on("snooze", { snoozedUntil: wake }));
      await step("unsnooze", on("unsnooze"));
      await step("unsnooze again", on("unsnooze"));
      await step("settle", on("settle"));
      await step("pin settled", on("pin"));
      await step("settle pinned", on("settle"));
      await step("unsettle", on("unsettle"));
      await step("mark unread", on("mark_unread"));
      await step("mark unread without run", { action: "mark_unread", threadId: "fresh" }, "fresh");
      await step("archive", on("archive"));
      await step("archive again", on("archive"));
      await step("pin archived", on("pin"));
      await step("snooze archived", on("snooze", { snoozedUntil: wake }));
      await step("unarchive", on("unarchive"));
      await step("unarchive again", on("unarchive"));
      await step("archive parent", { action: "archive", threadId: "parent" }, "side");
      await step("unarchive parent", { action: "unarchive", threadId: "parent" }, "side");

      // The same commands as a browser sends them.
      for (const [label, command] of [
        ["browser pin", { type: "thread.pin", orderKey: "g" }],
        ["browser unpin", { type: "thread.unpin" }],
        ["browser snooze", { type: "thread.snooze", snoozedUntil: wake }],
        ["browser unsnooze", { type: "thread.unsnooze", reason: "user" }],
        ["browser archive", { type: "thread.archive" }],
        ["browser unarchive", { type: "thread.unarchive" }],
        ["browser mark unread", { type: "thread.mark-unread" }],
      ]) {
        const payload = { commandId: "browser:" + label, threadId: "main", ...command };
        const exit = await dispatch(context, payload);
        seen[label] = { result: exit._tag, thread: shape(state, "main") };
        NodeAssert.equal(exit._tag, "Success", label + " " + JSON.stringify(exit));
      }

      // Field commands that only a browser or mobile client sends.
      for (const id of ["fields", "titled", "busy"]) seedThread(state, id);
      seedRun(state, "busy", "running");
      await seedSession(state, "busy");
      for (const [id, capability] of [
        ["asked", { type: "message" }],
        ["live", { type: "live", providerSessionId: "session" }],
      ]) {
        seedThread(state, id);
        seedRun(state, id, "completed");
        seedQuestion(state, id, capability);
      }
      const send = async (label, threadId, command) => {
        const exit = await dispatch(context, { commandId: "field:" + label, threadId, ...command });
        seen[label] = {
          result:
            exit._tag === "Success"
              ? exit._tag
              : exit.cause.map((cause) => cause.error?.message ?? cause._tag),
          thread: shape(state, threadId),
        };
      };
      for (const [label, type, extra] of [
        ["reorder unpinned", "thread.pin.reorder", { orderKey: "m" }],
        ["pin fields", "thread.pin", { orderKey: "g" }],
        ["reorder pin", "thread.pin.reorder", { orderKey: "m" }],
        ["reorder pinned as active", "thread.active.reorder", { orderKey: "m" }],
        ["unpin fields", "thread.unpin"],
        ["reorder active", "thread.active.reorder", { orderKey: "p" }],
        ["settle fields", "thread.settle"],
        ["reorder settled", "thread.active.reorder", { orderKey: "q" }],
        ["auto settle off", "thread.auto-settle.set", { enabled: false }],
        ["auto settle still off", "thread.auto-settle.set", { enabled: false }],
        ["auto settle on", "thread.auto-settle.set", { enabled: true }],
        ["tag", "thread.tag.set", { tag: " later ", tagged: true }],
        ["tag again", "thread.tag.set", { tag: "later", tagged: true }],
        ["untag", "thread.tag.set", { tag: "later", tagged: false }],
        ["runtime mode", "thread.runtime-mode.set", { runtimeMode: "approval-required" }],
        ["interaction mode", "thread.interaction-mode.set", { interactionMode: "plan" }],
        ["archive fields", "thread.archive"],
        ["auto settle archived", "thread.auto-settle.set", { enabled: false }],
        ["reorder archived", "thread.pin.reorder", { orderKey: "z" }],
        ["tag archived", "thread.tag.set", { tag: "old", tagged: true }],
      ]) {
        await send(label, "fields", { type, ...extra });
      }
      for (const [label, threadId, change] of [
        ["rename", "titled", { title: "  Renamed  " }],
        ["move", "titled", { branch: "feature/x", worktreePath: "/tmp/x" }],
        ["stale branch", "titled", { expectedBranch: "main", branch: "other" }],
        ["matching branch", "titled", { expectedBranch: "feature/x", branch: null }],
        ["stale worktree", "titled", { expectedWorktreePath: null, worktreePath: null }],
        ["empty thread", "titled", { expectedEmpty: true, title: "Still empty" }],
        ["not empty", "main", { expectedEmpty: true, title: "Used" }],
        ["move while running", "busy", { worktreePath: "/tmp/busy" }],
        ["rename while running", "busy", { title: "Working" }],
      ]) {
        await send(label, threadId, { type: "thread.metadata.update", ...change });
      }
      for (const [label, threadId, requestId] of [
        ["dismiss unknown", "asked", "nope"],
        ["dismiss live", "live", "live-request"],
        ["dismiss", "asked", "asked-request"],
        ["dismiss again", "asked", "asked-request"],
      ]) {
        await send(label, threadId, { type: "thread.user-input.dismiss", requestId });
      }
      seen["dismissed request"] = requestState(state, "asked");

      if (native) {
        // Node binds a thread credential only to a live provider session, so this is Rust only.
        for (const [label, ending, settles] of [
          ["completed", "completed", true],
          ["failed", "failed", false],
        ]) {
          await test.test(
            "settling the calling thread waits for a " + label + " turn",
            async () => {
              const threadId = "own-" + label;
              seedThread(state, threadId);
              seedRun(state, threadId, "running", threadId);
              const own = await client(request, await credential(state, "full-access", threadId));
              const result = await own.call({ action: "settle" });
              NodeAssert.deepEqual(result.structuredContent, { settlesWhenTurnEnds: true });
              NodeAssert.equal(shape(state, threadId).settled, false);
              {
                using db = open(state);
                db.prepare(
                  "UPDATE orchestration_v2_projection_runs SET status=?,completed_at=? WHERE run_id=?",
                ).run(ending, completedAt, threadId);
                db.prepare("UPDATE native_provider_jobs SET state=? WHERE run_id=?").run(
                  ending,
                  threadId,
                );
              }
              const deadline = Date.now() + 5_000;
              while (!shape(state, threadId).settled && Date.now() < deadline) {
                await NodeTimersPromises.setTimeout(100);
              }
              NodeAssert.equal(shape(state, threadId).settled, settles);
            },
          );
        }
      }
    }),
  );
}

// Stored run histories no organizing command creates: which run a listed thread presents,
// and the error shown with it.
const at = (seconds) => new Date(Date.parse(seededAt) + seconds * 1000).toISOString();
const resetAt = "2030-01-01T00:00:00.000Z";
const failure = (kind, extra = {}) => ({
  class: kind,
  message: "Provider failed",
  code: "E1",
  retryable: false,
  ...extra,
});
const presents = (run, status, error = {}) => ({
  latestRunId: run,
  status,
  lastError: null,
  lastErrorClass: null,
  lastErrorCode: null,
  usageLimitResetAt: null,
  latestRunStopRequested: false,
  latestRunBackgroundWake: false,
  ...error,
});
const failed = (run) =>
  presents(run, "failed", {
    lastError: "Provider failed",
    lastErrorClass: "provider_error",
    lastErrorCode: "E1",
  });
const shellCases = {
  broke: { runs: [{ failure: failure("provider_error") }], expected: failed("broke-1") },
  held: {
    runs: [{ failure: failure("provider_error") }, { status: "queued", queueHeld: true }],
    expected: failed("held-1"),
  },
  queued: {
    runs: [{ failure: failure("provider_error") }, { status: "queued" }],
    expected: presents("queued-2", "queued"),
  },
  limited: {
    runs: [{ failure: failure("usage_limit", { resetAt }) }, { status: "queued" }],
    expected: presents("limited-1", "failed", {
      lastError: "Provider failed",
      lastErrorClass: "usage_limit",
      lastErrorCode: "E1",
      usageLimitResetAt: resetAt,
    }),
  },
  steered: {
    runs: [
      { status: "completed", completed: 30 },
      { status: "cancelled", started: null, completed: 20 },
    ],
    expected: presents("steered-1", "completed"),
  },
  withdrawn: {
    runs: [
      { status: "completed", completed: 10 },
      { status: "cancelled", started: null, completed: 20 },
    ],
    expected: presents("withdrawn-2", "cancelled"),
  },
  session: {
    runs: [{ failure: failure("usage_limit", { resetAt }) }],
    sessionError: "Session died",
    expected: presents("session-1", "failed", { lastError: "Session died" }),
  },
  quiet: {
    runs: [{ status: "completed", completed: 10 }],
    sessionError: "Session lost",
    expected: presents("quiet-1", "completed", { lastError: "Session lost" }),
  },
  compacted: {
    runs: [
      { status: "completed", completed: 10 },
      { status: "completed", completed: 20, idleCompaction: true },
    ],
    expected: presents("compacted-1", "completed"),
  },
  uncompacted: {
    runs: [
      { status: "completed", completed: 10 },
      { idleCompaction: true, failure: failure("provider_error") },
    ],
    expected: failed("uncompacted-2"),
  },
  // A delegated task that finished, with its result still to be delivered.
  owed: {
    runs: [{ status: "completed", completed: 10, owedTask: true }],
    expected: presents("owed-1", "completed"),
    listed: "waiting",
    tasks: [{ taskId: "owed-1-task", description: "Look around", kind: "subagent" }],
  },
  // A running turn whose only work is a wait on another thread is blocked on it.
  awaiting: waits("awaiting", true, [{ toolName: "mcp__t3-code__t3_thread_wait" }]),
  delegating: waits("delegating", true, [
    { toolName: "t3-code.delegate_task", input: { mode: "wait" } },
  ]),
  working: waits("working", false, [
    { toolName: "mcp__t3-code__t3_thread_wait" },
    { type: "command_execution", input: "sleep 1" },
  ]),
  // A stop the user asked for, and a run that only a background update started.
  stopped: {
    runs: [{ status: "interrupted", items: [{ type: "run_interrupt_request", message: "Stop" }] }],
    expected: presents("stopped-1", "interrupted", { latestRunStopRequested: true }),
  },
  woken: {
    runs: [{ status: "completed", wake: true }],
    expected: presents("woken-1", "completed", { latestRunBackgroundWake: true }),
  },
  joined: {
    runs: [{ status: "completed", wake: true, steered: true }],
    expected: presents("joined-1", "completed"),
  },
};

function waits(id, blockedOnThreadWait, items) {
  return {
    runs: [{ status: "running", completed: null, items }],
    expected: presents(id + "-1", "running", { blockedOnThreadWait }),
  };
}

function seedOwedTask(db, threadId, runId, finishedAt) {
  const task = runId + "-task";
  const node = runId + "-subagent";
  db.prepare(
    `INSERT INTO orchestration_v2_projection_subagents
      (subagent_id,thread_id,run_id,parent_node_id,provider,driver,provider_instance_id,origin,status,
       completed_at,updated_at,completion_delivery_state,payload_json)
      VALUES (?,?,?,?,'codex','codex','codex','app_owned','completed',?,?,'pending','{}')`,
  ).run(node, threadId, runId, runId + "-node", finishedAt, finishedAt);
  db.prepare(
    `INSERT INTO orchestration_v2_projection_turn_items
      (turn_item_id,thread_id,run_id,node_id,ordinal,type,status,updated_at,payload_json)
      VALUES (?,?,?,?,2,'subagent','completed',?,?)`,
  ).run(
    task,
    threadId,
    runId,
    node,
    finishedAt,
    JSON.stringify({
      id: task,
      threadId,
      runId,
      nodeId: node,
      providerThreadId: null,
      providerTurnId: null,
      nativeItemRef: null,
      parentItemId: null,
      ordinal: 2,
      type: "subagent",
      status: "completed",
      title: null,
      startedAt: finishedAt,
      completedAt: finishedAt,
      updatedAt: finishedAt,
      subagentId: node,
      origin: "app_owned",
      driver: "codex",
      providerInstanceId: "codex",
      childThreadId: null,
      prompt: "Look around",
      result: "Done",
    }),
  );
}

function seedMessage(db, threadId, runId, messageId, index, fields) {
  db.prepare(
    `INSERT INTO orchestration_v2_projection_messages
      (message_id,thread_id,run_id,node_id,role,streaming,created_at,updated_at,payload_json)
      VALUES (?,?,?,NULL,'user',0,?,?,?)`,
  ).run(
    messageId,
    threadId,
    runId,
    at(index),
    at(index),
    JSON.stringify({
      id: messageId,
      threadId,
      runId,
      nodeId: null,
      role: "user",
      text: "Update",
      attachments: [],
      streaming: false,
      creationSource: "server",
      createdAt: at(index),
      updatedAt: at(index),
      ...fields,
    }),
  );
}

function seedHistory(state, threadId, { runs, sessionError }) {
  seedThread(state, threadId);
  using db = open(state);
  runs.forEach((run, index) => {
    const id = threadId + "-" + (index + 1);
    const status = run.status ?? "failed";
    const startedAt = run.started === null || status === "queued" ? null : at(index);
    const completedAt =
      status === "queued" || run.completed === null ? null : at(run.completed ?? 10 + index);
    db.prepare(
      `INSERT INTO orchestration_v2_projection_runs
        (run_id,thread_id,ordinal,provider,provider_instance_id,status,requested_at,completed_at,payload_json)
        VALUES (?,?,?,'codex','codex',?,?,?,?)`,
    ).run(
      id,
      threadId,
      index + 1,
      status,
      at(index),
      completedAt,
      JSON.stringify({
        id,
        threadId,
        ordinal: index + 1,
        providerInstanceId: "codex",
        modelSelection: { instanceId: "codex", model: "gpt-5.4" },
        providerThreadId: null,
        userMessageId: id + "-message",
        rootNodeId: id + "-node",
        activeAttemptId: null,
        status,
        queueHeld: run.queueHeld ?? false,
        requestedAt: at(index),
        startedAt,
        completedAt,
        checkpointId: null,
        contextHandoffId: null,
        ...(run.owedTask
          ? { delegatedCompletion: { disposition: "open", delivery: { messageId: id + "-wake" } } }
          : {}),
      }),
    );
    if (run.owedTask) seedOwedTask(db, threadId, id, completedAt);
    run.items?.forEach((item, position) => {
      const itemId = id + "-item-" + position;
      const type = item.type ?? "dynamic_tool";
      db.prepare(
        `INSERT INTO orchestration_v2_projection_turn_items
          (turn_item_id,thread_id,run_id,node_id,ordinal,type,status,updated_at,payload_json)
          VALUES (?,?,?,?,?,?,'running',?,?)`,
      ).run(
        itemId,
        threadId,
        id,
        id + "-node",
        position + 1,
        type,
        startedAt,
        JSON.stringify({
          id: itemId,
          threadId,
          runId: id,
          nodeId: id + "-node",
          providerThreadId: null,
          providerTurnId: null,
          nativeItemRef: null,
          parentItemId: null,
          ordinal: position + 1,
          type,
          status: "running",
          title: null,
          startedAt,
          completedAt: null,
          updatedAt: startedAt,
          toolName: item.toolName,
          input: item.input ?? {},
          message: item.message,
        }),
      );
    });
    if (run.wake) {
      seedMessage(db, threadId, id, id + "-message", index, {
        createdBy: "agent",
        notification: { source: { kind: "monitor" }, outcome: "updated", summary: "Changed" },
      });
    }
    // A follow-up the user steered into the run makes it theirs again.
    if (run.steered) {
      seedMessage(db, threadId, id, id + "-steer", index, { createdBy: "user" });
    }
    if (run.idleCompaction) {
      db.prepare(
        `INSERT INTO orchestration_v2_projection_messages
          (message_id,thread_id,run_id,node_id,role,streaming,created_at,updated_at,payload_json)
          VALUES (?,?,?,NULL,'user',0,?,?,?)`,
      ).run(
        id + "-message",
        threadId,
        id,
        at(index),
        at(index),
        JSON.stringify({
          id: id + "-message",
          threadId,
          runId: id,
          nodeId: null,
          role: "user",
          text: "/compact",
          attachments: [],
          streaming: false,
          createdBy: "agent",
          creationSource: "server",
          createdAt: at(index),
          updatedAt: at(index),
        }),
      );
    }
    if (run.failure) {
      db.prepare(
        `INSERT INTO orchestration_v2_projection_turn_items
          (turn_item_id,thread_id,run_id,node_id,ordinal,type,status,updated_at,payload_json)
          VALUES (?,?,?,?,1,'error','failed',?,?)`,
      ).run(
        id + "-error",
        threadId,
        id,
        id + "-node",
        completedAt,
        JSON.stringify({
          id: id + "-error",
          threadId,
          runId: id,
          nodeId: id + "-node",
          providerThreadId: null,
          providerTurnId: null,
          nativeItemRef: null,
          parentItemId: null,
          ordinal: 1,
          type: "error",
          status: "failed",
          title: null,
          startedAt: completedAt,
          completedAt,
          updatedAt: completedAt,
          failure: run.failure,
        }),
      );
    }
  });
  if (sessionError === undefined) return;
  const session = threadId + "-session";
  db.prepare(
    `INSERT INTO orchestration_v2_projection_provider_sessions
      (provider_session_id,thread_id,provider,provider_instance_id,status,updated_at,payload_json)
      VALUES (?,?,'codex','codex','stopped',?,?)`,
  ).run(session, threadId, seededAt, JSON.stringify({ lastError: sessionError }));
  db.prepare(
    `INSERT INTO orchestration_v2_projection_provider_session_bindings
      (provider_session_id,thread_id) VALUES (?,?)`,
  ).run(session, threadId);
}

for (const [name, native] of [
  ["node", null],
  ["rust", NodePath.resolve(binary)],
]) {
  if (selected && name !== selected) continue;
  NodeTest.test(name + " thread shell", () =>
    withServer(native, async (context) => {
      const { state, request, cookie } = context;
      for (const [threadId, history] of Object.entries(shellCases)) {
        seedHistory(state, threadId, history);
      }
      const response = await request("/api/orchestration/shell", {
        headers: { cookie, "x-t3-orchestration-protocol": "2" },
      });
      NodeAssert.equal(response.status, 200);
      const shells = new Map((await response.json()).threads.map((thread) => [thread.id, thread]));
      const expected = Object.fromEntries(
        Object.entries(shellCases).map(([id, history]) => [id, history.expected]),
      );
      const seen = Object.fromEntries(
        Object.entries(expected).map(([id, fields]) => [
          id,
          Object.fromEntries(Object.keys(fields).map((key) => [key, shells.get(id)?.[key]])),
        ]),
      );
      NodeAssert.deepEqual(seen, expected);
      for (const [threadId, history] of Object.entries(shellCases)) {
        const exit = await dispatch(context, { threadId }, "orchestration.getThreadFamily");
        NodeAssert.equal(exit._tag, "Success", JSON.stringify(exit));
        const [thread] = exit.value.threads;
        NodeAssert.deepEqual(
          Object.fromEntries(Object.keys(history.expected).map((key) => [key, thread[key]])),
          history.expected,
          threadId,
        );
        NodeAssert.deepEqual(thread.pendingBackgroundTasks, history.tasks ?? [], threadId);
      }
      const token = await credential(state, "read-only");
      const session = await mcp(request, token, "initialize", {
        protocolVersion: "2025-06-18",
        capabilities: {},
        clientInfo: { name: "shell parity", version: "1" },
      });
      const listed = await mcp(
        request,
        token,
        "tools/call",
        { name: "t3_thread_list", arguments: { projectId: "organize-project", limit: 50 } },
        session,
      );
      NodeAssert.notEqual(listed.isError, true, JSON.stringify(listed));
      const row = (status, latestRunId, pendingBackgroundTasks, blockedOnThreadWait) => ({
        status,
        latestRunId,
        pendingBackgroundTasks,
        blockedOnThreadWait,
      });
      NodeAssert.deepEqual(
        Object.fromEntries(
          listed.structuredContent.threads.map((thread) => [
            thread.threadId,
            row(
              thread.status,
              thread.latestRunId,
              thread.pendingBackgroundTasks,
              thread.blockedOnThreadWait,
            ),
          ]),
        ),
        Object.fromEntries(
          Object.entries(shellCases).map(([id, history]) => [
            id,
            row(
              history.listed ?? history.expected.status,
              history.expected.latestRunId,
              history.tasks ?? [],
              history.expected.blockedOnThreadWait ?? false,
            ),
          ]),
        ),
      );

      // Lookups for threads the shell may have left out.
      for (const [threadId, worktreePath] of [
        ["lookup-drive", "C:\\Fixture\\Tree"],
        ["lookup-drive-slash", "c:/fixture/tree/"],
        ["lookup-posix", "/fixture/Tree"],
        ["lookup-archived", "/fixture/Tree"],
        ["lookup-deleted", "/fixture/Tree"],
      ]) {
        seedThread(state, threadId, {
          worktreePath,
          ...(threadId === "lookup-archived" ? { archivedAt: seededAt } : {}),
        });
      }
      {
        using db = open(state);
        db.prepare(
          "UPDATE orchestration_v2_projection_threads SET deleted_at=? WHERE thread_id=?",
        ).run(seededAt, "lookup-deleted");
      }
      const lookup = async (method, payload) => {
        const exit = await dispatch(context, payload, "orchestration." + method);
        NodeAssert.equal(exit._tag, "Success", method + " " + JSON.stringify(exit));
        return exit.value;
      };
      const threadIds = ["lookup-posix", "lookup-archived", "lookup-deleted", "lookup-missing"];
      NodeAssert.deepEqual(await lookup("getThreadTitles", { threadIds }), {
        "lookup-posix": "lookup-posix",
        "lookup-archived": "lookup-archived",
      });
      NodeAssert.deepEqual(await lookup("getThreadTitles", { threadIds: [] }), {});
      NodeAssert.deepEqual(await lookup("getThreadLinkMetadata", { threadIds }), {
        "lookup-posix": { title: "lookup-posix", projectId: "organize-project" },
        "lookup-archived": { title: "lookup-archived", projectId: "organize-project" },
      });
      for (const [worktreePath, expected] of [
        ["C:/FIXTURE/Tree", ["lookup-drive", "lookup-drive-slash"]],
        ["/fixture/Tree/", ["lookup-posix"]],
        ["/fixture/tree", []],
        ["/fixture/elsewhere", []],
      ]) {
        NodeAssert.deepEqual(
          await lookup("getWorktreeThreadIds", { worktreePath }),
          { threadIds: expected },
          worktreePath,
        );
      }
      NodeAssert.equal(
        (await dispatch(context, {}, "server.getConfig")).value.threadLinkMetadata,
        true,
      );

      // Older settled threads: cursor order, excluded rows, counts, and bad input.
      const settled = (settledAt, extra = {}) => ({
        settledOverride: "settled",
        settledAt: at(settledAt),
        ...extra,
      });
      for (const [threadId, thread] of [
        ["old-a", settled(10)],
        ["old-b", settled(20)],
        ["old-c", settled(20)],
        ["old-d", settled(30)],
        [
          "old-subagent",
          settled(5, {
            lineage: {
              rootThreadId: "old-d",
              parentThreadId: "old-d",
              relationshipToParent: "subagent",
            },
          }),
        ],
        [
          "old-side",
          settled(5, {
            lineage: {
              rootThreadId: "old-side",
              parentThreadId: null,
              relationshipToParent: null,
              sideChat: true,
            },
          }),
        ],
        [
          "old-delegated",
          settled(5, {
            delegatedFrom: { environmentId: "environment-x", threadId: "old-d", title: "From" },
          }),
        ],
        ["old-active", { settledOverride: "active", settledAt: at(5) }],
        ["old-archived", settled(5, { archivedAt: seededAt })],
      ]) {
        seedThread(state, threadId, thread);
      }
      const older = async (input) => {
        const exit = await dispatch(context, input, "orchestration.getOlderSettledThreads");
        NodeAssert.equal(exit._tag, "Success", JSON.stringify(input) + JSON.stringify(exit));
        NodeAssert.equal(typeof exit.value.snapshotSequence, "number");
        return {
          ids: exit.value.threads.map((thread) => thread.id),
          counts: exit.value.counts,
        };
      };
      const cursor = (seconds, threadId) => ({
        settledAt: at(seconds),
        ...(threadId === undefined ? {} : { threadId }),
      });
      NodeAssert.deepEqual(await older({ before: cursor(25), limit: 10 }), {
        ids: ["old-b", "old-c", "old-a"],
        counts: [],
      });
      NodeAssert.deepEqual(await older({ before: cursor(20, "old-b"), limit: 10 }), {
        ids: ["old-c", "old-a"],
        counts: [],
      });
      NodeAssert.deepEqual(await older({ before: cursor(25), limit: 2 }), {
        ids: ["old-b", "old-c"],
        counts: [],
      });
      NodeAssert.deepEqual(await older({ before: cursor(25), limit: 0 }), {
        ids: [],
        counts: [{ projectId: "organize-project", count: 3 }],
      });
      NodeAssert.deepEqual(
        await older({ before: cursor(40), projectIds: ["other-project"], limit: 10 }),
        { ids: [], counts: [] },
      );
      NodeAssert.deepEqual(
        await older({ before: cursor(40), projectIds: ["organize-project"], limit: 1 }),
        { ids: ["old-d"], counts: [] },
      );
      NodeAssert.equal(
        (
          await dispatch(
            context,
            { before: cursor(25), limit: 51 },
            "orchestration.getOlderSettledThreads",
          )
        )._tag,
        "Failure",
      );
    }),
  );
}

for (const [name, native] of [
  ["node", null],
  ["rust", NodePath.resolve(binary)],
]) {
  if (selected && name !== selected) continue;
  NodeTest.test(name + " pending questions", () =>
    withServer(native, async ({ state, request }) => {
      const seen = outcomes.get(name) ?? {};
      outcomes.set(name, seen);
      const questions = [
        {
          id: "color",
          header: "Color",
          question: "Which color?",
          options: [{ label: "Red", description: "Warm" }],
          multiSelect: false,
        },
      ];
      for (const [id, runtimeMode] of [
        ["asking", "full-access"],
        ["answered", "full-access"],
        ["quiet", "full-access"],
      ]) {
        seedThread(state, id, { runtimeMode });
        seedRun(state, id, "completed");
      }
      for (const id of ["asking", "answered"]) {
        seedQuestion(state, id, { type: "message" });
        using db = open(state);
        db.prepare(
          `INSERT INTO orchestration_v2_projection_turn_items
            (turn_item_id,thread_id,run_id,node_id,ordinal,type,status,updated_at,payload_json)
            VALUES (?,?,?,?,1,'user_input_request','waiting',?,?)`,
        ).run(
          id + "-item",
          id,
          id + "-run",
          id + "-node",
          seededAt,
          JSON.stringify({
            id: id + "-item",
            threadId: id,
            runId: id + "-run",
            nodeId: id + "-node",
            providerThreadId: null,
            providerTurnId: null,
            nativeItemRef: null,
            parentItemId: null,
            ordinal: 1,
            type: "user_input_request",
            status: "waiting",
            title: null,
            startedAt: seededAt,
            completedAt: null,
            updatedAt: seededAt,
            requestId: id + "-request",
            questions,
          }),
        );
      }
      {
        using db = open(state);
        db.prepare(
          "UPDATE orchestration_v2_projection_runtime_requests SET status='resolved', payload_json=json_set(payload_json,'$.status','resolved') WHERE thread_id='answered'",
        ).run();
      }
      const full = await client(request, await credential(state, "full-access"));
      const low = await client(request, await credential(state, "approval-required"));
      const readOnly = await client(request, await credential(state, "read-only"));
      NodeAssert.ok(
        (await full.tools()).some((listed) => listed.name === "t3_pending_request"),
        "t3_pending_request must be listed",
      );
      const answers = { color: "Red" };
      for (const [label, args, who = full] of [
        ["list", { action: "list", threadId: "asking" }],
        ["list answered", { action: "list", threadId: "answered" }],
        ["list quiet", { action: "list", threadId: "quiet" }],
        ["list unknown thread", { action: "list", threadId: "nope" }],
        ["list without thread", { action: "list" }],
        ["list read-only", { action: "list", threadId: "asking" }, readOnly],
        ["read", { action: "read", threadId: "asking", requestId: "asking-request" }],
        ["read without id", { action: "read", threadId: "asking" }],
        ["read unknown", { action: "read", threadId: "asking", requestId: "nope" }],
        ["read answered", { action: "read", threadId: "answered", requestId: "answered-request" }],
        [
          "respond without answers",
          { action: "respond", threadId: "asking", requestId: "asking-request" },
        ],
        [
          "respond answered",
          { action: "respond", threadId: "answered", requestId: "answered-request", answers },
        ],
        [
          "respond above limits",
          { action: "respond", threadId: "asking", requestId: "asking-request", answers },
          low,
        ],
        [
          "respond read-only",
          { action: "respond", threadId: "asking", requestId: "asking-request", answers },
          readOnly,
        ],
      ]) {
        seen["pending " + label] = outcome(await who.call(args, "t3_pending_request"));
      }
      NodeAssert.deepEqual(seen["pending read"], { requestId: "asking-request", questions });
      NodeAssert.deepEqual(seen["pending list"], { requestIds: ["asking-request"] });

      if (native) {
        // Only a live provider turn takes an answer here, and Node needs a real one for that.
        {
          using db = open(state);
          db.prepare(
            "UPDATE orchestration_v2_projection_runs SET status='running' WHERE run_id='asking-run'",
          ).run();
          db.prepare(`INSERT INTO native_provider_jobs
            (run_id,thread_id,project_id,selection,mode,prompt,state)
            VALUES ('asking-run','asking','organize-project','{}','full-access','','running')`).run();
          db.prepare(
            "UPDATE orchestration_v2_projection_runtime_requests SET payload_json=json_set(payload_json,'$.responseCapability',json(?),'$.nativeRequestRef',json(?)) WHERE thread_id='asking'",
          ).run(
            JSON.stringify({ type: "live", providerSessionId: "session" }),
            JSON.stringify({ driver: "codex", nativeId: "native", strength: "strong" }),
          );
        }
        const sent = await full.call(
          { action: "respond", threadId: "asking", requestId: "asking-request", answers },
          "t3_pending_request",
        );
        NodeAssert.ok(sent.structuredContent?.sequence >= 0, JSON.stringify(sent));
        NodeAssert.equal(requestState(state, "asking")[0], "resolved");
      }
    }),
  );
  NodeTest.test(name + " thread configure", () =>
    withServer(native, async ({ state, request }) => {
      const seen = outcomes.get(name) ?? {};
      outcomes.set(name, seen);
      for (const id of ["model", "other", "running"]) seedThread(state, id);
      seedRun(state, "running", "running");
      await seedSession(state, "running");
      const full = await client(request, await credential(state, "full-access"));
      const low = await client(request, await credential(state, "approval-required"));
      const readOnly = await client(request, await credential(state, "read-only"));
      NodeAssert.ok(
        (await full.tools()).some((listed) => listed.name === "t3_thread_configure"),
        "t3_thread_configure must be listed",
      );
      const picked = (thread) => {
        const stored = row(state, thread);
        return [stored.modelSelection, stored.providerInstanceId];
      };
      const step = async (label, args, thread = "model", who = full) => {
        seen["configure " + label] = {
          result: outcome(await who.call(args, "t3_thread_configure")),
          thread: picked(thread),
        };
      };
      const codex = { instanceId: "codex", model: "gpt-5.5" };
      const claude = { instanceId: "claudeAgent", model: "claude-sonnet-5" };
      const set = (modelSelection, threadId = "model") => ({ threadId, modelSelection });
      await step("read without target", {});
      await step("read unknown", { threadId: "nope" });
      await step("read", { threadId: "model" });
      await step("read as limited", { threadId: "model" }, "model", low);
      await step("read only client reads", { threadId: "model" }, "model", readOnly);
      await step("read only client sets", set(codex), "model", readOnly);
      await step("above limit", set(codex), "model", low);
      await step("set unknown", set(codex, "nope"));
      await step("set model", set(codex));
      await step("set model again", set(codex));
      await step("switch provider", set(claude));
      await step("read switched", { threadId: "model" });
      await step("switch busy", set(claude, "running"), "running");
      NodeAssert.equal(seen["configure set model"].result.ok, "sequence");
      NodeAssert.equal(seen["configure switch busy"].result.code, "invalid_request");

      seen["send outside a thread"] = {
        listed: (await full.tools()).some((listed) => listed.name === "send_to_user"),
        result: outcome(await full.call({ message: "hi" }, "send_to_user")),
      };

      if (!native) return;
      // Node binds a thread caller through its provider registry, so only Rust is driven here.
      const agent = await client(request, await credential(state, "full-access", "other"));
      {
        using db = open(state);
        db.prepare("UPDATE native_provider_jobs SET selection=? WHERE run_id='other'").run(
          JSON.stringify({ instanceId: "codex", model: "gpt-5.4" }),
        );
      }
      const listed = (await agent.tools()).find((entry) => entry.name === "send_to_user");
      NodeAssert.deepEqual(listed._meta, { "anthropic/alwaysLoad": true });
      NodeAssert.deepEqual(listed.inputSchema.required, ["message"]);
      const message = "**Draft**\n\n```sh\nls\n```";
      const sent = await agent.call({ message }, "send_to_user");
      NodeAssert.deepEqual(sent.structuredContent, {
        sentMessage: message,
        message: "Shown to the user. Don't repeat it.",
      });
      for (const bad of [{}, { message: "" }, { message: "x".repeat(4001) }]) {
        NodeAssert.ok((await agent.call(bad, "send_to_user")).rpcError, JSON.stringify(bad));
      }
      const own = await agent.call({}, "t3_thread_configure");
      NodeAssert.equal(own.structuredContent.threadId, "other", JSON.stringify(own));
      const mode = { id: "_t3/session-mode", value: "yolo" };
      {
        using db = open(state);
        db.prepare(
          "UPDATE orchestration_v2_projection_threads SET runtime_mode='approval-required' WHERE thread_id='other'",
        ).run();
      }
      const refused = await agent.call(
        { modelSelection: { ...codex, options: [mode] } },
        "t3_thread_configure",
      );
      NodeAssert.equal(outcome(refused).code, "runtime_mode_escalation_denied");
      {
        using db = open(state);
        db.prepare(
          "UPDATE orchestration_v2_projection_threads SET archived_at=? WHERE thread_id='other'",
        ).run(seededAt);
      }
      const gone = await agent.call({ modelSelection: codex }, "t3_thread_configure");
      NodeAssert.equal(outcome(gone).code, "parent_not_active");
      const unsent = await agent.call({ message: "late" }, "send_to_user");
      NodeAssert.equal(outcome(unsent).code, "parent_not_active");
    }),
  );
}

for (const [name, native] of [
  ["node", null],
  ["rust", NodePath.resolve(binary)],
]) {
  if (selected && name !== selected) continue;
  NodeTest.test(name + " thread rename", () =>
    withServer(native, async ({ state, request }) => {
      const seen = outcomes.get(name) ?? {};
      outcomes.set(name, seen);
      seedThread(state, "named");
      const full = await client(request, await credential(state, "full-access"));
      const low = await client(request, await credential(state, "approval-required"));
      const readOnly = await client(request, await credential(state, "read-only"));
      NodeAssert.ok(
        (await full.tools()).some((listed) => listed.name === "t3_thread_update"),
        "t3_thread_update must be listed",
      );
      const step = async (label, args, who = full) => {
        const result = await who.call(args, "t3_thread_update");
        const stored = row(state, "named");
        seen["rename " + label] = {
          result: outcome(result),
          title: [stored.title, result.structuredContent?.title ?? null],
        };
        return result;
      };
      const rename = (title, extra = {}) => ({
        threadId: "named",
        action: "rename",
        title,
        ...extra,
      });
      await step("without target", { action: "rename", title: "Nope" });
      await step("unknown thread", rename("Nope", { threadId: "nope" }));
      await step("read only client", rename("Nope"), readOnly);
      await step("above limit", rename("Nope"), low);
      await step("first line", rename("  First line \n second ", { clientRequestId: "a b/1" }));
      const renamed = await step(
        "retry",
        rename("  First line \n second ", { clientRequestId: "a b/1" }),
      );
      NodeAssert.equal(renamed.structuredContent.title, "First line", JSON.stringify(renamed));
      NodeAssert.equal(row(state, "named").title, "First line");
      NodeAssert.equal(seen["rename above limit"].result.code, "runtime_mode_escalation_denied");
    }),
  );
}

// Stands in for Claude's title call: records the prompt and answers with the queued title.
const titleCli = `use std::io::Read;
fn main() {
    let exe = std::env::current_exe().unwrap();
    if std::env::args().any(|arg| arg == "--version") {
        println!("2.1.0 (Claude Code)");
        return;
    }
    let mut prompt = String::new();
    std::io::stdin().read_to_string(&mut prompt).unwrap();
    std::fs::write(exe.with_extension("prompt"), prompt).unwrap();
    let title = std::fs::read_to_string(exe.with_extension("reply")).unwrap();
    println!(r#"{{"type":"result","subtype":"success","is_error":false,"structured_output":{{"title":"{title}","needsRefinement":false}}}}"#);
}
`;

for (const [name, native] of [
  ["node", undefined],
  ["rust", NodePath.resolve(binary)],
]) {
  if (selected && name !== selected) continue;
  NodeTest.test(name + " thread title regeneration", () =>
    withServer(native, async (session) => {
      const { state, request } = session;
      const seen = outcomes.get(name) ?? {};
      outcomes.set(name, seen);
      const scratch = NodePath.dirname(state);
      const fake = NodePath.join(scratch, "title-cli.exe");
      const fixture = NodePath.join(scratch, "title-cli.rs");
      await NodeFSP.writeFile(fixture, titleCli);
      NodeChildProcess.execFileSync("rustc", ["--edition", "2021", fixture, "-o", fake]);
      const answer = (title) => NodeFSP.writeFile(NodePath.join(scratch, "title-cli.reply"), title);

      seedThread(state, "retitle", { title: "Old title" });
      seedThread(state, "silent", { title: "Nothing yet" });
      seedRun(state, "retitle", "completed");
      {
        using db = open(state);
        db.prepare(
          "UPDATE orchestration_v2_projection_threads SET title=json_extract(payload_json,'$.title')",
        ).run();
        const long = "Please fix the sidebar. " + "\u{1F600} more detail. ".repeat(400);
        const quote =
          "[Assistant quote](t3-citation://v1/e/t/m?text=quoted+words&start=0&end=1&prefix=&suffix=)";
        for (const [index, role, text] of [
          [1, "user", long],
          [2, "assistant", "The sidebar flickers because of a stale key. " + quote],
          [3, "user", "Also keep the scroll position"],
        ]) {
          const id = "retitle-message-" + index;
          seedMessage(db, "retitle", "retitle-run", id, index, {
            role,
            text,
            createdBy: role === "user" ? "user" : "agent",
          });
          db.prepare(
            "UPDATE orchestration_v2_projection_messages SET role=? WHERE message_id=?",
          ).run(role, id);
        }
      }
      seedThread(state, "forked", {
        title: "Old title",
        forkedFrom: { type: "run", threadId: "retitle", runId: "retitle-run" },
        createdAt: completedAt,
      });

      const settings = await dispatch(
        session,
        {
          patch: {
            textGenerationModelSelection: { instanceId: "claudeAgent", model: "claude-haiku-5-5" },
            providerInstances: {
              claudeAgent: { driver: "claudeAgent", config: { binaryPath: fake } },
            },
          },
        },
        "server.updateSettings",
      );
      NodeAssert.equal(settings._tag, "Success", JSON.stringify(settings));

      const full = await client(request, await credential(state, "full-access"));
      const payload = (threadId) => {
        using db = open(state);
        return JSON.parse(
          db
            .prepare(
              "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?",
            )
            .get(threadId).payload_json,
        );
      };
      // Node rebuilds the instance after the settings change, and refuses titles until it has.
      seedThread(state, "warm");
      {
        using db = open(state);
        seedMessage(db, "warm", null, "warm-message", 1, { createdBy: "user" });
      }
      await answer("Warm");
      for (const deadline = Date.now() + 30_000; ;) {
        const { commandId } = (
          await full.call({ threadId: "warm", action: "regenerate_title" }, "t3_thread_update")
        ).structuredContent;
        while (payload("warm").lastTitleRegeneration?.requestId !== commandId) {
          NodeAssert.ok(Date.now() < deadline, "the title provider never ran");
          await NodeTimersPromises.setTimeout(100);
        }
        if (payload("warm").lastTitleRegeneration.status !== "failed") break;
        await NodeTimersPromises.setTimeout(500);
      }
      for (const [label, threadId, reply] of [
        ["renamed", "retitle", "Sidebar Flicker And Scroll"],
        ["unchanged", "retitle", "Sidebar Flicker And Scroll"],
        ["no messages", "silent", "Unused"],
        ["fork", "forked", "  'Sidebar Fork'  "],
      ]) {
        await answer(reply);
        await NodeFSP.rm(NodePath.join(scratch, "title-cli.prompt"), { force: true });
        const result = await full.call(
          { threadId, action: "regenerate_title" },
          "t3_thread_update",
        );
        const content = result.structuredContent;
        NodeAssert.ok(content?.commandId, JSON.stringify(result));
        const deadline = Date.now() + 30_000;
        let thread = payload(threadId);
        while (thread.lastTitleRegeneration?.requestId !== content.commandId) {
          NodeAssert.ok(Date.now() < deadline, label + ": no outcome " + JSON.stringify(thread));
          await NodeTimersPromises.setTimeout(100);
          thread = payload(threadId);
        }
        const { status, message = null } = thread.lastTitleRegeneration;
        seen["title " + label] = {
          answered: [content.title, content.titleRegeneration?.requestId === content.commandId],
          outcome: [status, message, thread.title, thread.titleRegeneration ?? null],
          prompt: await NodeFSP.readFile(NodePath.join(scratch, "title-cli.prompt"), "utf8").catch(
            () => null,
          ),
        };
      }
      NodeAssert.equal(seen["title renamed"].outcome[0], "renamed");
      NodeAssert.equal(seen["title unchanged"].outcome[0], "unchanged");
      NodeAssert.equal(seen["title no messages"].outcome[0], "failed");
    }),
  );
}

// Stored checkpoint rows and refs, as both servers write them; the baseline uses Node's ref name.
async function seedCheckpoints(state, threadId, repository) {
  const git = (...args) =>
    NodeChildProcess.execFileSync("git", args, {
      cwd: repository,
      encoding: "utf8",
      windowsHide: true,
    }).trim();
  const scope = "scope:" + threadId;
  const key = NodeCrypto.createHash("sha256").update(scope).digest("hex").slice(0, 32);
  const prefix =
    "refs/t3/orchestration-v2/checkpoints/" + Buffer.from(key).toString("base64url") + "/ordinal/";
  git("init", "--quiet");
  git("config", "core.autocrlf", "false");
  const snapshot = async (ordinal, files) => {
    for (const [name, content] of Object.entries(files)) {
      await NodeFSP.writeFile(NodePath.join(repository, name), content);
    }
    git("add", "-A");
    const commit = git(
      "-c",
      "user.name=Parity",
      "-c",
      "user.email=parity@example.invalid",
      "-c",
      "commit.gpgsign=false",
      "commit-tree",
      git("write-tree"),
      "-m",
      "checkpoint",
    );
    git("update-ref", prefix + ordinal, commit);
  };
  await snapshot(0, { marker: "zero\n", spaced: "a b\n" });
  await snapshot(1, { marker: "one\n", spaced: "a  b\n" });
  await snapshot(2, { added: "two\n" });
  using db = open(state);
  db.prepare(
    `INSERT INTO orchestration_v2_projection_checkpoint_scopes
      (scope_id,thread_id,node_id,kind,ordinal_within_parent,advances_app_run_count,created_at,payload_json)
      VALUES (?,?,'node','root_run',0,1,?,?)`,
  ).run(
    scope,
    threadId,
    seededAt,
    JSON.stringify({
      id: scope,
      threadId,
      runId: null,
      nodeId: "node",
      parentScopeId: null,
      providerThreadId: null,
      kind: "root_run",
      ordinalWithinParent: 0,
      advancesAppRunCount: true,
      cwd: repository,
      createdAt: seededAt,
    }),
  );
  for (const ordinal of [1, 2]) {
    const runId = threadId + "-run-" + ordinal;
    const id = "checkpoint:" + runId;
    seedRun(state, threadId, "completed", runId, ordinal);
    db.prepare(
      `INSERT INTO orchestration_v2_projection_checkpoints
        (checkpoint_id,thread_id,scope_id,run_id,node_id,parent_checkpoint_id,ordinal_within_scope,
         app_run_ordinal,status,captured_at,payload_json)
        VALUES (?,?,?,?,'node',NULL,?,?,'ready',?,?)`,
    ).run(
      id,
      threadId,
      scope,
      runId,
      ordinal,
      ordinal,
      completedAt,
      JSON.stringify({
        id,
        threadId,
        scopeId: scope,
        runId,
        nodeId: "node",
        parentCheckpointId: null,
        ordinalWithinScope: ordinal,
        appRunOrdinal: ordinal,
        ref: prefix + ordinal,
        status: "ready",
        files: [],
        capturedAt: completedAt,
      }),
    );
  }
}

for (const [name, native] of [
  ["node", null],
  ["rust", NodePath.resolve(binary)],
]) {
  if (selected && name !== selected) continue;
  NodeTest.test(name + " checkpoint diffs", (test) =>
    withServer(native, async (context) => {
      const seen = outcomes.get(name) ?? {};
      outcomes.set(name, seen);
      const repository = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-diff-"));
      test.after(() => NodeFSP.rm(repository, { recursive: true, force: true, maxRetries: 4 }));
      seedThread(context.state, "diffed");
      await seedCheckpoints(context.state, "diffed", repository);
      const turn = "orchestration.getTurnDiff";
      const full = "orchestration.getFullThreadDiff";
      const range = (fromTurnCount, toTurnCount, extra = {}) => ({
        threadId: "diffed",
        fromTurnCount,
        toTurnCount,
        ...extra,
      });
      for (const [label, tag, payload] of [
        ["first turn", turn, range(0, 1)],
        ["second turn", turn, range(1, 2)],
        ["both turns", turn, range(0, 2)],
        ["no turns", turn, range(1, 1)],
        ["whitespace kept", turn, range(0, 1, { ignoreWhitespace: false })],
        ["past the last turn", turn, range(0, 5)],
        ["unknown thread", turn, { ...range(0, 1), threadId: "absent" }],
        ["full thread", full, { threadId: "diffed", toTurnCount: 2 }],
        ["full thread at zero", full, { threadId: "diffed", toTurnCount: 0 }],
      ]) {
        const exit = await dispatch(context, payload, tag);
        const error = exit.cause?.[0]?.error;
        seen["diff " + label] =
          exit._tag === "Success"
            ? { value: exit.value }
            : { error: [error?._tag, error?.message] };
      }
      NodeAssert.match(seen["diff first turn"].value.diff, /-zero\n\+one\n/);
      NodeAssert.match(seen["diff full thread"].value.diff, /\+two\n/);
      NodeAssert.ok(seen["diff past the last turn"].error);
    }),
  );
}

for (const [name, native] of [
  ["node", null],
  ["rust", NodePath.resolve(binary)],
]) {
  if (selected && name !== selected) continue;
  NodeTest.test(name + " trimmed shell", () =>
    withServer(native, async (context) => {
      const seen = outcomes.get(name) ?? {};
      outcomes.set(name, seen);
      const settled = (minute) => ({
        settledOverride: "settled",
        settledAt: `2026-01-01T00:${String(minute).padStart(2, "0")}:00.000Z`,
      });
      const child = (id, parent, root = parent) => ({
        lineage: { rootThreadId: root, parentThreadId: parent, relationshipToParent: "subagent" },
      });
      for (let minute = 1; minute <= 27; minute++) {
        seedThread(context.state, "settled-" + minute, settled(minute));
      }
      seedThread(context.state, "pinned", { ...settled(0), pinnedAt: seededAt });
      seedThread(context.state, "snoozed", {
        ...settled(0),
        snoozedUntil: "2099-01-01T00:00:00.000Z",
      });
      seedThread(context.state, "running-old", settled(0));
      seedRun(context.state, "running-old", "running");
      seedThread(context.state, "above-side-chat", settled(0));
      seedThread(context.state, "side", {
        lineage: {
          rootThreadId: "above-side-chat",
          parentThreadId: "above-side-chat",
          relationshipToParent: "fork",
          sideChat: true,
        },
      });
      seedThread(context.state, "open");
      seedThread(context.state, "idle-child", child("idle-child", "open"));
      seedThread(context.state, "live-child", child("live-child", "open"));
      seedRun(context.state, "live-child", "running");
      seedThread(context.state, "middle-child", child("middle-child", "open"));
      seedThread(context.state, "leaf-child", child("leaf-child", "middle-child", "open"));

      const view = (snapshot) => ({
        threads: snapshot.threads.map((thread) => thread.id).sort(),
        olderSettled: snapshot.olderSettled && {
          before: snapshot.olderSettled.before,
          counts: snapshot.olderSettled.counts,
        },
      });
      for (const [label, omitIdleSubagents, omitOlderSettled] of [
        ["whole", false, false],
        ["no idle children", true, false],
        ["no older settled", false, true],
        ["trimmed", true, true],
      ]) {
        const query = new URLSearchParams({
          ...(omitIdleSubagents ? { omitIdleSubagents: "1" } : {}),
          ...(omitOlderSettled ? { omitOlderSettled: "1" } : {}),
        });
        const response = await context.request("/api/orchestration/shell?" + query, {
          headers: { cookie: context.cookie, "x-t3-orchestration-protocol": "2" },
        });
        NodeAssert.equal(response.status, 200);
        seen["shell " + label] = view(await response.json());
        const item = await firstItem(context, "orchestration.subscribeShell", {
          omitIdleSubagents,
          omitOlderSettled,
        });
        NodeAssert.deepEqual(view(item.snapshot), seen["shell " + label], label);
      }
      const trimmed = seen["shell trimmed"];
      NodeAssert.ok(!trimmed.threads.includes("idle-child"));
      NodeAssert.ok(!trimmed.threads.includes("settled-1"));
      NodeAssert.ok(trimmed.threads.includes("above-side-chat"));
      const environment = await (await context.request("/.well-known/t3/environment")).json();
      seen["shell capabilities"] = [
        environment.capabilities.shellThreadFamilies,
        environment.capabilities.shellOlderSettled,
      ];
    }),
  );
}

async function firstItem({ origin, request, cookie }, tag, payload) {
  const ticketResponse = await request("/api/auth/websocket-ticket/rpc", {
    method: "POST",
    headers: { cookie },
  });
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
    socket.send(JSON.stringify({ _tag: "Request", id: "1", tag, headers: [], payload }));
    for await (const [event] of messages) {
      const frame = JSON.parse(event.data);
      if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
      if (frame._tag === "Chunk") return frame.values[0];
      if (frame._tag === "Exit") throw new Error(JSON.stringify(frame.exit));
    }
  } finally {
    socket.close();
  }
}

for (const [name, native] of [
  ["node", null],
  ["rust", NodePath.resolve(binary)],
]) {
  if (selected && name !== selected) continue;
  NodeTest.test(name + " thread transfer", () =>
    withServer(native, async ({ state, request }) => {
      const seen = outcomes.get(name) ?? {};
      outcomes.set(name, seen);
      seedThread(state, "origin");
      seedRun(state, "origin", "completed");
      seedThread(state, "other");
      const full = await client(request, await credential(state, "full-access"));
      const reader = await client(request, await credential(state, "read-only"));
      const transfer = (args, caller = full) => caller.call(args, "t3_thread_transfer");
      const run = { type: "run", runId: "origin-run" };
      for (const [label, args, caller] of [
        ["status of nothing", { action: "status", threadId: "origin" }],
        ["status of unknown", { action: "status", threadId: "absent" }],
        ["no thread", { action: "status" }],
        ["read-only fork", { action: "fork", threadId: "origin" }, reader],
        ["read-only status", { action: "status", threadId: "origin" }, reader],
        ["merge without target", { action: "merge_back", threadId: "origin" }],
        [
          "merge of a stranger",
          { action: "merge_back", threadId: "other", targetThreadId: "origin" },
        ],
      ]) {
        seen["transfer " + label] = outcome(await transfer(args, caller));
      }
      const forked = await transfer({
        action: "fork",
        threadId: "origin",
        sourcePoint: run,
        title: "\n  Side road  \nsecond line",
      });
      NodeAssert.notEqual(forked.isError, true, JSON.stringify(forked));
      const child = forked.structuredContent.targetThreadId;
      const links = async (threadId) => {
        const result = await transfer({ action: "status", threadId });
        return result.structuredContent.transfers.map((entry) => [
          entry.sourceThreadId === child ? "child" : entry.sourceThreadId,
          entry.targetThreadId === child ? "child" : entry.targetThreadId,
          entry.status,
        ]);
      };
      {
        using db = open(state);
        const row = db
          .prepare(
            "SELECT title,payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?",
          )
          .get(child);
        const payload = JSON.parse(row.payload_json);
        seen["transfer forked thread"] = [
          row.title,
          payload.createdBy,
          payload.creationSource,
          payload.lineage.parentThreadId,
          payload.lineage.relationshipToParent,
        ];
      }
      seen["transfer after fork"] = await links("origin");
      const back = { action: "merge_back", threadId: child, targetThreadId: "origin" };
      seen["transfer merge with no run"] = outcome(await transfer(back));
      seedRun(state, child, "completed", "child-run");
      seen["transfer merge of latest without checkpoint"] = outcome(await transfer(back));
      const childRun = { type: "run", runId: "child-run" };
      seen["transfer merge"] = outcome(await transfer({ ...back, sourcePoint: childRun }));
      seen["transfer after merge"] = await links("origin");
    }),
  );
}

// Rust only: Node keeps agent MCP sessions in memory, so a fixture cannot bind one to a thread.
NodeTest.test("rust create_threads", { skip: selected === "node" }, () =>
  withServer(NodePath.resolve(binary), async ({ state, request }) => {
    // An external server reads as installed without a probe, and the prompted thread reaches none.
    await NodeFSP.writeFile(
      NodePath.join(state, "settings.json"),
      JSON.stringify({
        providerInstances: {
          codex: {
            driver: "opencode",
            enabled: true,
            config: { serverUrl: "http://127.0.0.1:1" },
          },
          gone: {
            driver: "pi",
            enabled: true,
            config: { binaryPath: NodePath.join(state, "no-pi") },
          },
        },
      }),
    );
    seedThread(state, "parent", { branch: "main" });
    seedRun(state, "parent", "running", "parent");
    const agent = await credential(state, "full-access", "parent");
    {
      using db = open(state);
      db.exec(`UPDATE orchestration_v2_projection_runs
        SET payload_json=json_set(payload_json,'$.rootNodeId','parent-root') WHERE run_id='parent'`);
      db.exec(`UPDATE native_provider_jobs SET selection='{"instanceId":"codex","model":"gpt-5.4"}'
        WHERE run_id='parent'`);
    }
    const caller = await client(request, agent);
    const outside = await client(request, await credential(state, "full-access"));
    const listed = async (who) => (await who.tools()).some(({ name }) => name === "create_threads");
    NodeAssert.deepEqual([await listed(caller), await listed(outside)], [true, false]);

    const create = (args) => caller.call(args, "create_threads");
    const args = {
      clientRequestId: "one",
      threads: [{}, { title: "Named", runtimeMode: "approval-required" }, { prompt: "Go\nmore" }],
    };
    const first = await create(args);
    NodeAssert.notEqual(first.isError, true, JSON.stringify(first));
    const threads = first.structuredContent.threads;
    NodeAssert.deepEqual(
      threads.map(({ title, createdBy, creationSource, model }) => [
        title,
        createdBy,
        creationSource,
        model,
      ]),
      ["parent thread 1", "Named", "Go"].map((title) => [title, "agent", "mcp", "gpt-5.4"]),
    );
    NodeAssert.deepEqual([threads[0].runId, threads[0].status], [null, "idle"]);
    NodeAssert.equal(typeof threads[2].runId, "string");
    const replay = await create(args);
    NodeAssert.deepEqual(
      replay.structuredContent.threads.map(({ threadId, runId }) => [threadId, runId]),
      threads.map(({ threadId, runId }) => [threadId, runId]),
    );
    const unknown = await create({ threads: [{ target: { providerInstanceId: "absent" } }] });
    NodeAssert.equal(unknown.isError, true);
    NodeAssert.match(JSON.stringify(unknown), /provider_unavailable/);
    const refusal = async (target) => JSON.stringify(await create({ threads: [{ target }] }));
    NodeAssert.match(
      await refusal({ providerInstanceId: "gone" }),
      /Provider executable is not installed/,
    );
    NodeAssert.match(await refusal({ model: "nope" }), /Advertised models: default/);

    using db = open(state);
    const rows = (sql) => db.prepare(sql).all();
    NodeAssert.equal(
      rows(`SELECT 1 FROM orchestration_v2_projection_turn_items
        WHERE thread_id='parent' AND type='thread_created'`).length,
      3,
    );
    NodeAssert.deepEqual(
      rows(`SELECT runtime_mode,json_extract(payload_json,'$.branch') AS branch
        FROM orchestration_v2_projection_threads WHERE thread_id LIKE 'thread:mcp:%'
        ORDER BY thread_id`).map((row) => [row.runtime_mode, row.branch]),
      [
        ["full-access", "main"],
        ["approval-required", "main"],
        ["full-access", "main"],
      ],
    );
  }),
);

NodeTest.test("rust t3_thread_import", { skip: selected === "node" }, () =>
  withServer(NodePath.resolve(binary), async ({ state, request }) => {
    await NodeFSP.writeFile(
      NodePath.join(state, "settings.json"),
      JSON.stringify({
        linkedEnvironmentsEnabled: true,
        providerInstances: {
          codex: { driver: "opencode", enabled: true, config: { serverUrl: "http://127.0.0.1:1" } },
        },
      }),
    );
    seedThread(state, "parent");
    const link = await client(request, await credential(state, "full-access", undefined, true));
    const local = await client(request, await credential(state, "full-access"));
    const listed = async (who) =>
      (await who.tools()).some(({ name }) => name === "t3_thread_import");
    NodeAssert.deepEqual([await listed(link), await listed(local)], [true, false]);

    const args = {
      source: { environmentId: "there", threadId: "origin", handoffId: "move-1" },
      projectId: "organize-project",
      title: "Moved",
      modelSelection: { instanceId: "codex", model: "gpt-5.4" },
      messages: [
        { role: "user", text: "Hello", createdAt: "2026-01-01T00:00:00.000Z" },
        { role: "assistant", text: "Hi", createdAt: "2026-01-01T00:00:01.000Z" },
      ],
      continuationPrompt: "Carry on",
    };
    const call = (input) => link.call(input, "t3_thread_import");
    const first = await call(args);
    NodeAssert.notEqual(first.isError, true, JSON.stringify(first));
    const imported = first.structuredContent;
    NodeAssert.match(imported.threadId, /^thread:import:[0-9a-f]{32}$/);
    NodeAssert.equal(imported.created, true);
    NodeAssert.equal(typeof imported.runId, "string", JSON.stringify(imported));
    NodeAssert.deepEqual((await call(args)).structuredContent, { ...imported, created: false });
    NodeAssert.match(
      JSON.stringify(await call({ ...args, projectId: "absent" })),
      /The project was not found/,
    );

    using db = open(state);
    const rows = (sql) => db.prepare(sql).all(imported.threadId);
    NodeAssert.deepEqual(
      rows(`SELECT type,run_id IS NULL AS past FROM orchestration_v2_projection_turn_items
        WHERE thread_id=? AND type IN ('user_message','assistant_message') ORDER BY ordinal`).map(
        (row) => [row.type, row.past],
      ),
      [
        ["user_message", 1],
        ["assistant_message", 1],
        ["user_message", 0],
      ],
    );
    const [thread] = rows(`SELECT payload_json FROM orchestration_v2_projection_threads
      WHERE thread_id=?`).map((row) => JSON.parse(row.payload_json));
    NodeAssert.deepEqual(
      [thread.historyOrigin, typeof thread.linkOrigin?.sessionId],
      ["v1_import", "string"],
    );
    const [message] = db
      .prepare("SELECT payload_json FROM orchestration_v2_projection_messages WHERE message_id=?")
      .all(imported.threadId + ":continue")
      .map((row) => JSON.parse(row.payload_json));
    NodeAssert.deepEqual(message.linkedSender, {
      environmentId: "there",
      threadId: "origin",
      title: "Moved",
    });
  }),
);

NodeTest.test("Node and Rust decided alike", { skip: selected !== undefined }, () => {
  const node = outcomes.get("node");
  const rust = outcomes.get("rust");
  NodeAssert.ok(node && rust, "both servers must have run");
  const differences = Object.keys(node)
    .filter((label) => !NodeUtil.isDeepStrictEqual(node[label], rust[label]))
    .map((label) => ({ label, node: node[label], rust: rust[label] }));
  NodeAssert.deepEqual(differences, []);
});
