import * as NodeAssert from "node:assert/strict";
import * as NodeCrypto from "node:crypto";
import * as NodeEvents from "node:events";
import * as NodeFSP from "node:fs/promises";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";

const read = "orchestration:read";
const operate = "orchestration:operate";
const redirect = "http://127.0.0.1:51234/callback";
const verifier = "fixture-pkce-verifier-for-disposable-home-0123456789";
const localRequest = (origin, path, options) =>
  fetch(origin + path, {
    redirect: "manual",
    signal: AbortSignal.timeout(10_000),
    ...options,
  });

const post = (origin, path, body, headers) =>
  localRequest(origin, path, {
    method: "POST",
    headers: { "content-type": "application/json", ...headers },
    body: JSON.stringify(body),
  });

function callTool(origin, token, name, args, session) {
  return post(
    origin,
    "/mcp",
    { jsonrpc: "2.0", id: 1, method: "tools/call", params: { name, arguments: args } },
    { ...session, authorization: "Bearer " + token, accept: "application/json, text/event-stream" },
  );
}

async function toolResult(origin, token, name, args, session) {
  const response = await callTool(origin, token, name, args, session);
  const body = await response.text();
  NodeAssert.equal(response.status, 200, name + ": " + body);
  const data = response.headers.get("content-type").startsWith("text/event-stream")
    ? JSON.parse(
        body
          .split("\n")
          .find((line) => line.startsWith("data: "))
          .slice(6),
      )
    : JSON.parse(body);
  return data.result?.structuredContent ?? data.error ?? data.result;
}

export async function browserPkce({ origin, pair }, verify) {
  const registration = await post(origin, "/oauth/mcp/register", {
    client_name: "T3 parity fixture",
    redirect_uris: [redirect],
    grant_types: ["authorization_code", "refresh_token"],
    token_endpoint_auth_method: "none",
  });
  verify("browser OAuth registration", registration.status, 201);
  if (registration.status !== 201) {
    await registration.body?.cancel();
    const [authorize, token, revoke] = await Promise.all([
      localRequest(origin, "/oauth/mcp/authorize"),
      localRequest(origin, "/oauth/mcp/token", {
        method: "POST",
        body: new URLSearchParams({ grant_type: "authorization_code" }),
      }),
      localRequest(origin, "/oauth/mcp/revoke", {
        method: "POST",
        body: new URLSearchParams({ token: "unknown-fixture-token" }),
      }),
    ]);
    const status = [authorize.status, token.status, revoke.status];
    await Promise.all([authorize, token, revoke].map((response) => response.body?.cancel()));
    return {
      registration: registration.status,
      authorize: status[0],
      token: status[1],
      revoke: status[2],
    };
  }
  const client = await registration.json();
  NodeAssert.equal(client.token_endpoint_auth_method, "none");
  NodeAssert.deepEqual(client.redirect_uris, [redirect]);
  const authorization = {
    response_type: "code",
    client_id: client.client_id,
    redirect_uri: redirect,
    code_challenge_method: "S256",
    code_challenge: NodeCrypto.createHash("sha256").update(verifier).digest("base64url"),
    resource: origin + "/mcp",
    state: "t3-parity-state",
  };
  const query = new URLSearchParams(authorization);
  const authorize = await localRequest(origin, "/oauth/mcp/authorize?" + query);
  verify("browser OAuth authorize", authorize.status, 302);
  NodeAssert.equal(authorize.headers.get("location"), "/connect-agent?" + query);
  NodeAssert.equal(authorize.headers.get("referrer-policy"), "no-referrer");
  await authorize.body?.cancel();
  const unregistered = new URLSearchParams({ ...authorization, redirect_uri: redirect + "/other" });
  const refused = await localRequest(origin, "/oauth/mcp/authorize?" + unregistered);
  NodeAssert.equal(refused.status, 400);
  NodeAssert.equal(refused.headers.get("location"), null);
  await refused.body?.cancel();
  const insecure = new URLSearchParams({ ...authorization, code_challenge_method: "plain" });
  const rejectedPkce = await localRequest(origin, "/oauth/mcp/authorize?" + insecure);
  NodeAssert.equal(rejectedPkce.status, 302);
  NodeAssert.equal(
    new URL(rejectedPkce.headers.get("location")).searchParams.get("error"),
    "invalid_request",
  );
  await rejectedPkce.body?.cancel();
  const cookie = await browserSession(origin, pair(read, "access:write"));
  const details = await post(origin, "/oauth/mcp/approval", authorization, { cookie });
  NodeAssert.equal(details.status, 200);
  const { csrfToken } = await details.json();
  NodeAssert.ok(csrfToken);
  const invalidApproval = await post(
    origin,
    "/oauth/mcp/decision",
    {
      authorization,
      decision: { _tag: "browser-session", access: "read-only", csrfToken: "wrong-token" },
    },
    { cookie },
  );
  NodeAssert.equal(invalidApproval.status, 400);
  await invalidApproval.body?.cancel();
  const approval = await post(
    origin,
    "/oauth/mcp/decision",
    {
      authorization,
      decision: { _tag: "browser-session", access: "read-only", csrfToken },
    },
    { cookie },
  );
  NodeAssert.equal(approval.status, 200);
  const callback = new URL((await approval.json()).redirectTo);
  NodeAssert.equal(callback.origin + callback.pathname, redirect);
  NodeAssert.equal(callback.searchParams.get("state"), authorization.state);
  NodeAssert.equal(callback.searchParams.get("iss"), origin);
  const exchange = (code, codeVerifier = verifier) =>
    localRequest(origin, "/oauth/mcp/token", {
      method: "POST",
      body: new URLSearchParams({
        grant_type: "authorization_code",
        code,
        client_id: client.client_id,
        redirect_uri: redirect,
        code_verifier: codeVerifier,
        resource: authorization.resource,
      }),
    });
  const code = callback.searchParams.get("code");
  const tokenResponse = await exchange(code);
  verify("browser OAuth token", tokenResponse.status, 200);
  const token = await tokenResponse.json();
  NodeAssert.equal(token.scope, read);
  const replay = await exchange(code);
  NodeAssert.equal(replay.status, 400);
  NodeAssert.equal((await replay.json()).error, "invalid_grant");
  const paired = await post(origin, "/oauth/mcp/decision", {
    authorization,
    decision: { _tag: "pairing-code", access: "read-only", code: pair(read) },
  });
  NodeAssert.equal(paired.status, 200);
  const pairedCode = new URL((await paired.json()).redirectTo).searchParams.get("code");
  for (const codeVerifier of ["x".repeat(43), verifier]) {
    const invalid = await exchange(pairedCode, codeVerifier);
    NodeAssert.equal(invalid.status, 400);
    NodeAssert.equal((await invalid.json()).error, "invalid_grant");
  }
  return {
    registration: registration.status,
    authorize: authorize.status,
    token: tokenResponse.status,
    revoke: 200,
    credential: token.access_token,
  };
}

async function localFixtureCredential(home, access = "read-only", agent = false) {
  const dir = NodePath.join(home, "userdata");
  const now = Date.now();
  const expires = now + 120_000;
  const id = NodeCrypto.randomUUID();
  const scopes =
    access === "read-only" ? [read] : [read, operate, "settings:write", "source-control:write"];
  using db = new NodeSqlite.DatabaseSync(NodePath.join(dir, "statev2.sqlite"));
  db.exec("PRAGMA busy_timeout=3000");
  db.prepare(
    `INSERT INTO auth_sessions
       (session_id,subject,scopes,method,client_label,client_device_type,issued_at,expires_at)
     VALUES (?,'mcp-client',?,'bearer-access-token','T3 parity fixture','bot',?,?)`,
  ).run(id, JSON.stringify(scopes), new Date(now).toISOString(), new Date(expires).toISOString());
  if (agent) {
    db.exec(`CREATE TABLE IF NOT EXISTS native_agent_mcp_sessions(
      session_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, run_id TEXT NOT NULL)`);
    db.prepare("INSERT INTO native_agent_mcp_sessions VALUES (?,'root','agent-fixture')").run(id);
  }
  const claims = Buffer.from(
    JSON.stringify({
      v: 1,
      kind: "session",
      sid: id,
      sub: "mcp-client",
      scopes,
      method: "bearer-access-token",
      rtc: access,
      iat: now,
      exp: expires,
    }),
  ).toString("base64url");
  // Read the server key generated inside this test's temporary home.
  const key = await NodeFSP.readFile(NodePath.join(dir, "secrets", "server-signing-key.bin"));
  return claims + "." + NodeCrypto.createHmac("sha256", key).update(claims).digest("base64url");
}

function seedThreads(home, activeFamily = false) {
  const dir = NodePath.join(home, "userdata");
  using db = new NodeSqlite.DatabaseSync(NodePath.join(dir, "statev2.sqlite"));
  db.exec("PRAGMA busy_timeout=3000");
  const at = "2026-01-02T03:04:05.000Z";
  const projectId = "parity-project";
  const modelSelection = { instanceId: "codex", model: "gpt-5.4" };
  db.prepare(
    `INSERT INTO projection_projects
      (project_id,title,workspace_root,scripts_json,created_at,updated_at)
     VALUES (?,'Surface Project',?,'[]',?,?)`,
  ).run(projectId, home, at, at);
  // Fix the application high-water mark above backend-specific startup events.
  db.prepare(
    `INSERT INTO orchestration_events
      (sequence,event_id,aggregate_kind,stream_id,stream_version,event_type,
       occurred_at,actor_kind,payload_json,metadata_json)
     VALUES (500,'fixture-project-event','project',?,1,'project.created',?,'user',?,'{}')`,
  ).run(
    projectId,
    at,
    JSON.stringify({ projectId, title: "Surface Project", workspaceRoot: home }),
  );
  const insert = db.prepare(
    `INSERT INTO orchestration_v2_projection_threads
      (thread_id,project_id,title,default_provider,provider_instance_id,runtime_mode,
       interaction_mode,created_at,updated_at,archived_at,deleted_at,payload_json)
     VALUES (?,?,?,'codex','codex','full-access','default',?,?,?,?,?)`,
  );
  for (const [id, title, parent, relationship, archivedAt, deletedAt] of [
    ["root", "Golden fixture", null, null, null, null],
    ["child", "Golden hidden child", "root", "subagent", null, null],
    ["archive", "Golden archived", "root", "fork", at, null],
    ["deleted", "Golden deleted", "root", "fork", null, at],
    ["outside", "Unrelated", null, null, null, null],
    ["unicode", "Łódź GitHub", null, null, null, null],
  ]) {
    insert.run(
      id,
      projectId,
      title,
      at,
      at,
      archivedAt,
      deletedAt,
      JSON.stringify({
        id,
        title,
        projectId,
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
        archivedAt,
        deletedAt,
        lineage: {
          rootThreadId: parent ?? id,
          parentThreadId: parent,
          relationshipToParent: relationship,
        },
      }),
    );
  }
  for (const [queuedId, ordinal, queuePosition, text] of [
    ["queued-1", 1, 2, "First queued"],
    ["queued-2", 2, 1, "Second queued " + "😀".repeat(1024)],
  ]) {
    const id = activeFamily ? "fixture-run-" + ordinal : queuedId;
    const status = activeFamily ? (ordinal === 1 ? "completed" : "running") : "queued";
    const completedAt = status === "completed" ? at : null;
    const userMessageId = id + "-message";
    const run = {
      id,
      threadId: "root",
      ordinal,
      queuePosition,
      providerInstanceId: "codex",
      modelSelection,
      providerThreadId: null,
      userMessageId,
      rootNodeId: null,
      activeAttemptId: null,
      status,
      requestedAt: at,
      startedAt: activeFamily ? at : null,
      completedAt,
      checkpointId: null,
      contextHandoffId: null,
    };
    const message = {
      id: userMessageId,
      threadId: "root",
      runId: id,
      nodeId: null,
      role: "user",
      text,
      createdBy: "user",
      creationSource: "web",
      attachments: [],
      streaming: false,
      createdAt: at,
      updatedAt: at,
    };
    db.prepare(
      `INSERT INTO orchestration_v2_projection_runs
        (run_id,thread_id,ordinal,provider,provider_instance_id,status,requested_at,completed_at,payload_json)
       VALUES (?,'root',?,'codex','codex',?,?,?,?)`,
    ).run(id, ordinal, status, at, completedAt, JSON.stringify(run));
    db.prepare(
      `INSERT INTO orchestration_v2_projection_messages
        (message_id,thread_id,run_id,role,streaming,created_at,updated_at,payload_json)
       VALUES (?,'root',?,'user',0,?,?,?)`,
    ).run(userMessageId, id, at, at, JSON.stringify(message));
  }
}

function seedSearchMessages(home) {
  using db = new NodeSqlite.DatabaseSync(NodePath.join(home, "userdata", "statev2.sqlite"));
  db.exec("PRAGMA busy_timeout=3000");
  const at = "2026-01-02T03:04:05.000Z";
  const insert = db.prepare(
    `INSERT INTO orchestration_v2_projection_messages
      (message_id,thread_id,run_id,role,streaming,created_at,updated_at,payload_json)
     VALUES (?,?,NULL,?,0,?,?,?)`,
  );
  const family = "👩‍👩‍👧‍👦 🇵🇱🇺🇸 ";
  for (const [id, threadId, role, text] of [
    [
      "long-unicode",
      "outside",
      "assistant",
      `Intro ${family.repeat(6)}see **the** [zażółć\\_gęślą](https://example.test/x) for ` +
        `Crème brûlée tail ${"é".repeat(3)} ${"🇯🇵👍🏽".repeat(80)} end`,
    ],
    ["prefix-only", "unicode", "user", "creme brulees are mentioned once"],
    ["cjk", "unicode", "assistant", `${"あ".repeat(60)}東京タワー v2 の写真`],
  ]) {
    const message = {
      id,
      threadId,
      runId: null,
      nodeId: null,
      role,
      text,
      createdBy: role === "user" ? "user" : "agent",
      creationSource: "web",
      attachments: [],
      streaming: false,
      createdAt: at,
      updatedAt: at,
    };
    insert.run(id, threadId, role, at, at, JSON.stringify(message));
  }
}

const broaderSearches = {
  "multiword typo title search": "lodz githbu",
  "cross-field title search": "surface golden",
  "filler word title search": "the golden",
  "long Unicode message snippet": "creme brulee",
  "link text message snippet": "zażółć gęślą",
  "stroke letter the message index keeps": "zazolc gesla",
  "exact phrase message search": "“brulee tail”",
  "two-character CJK message search": "東京",
  "short word narrows message search": "タワー v2",
};

async function browserSession(origin, credential) {
  const session = await post(origin, "/api/auth/browser-session", { credential });
  NodeAssert.equal(session.status, 200);
  const cookie = session.headers.getSetCookie()[0].split(";", 1)[0];
  await session.body?.cancel();
  return cookie;
}

async function rpc({ origin, pair }, tag, payload) {
  const cookie = await browserSession(origin, pair(read, operate));
  const response = await localRequest(origin, "/api/auth/websocket-ticket/rpc", {
    method: "POST",
    headers: { cookie },
  });
  NodeAssert.equal(response.status, 200);
  const { ticket } = await response.json();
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
        payload,
        headers: [],
      }),
    );
    for await (const [event] of messages) {
      const frame = JSON.parse(event.data);
      if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
      if (frame._tag !== "Exit" || frame.requestId !== "1") continue;
      return frame.exit;
    }
  } finally {
    socket.close();
  }
}

async function family(context, threadId) {
  const exit = await rpc(context, "orchestration.getThreadFamily", { threadId });
  if (exit._tag === "Success") {
    using db = new NodeSqlite.DatabaseSync(
      NodePath.join(context.home, "userdata", "statev2.sqlite"),
      {
        readOnly: true,
      },
    );
    const { sequence } = db
      .prepare(
        `SELECT max(sequence) AS sequence FROM orchestration_events
       WHERE aggregate_kind='project' OR (aggregate_kind='thread' AND application_event_version=2)`,
      )
      .get();
    NodeAssert.ok(sequence >= 500);
    NodeAssert.equal(exit.value.snapshotSequence, sequence);
    exit.value.snapshotSequence = "<application sequence>";
  }
  return exit;
}

export async function reviewedRpcCases(context) {
  seedThreads(context.home, true);
  const at = "2026-01-02T03:04:05.000Z";
  const providerThreadId = "fixture-provider-thread";
  const forkedFrom = { type: "run", threadId: "root", runId: "fixture-run-1" };
  {
    using db = new NodeSqlite.DatabaseSync(
      NodePath.join(context.home, "userdata", "statev2.sqlite"),
    );
    db.exec("PRAGMA busy_timeout=3000");
    db.prepare(
      `UPDATE orchestration_v2_projection_threads
       SET payload_json=json_set(payload_json, '$.forkedFrom', json(?),
         '$.lineage.relationshipToParent', 'fork') WHERE thread_id='child'`,
    ).run(JSON.stringify(forkedFrom));
    db.prepare(
      `UPDATE orchestration_v2_projection_threads SET active_provider_thread_id=?,
         payload_json=json_set(payload_json, '$.activeProviderThreadId', ?) WHERE thread_id='root'`,
    ).run(providerThreadId, providerThreadId);
    db.prepare(
      `INSERT INTO orchestration_v2_projection_provider_threads
         (provider_thread_id,thread_id,provider,provider_instance_id,status,first_run_ordinal,
          last_run_ordinal,updated_at,payload_json)
       VALUES (?,'root','codex','codex','active',1,2,?,?)`,
    ).run(
      providerThreadId,
      at,
      JSON.stringify({
        id: providerThreadId,
        appThreadId: "root",
        driver: "codex",
        providerInstanceId: "codex",
        providerSessionId: null,
        ownerNodeId: null,
        nativeThreadRef: null,
        nativeConversationHeadRef: null,
        status: "active",
        firstRunOrdinal: 1,
        lastRunOrdinal: 2,
        handoffIds: [],
        forkedFrom: null,
        goal: { objective: "Fixture active goal", status: "active" },
        pendingBackgroundTasks: [{ kind: "command", taskId: "fixture-background-task" }],
        createdAt: at,
        updatedAt: at,
      }),
    );
    for (const ordinal of [1, 2]) {
      const id = "fixture-run-" + ordinal;
      db.prepare(
        `UPDATE orchestration_v2_projection_runs SET provider_thread_id=?,
           payload_json=json_set(payload_json, '$.providerThreadId', ?) WHERE run_id=?`,
      ).run(providerThreadId, providerThreadId, id);
      db.prepare(
        `INSERT INTO orchestration_v2_projection_turn_items
           (turn_item_id,thread_id,run_id,ordinal,type,status,updated_at,payload_json)
         VALUES (?,'root',?,?,'user_message','completed',?,?)`,
      ).run(
        "fixture-item-" + ordinal,
        id,
        ordinal,
        at,
        JSON.stringify({ inputIntent: "new_turn" }),
      );
    }
  }

  const staleStop = await rpc(context, "orchestration.forceStopThread", {
    threadId: "root",
    runId: "fixture-run-1",
  });
  const exit = await rpc(context, "orchestration.getThreadFamily", { threadId: "child" });
  NodeAssert.equal(exit._tag, "Success", JSON.stringify(exit));
  NodeAssert.deepEqual(
    exit.value.threads.map(({ id }) => id),
    ["child", "root"],
  );
  const [child, root] = exit.value.threads;
  {
    using db = new NodeSqlite.DatabaseSync(
      NodePath.join(context.home, "userdata", "statev2.sqlite"),
    );
    db.exec("PRAGMA busy_timeout=3000");
    db.prepare(
      `UPDATE orchestration_v2_projection_runs SET status='completed', completed_at=?,
         payload_json=json_set(payload_json, '$.status', 'completed', '$.completedAt', ?)
       WHERE run_id='fixture-run-2'`,
    ).run(at, at);
  }
  const settled = await rpc(context, "orchestration.getThreadFamily", { threadId: "child" });
  NodeAssert.equal(settled._tag, "Success", JSON.stringify(settled));
  const settledRoot = settled.value.threads.find(({ id }) => id === "root");
  NodeAssert.equal(settledRoot.activeRunId, null);
  const workId = "fixture-background-command";
  {
    using db = new NodeSqlite.DatabaseSync(
      NodePath.join(context.home, "userdata", "statev2.sqlite"),
    );
    db.exec("PRAGMA busy_timeout=3000");
    const runId = "fixture-run-2";
    const attemptId = "fixture-attempt";
    const turnId = "fixture-provider-turn";
    const nodeId = "fixture-node";
    db.prepare(
      `UPDATE orchestration_v2_projection_runs
         SET payload_json=json_set(payload_json,'$.activeAttemptId',?) WHERE run_id=?`,
    ).run(attemptId, runId);
    db.prepare(
      `INSERT INTO orchestration_v2_projection_run_attempts
         (attempt_id,thread_id,run_id,attempt_ordinal,root_node_id,provider,
          provider_thread_id,provider_turn_id,status,payload_json)
       VALUES (?,'root',?,1,?,'codex',?,?,'completed',?)`,
    ).run(
      attemptId,
      runId,
      nodeId,
      providerThreadId,
      turnId,
      JSON.stringify({
        id: attemptId,
        runId,
        attemptOrdinal: 1,
        rootNodeId: nodeId,
        providerInstanceId: "codex",
        providerThreadId,
        providerTurnId: turnId,
        reason: "initial",
        status: "completed",
        startedAt: at,
        completedAt: at,
      }),
    );
    db.prepare(
      `INSERT INTO orchestration_v2_projection_provider_turns
         (provider_turn_id,thread_id,provider_thread_id,node_id,run_attempt_id,ordinal,
          status,started_at,completed_at,payload_json)
       VALUES (?,'root',?,?,?,1,'completed',?,?,?)`,
    ).run(
      turnId,
      providerThreadId,
      nodeId,
      attemptId,
      at,
      at,
      JSON.stringify({
        id: turnId,
        providerThreadId,
        nodeId,
        runAttemptId: attemptId,
        nativeTurnRef: { driver: "codex", nativeId: null, strength: "none" },
        ordinal: 1,
        status: "completed",
        startedAt: at,
        completedAt: at,
      }),
    );
    db.prepare(
      `INSERT INTO orchestration_v2_projection_turn_items
         (turn_item_id,thread_id,run_id,node_id,provider_thread_id,provider_turn_id,
          ordinal,type,status,updated_at,payload_json)
       VALUES (?,'root',?,?,?,?,3,'command_execution','running',?,?)`,
    ).run(
      workId,
      runId,
      nodeId,
      providerThreadId,
      turnId,
      at,
      JSON.stringify({
        id: workId,
        threadId: "root",
        runId,
        nodeId,
        providerThreadId,
        providerTurnId: turnId,
        nativeItemRef: null,
        parentItemId: null,
        ordinal: 3,
        status: "running",
        title: null,
        startedAt: at,
        completedAt: null,
        updatedAt: at,
        type: "command_execution",
        input: "echo fixture",
      }),
    );
  }
  const before = await rpc(context, "orchestration.getThreadFamily", { threadId: "root" });
  const forceBackground = await rpc(context, "orchestration.forceStopThread", { threadId: "root" });
  const recovered = await rpc(context, "orchestration.getThreadFamily", { threadId: "root" });
  NodeAssert.equal(before._tag, "Success", JSON.stringify(before));
  NodeAssert.equal(recovered._tag, "Success", JSON.stringify(recovered));
  using db = new NodeSqlite.DatabaseSync(
    NodePath.join(context.home, "userdata", "statev2.sqlite"),
    { readOnly: true },
  );
  return {
    staleStop,
    backgroundRecovery: {
      result: forceBackground,
      before: before.value.threads.find(({ id }) => id === "root").pendingBackgroundTasks,
      after: recovered.value.threads.find(({ id }) => id === "root").pendingBackgroundTasks,
      workStatus: db
        .prepare("SELECT status FROM orchestration_v2_projection_turn_items WHERE turn_item_id=?")
        .get(workId).status,
      runStatus: db
        .prepare("SELECT status FROM orchestration_v2_projection_runs WHERE run_id='fixture-run-2'")
        .get().status,
    },
    activeProvider: {
      activeRunId: root.activeRunId,
      activeProviderThreadId: root.activeProviderThreadId,
      activityRunStatus: root.activityRunStatus,
      goal: root.goal,
      providerInstanceHistory: root.providerInstanceHistory,
      pendingWhileRunning: root.pendingBackgroundTasks,
      pendingAfterRun: settledRoot.pendingBackgroundTasks,
    },
    inheritedHistory: {
      forkedFrom: child.forkedFrom,
      sourceItemCount: root.itemCount,
      localItemCount: child.itemCount,
      visibleItemCount: child.visibleItemCount,
    },
  };
}

async function checkNativeQueueWrites(home, origin) {
  using db = new NodeSqlite.DatabaseSync(NodePath.join(home, "userdata", "statev2.sqlite"));
  db.exec("PRAGMA busy_timeout=3000; BEGIN IMMEDIATE");
  db.exec(
    `UPDATE orchestration_v2_projection_runs
       SET payload_json=json_set(payload_json,'$.queueHeld',json('true'))
       WHERE thread_id='root';
     INSERT INTO native_provider_jobs(run_id,thread_id,project_id,selection,mode,prompt,state)
       SELECT run_id,'root','parity-project',json_extract(payload_json,'$.modelSelection'),
         'full-access','fixture','queued'
       FROM orchestration_v2_projection_runs WHERE thread_id='root';
     COMMIT`,
  );
  db.exec(`BEGIN IMMEDIATE;
    INSERT INTO native_provider_jobs(run_id,thread_id,project_id,selection,mode,prompt,state)
    SELECT 'agent-fixture',thread_id,project_id,selection,mode,prompt,'running'
    FROM native_provider_jobs WHERE run_id='queued-1';
    INSERT INTO orchestration_v2_projection_runs
      (run_id,thread_id,ordinal,provider,provider_instance_id,status,requested_at,payload_json)
    SELECT 'agent-fixture',thread_id,3,provider,provider_instance_id,'running',requested_at,
      json_set(payload_json,'$.id','agent-fixture','$.ordinal',3,'$.status','running')
    FROM orchestration_v2_projection_runs WHERE run_id='queued-1';
    COMMIT`);
  const token = await localFixtureCredential(home, "full-access");
  const agentToken = await localFixtureCredential(home, "full-access", true);
  const queue = (args) => toolResult(origin, token, "t3_queue", { threadId: "root", ...args });
  const agentQueue = (args) => toolResult(origin, agentToken, "t3_queue", args);
  const action = { queuedRunId: "queued-1" };
  const signOut = await queue({ action: "edit", ...action, text: " /LOGOUT " });
  NodeAssert.equal(signOut.isError, true);
  const denied = await agentQueue({ action: "cancel", ...action, threadId: "outside" });
  NodeAssert.equal(denied.isError, true);
  NodeAssert.ok(
    (await agentQueue({ action: "edit", ...action, text: "Updated fixture" })).sequence > 500,
  );
  NodeAssert.ok(
    (await queue({ action: "reorder", ...action, beforeRunId: "queued-2" })).sequence > 500,
  );
  const list = await queue({ action: "list", limit: 1 });
  NodeAssert.equal(list.items[0].queuedRunId, "queued-1");
  NodeAssert.equal(list.items[0].text, "Updated fixture");
  NodeAssert.ok((await agentQueue({ action: "cancel", ...action })).sequence > 500);
  NodeAssert.equal((await queue({ action: "read", ...action })).isError, true);
  const remaining = await queue({ action: "list" });
  NodeAssert.deepEqual(
    remaining.items.map(({ queuedRunId }) => queuedRunId),
    ["queued-2"],
  );
}

export async function authenticatedCases(context) {
  const { origin, home, native } = context;
  seedThreads(home);
  seedSearchMessages(home);
  const oauth = await browserPkce(context, (label, actual, expected) => {
    if (!native) NodeAssert.equal(actual, expected, label);
  });
  const { credential, ...oauthStatus } = oauth;
  const token = credential ?? (await localFixtureCredential(home));
  const session = {};
  const init = await post(
    origin,
    "/mcp",
    {
      jsonrpc: "2.0",
      id: 1,
      method: "initialize",
      params: {
        protocolVersion: "2025-06-18",
        capabilities: {},
        clientInfo: { name: "parity", version: "1" },
      },
    },
    { authorization: "Bearer " + token, accept: "application/json, text/event-stream" },
  );
  NodeAssert.equal(init.status, 200, await init.text());
  const sessionId = init.headers.get("mcp-session-id");
  if (sessionId) session["mcp-session-id"] = sessionId;
  session["mcp-protocol-version"] = "2025-06-18";
  const tool = (name, args) => toolResult(origin, token, name, args, session);
  const search = await tool("t3_thread_search", { query: "Golden", projectId: "parity-project" });
  const environmentId = (
    await NodeFSP.readFile(NodePath.join(home, "userdata", "environment-id"), "utf8")
  ).trim();
  const messageSearch = await tool("t3_thread_search", {
    query: "first queued",
    projectId: "parity-project",
  });
  const unicodeSearch = await tool("t3_thread_search", { query: "“lodz github”" });
  const typoSearch = await tool("t3_thread_search", { query: "githbu" });
  const broader = {};
  for (const [label, query] of Object.entries(broaderSearches)) {
    broader[label] = await tool("t3_thread_search", { query, projectId: "parity-project" });
  }
  for (const result of [
    search,
    messageSearch,
    unicodeSearch,
    typoSearch,
    ...Object.values(broader),
  ]) {
    for (const match of result.matches ?? []) {
      NodeAssert.ok(match.link.includes(environmentId), match.link);
      match.link = match.link.replace(environmentId, "<environment>");
    }
  }
  const denied = await tool("t3_queue", {
    action: "cancel",
    threadId: "root",
    queuedRunId: "queued-1",
  });
  NodeAssert.equal(denied.isError, true, "A read-only MCP client cannot cancel queued work");
  const results = {
    "family from a deleted member": await family(context, "deleted"),
    "unknown family": await family(context, "unknown-thread"),
    "thread title search": search,
    "thread message search": messageSearch,
    "exact Unicode title search": unicodeSearch,
    "single-word typo title search": typoSearch,
    ...broader,
    "queue list": await tool("t3_queue", { action: "list", threadId: "root", limit: 1 }),
    "read-only queue write": { denied: denied.isError },
    "queue read": await tool("t3_queue", {
      action: "read",
      threadId: "root",
      queuedRunId: "queued-1",
    }),
  };
  if (!native) {
    NodeAssert.deepEqual(
      search.matches.map(({ threadId }) => threadId),
      ["root"],
    );
    NodeAssert.equal(results["queue list"].items[0].queuedRunId, "queued-2");
    NodeAssert.equal(results["queue list"].items[0].truncated, true);
    NodeAssert.equal(results["queue list"].nextCursor, 1);
    NodeAssert.equal(results["queue read"].text, "First queued");
    NodeAssert.equal(messageSearch.matches[0]?.snippet, "First queued");
    NodeAssert.equal(unicodeSearch.matches[0]?.threadId, "unicode");
    NodeAssert.equal(typoSearch.matches[0]?.threadId, "unicode");
    const found = (label) => broader[label].matches.map(({ threadId }) => threadId);
    NodeAssert.deepEqual(found("multiword typo title search"), ["unicode"]);
    NodeAssert.deepEqual(found("cross-field title search"), ["root"]);
    NodeAssert.deepEqual(found("filler word title search"), ["root"]);
    NodeAssert.deepEqual(found("long Unicode message snippet"), ["outside", "unicode"]);
    NodeAssert.deepEqual(found("link text message snippet"), ["outside"]);
    NodeAssert.deepEqual(found("stroke letter the message index keeps"), []);
    NodeAssert.deepEqual(found("exact phrase message search"), ["outside"]);
    NodeAssert.deepEqual(found("two-character CJK message search"), ["unicode"]);
    NodeAssert.deepEqual(found("short word narrows message search"), ["unicode"]);
    NodeAssert.match(broader["long Unicode message snippet"].matches[0].snippet, /^….*Crème.*…$/u);
  }
  if (credential) {
    const revoke = await localRequest(origin, "/oauth/mcp/revoke", {
      method: "POST",
      body: new URLSearchParams({ token }),
    });
    oauthStatus.revoke = revoke.status;
    await revoke.body?.cancel();
    const rejected = await callTool(origin, token, "t3_thread_search", { query: "absent fixture" });
    NodeAssert.equal(rejected.status, 401);
    await rejected.body?.cancel();
  }
  if (native) await checkNativeQueueWrites(home, origin);
  return { ...results, oauth: oauthStatus };
}
