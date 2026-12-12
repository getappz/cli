import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeEvents from "node:events";
import * as NodeFS from "node:fs";
import * as NodeNet from "node:net";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import * as NodeTimersPromises from "node:timers/promises";
import { replayFixtures } from "./thread_history_replay_fixtures.mjs";

// cargo build --manifest-path rust/app/Cargo.toml --bin appz-code
// node rust/app/tests/thread_history_parity.mjs
const root = NodePath.resolve(import.meta.dirname, "../../..");
const reference = NodePath.join(root, "apps/server/src/bin.ts");
const binary = NodePath.join(root, "rust/app/target/debug/appz-code");
const rust = NodePath.resolve(
  process.env.HISTORY_RUST_BINARY ?? (NodeFS.existsSync(binary) ? binary : binary + ".exe"),
);
const at = "2026-12-05T01:02:03.000Z";

function expand(container, ids) {
  function record(row) {
    for (const [key, value] of Object.entries(row)) {
      if ((key === "id" || key.endsWith("Id")) && typeof value === "number") row[key] = ids[value];
      else if (key.endsWith("Ids") && Array.isArray(value))
        row[key] = value.map((x) => (typeof x === "number" ? ids[x] : x));
      else if (key === "item" && value && typeof value === "object") record(value);
    }
  }
  for (const value of Object.values(container)) {
    if (Array.isArray(value)) {
      for (const row of value) if (row && typeof row === "object") record(row);
    } else if (value && typeof value === "object") record(value);
  }
}
function encodeCursor(id, ordinal) {
  return Buffer.from(
    JSON.stringify({ v: 1, seq: 0, st: "fixture-thread", si: id, p: ordinal, o: ordinal }),
  ).toString("base64url");
}

async function startServer(kind, base) {
  const fallbackLog = NodePath.join(base, "rust-fallback.log");
  // The fixtures carry fixed dates, which age-based auto-settle would act on.
  NodeFS.mkdirSync(NodePath.join(base, "userdata"), { recursive: true });
  NodeFS.writeFileSync(
    NodePath.join(base, "userdata/settings.json"),
    JSON.stringify({ sidebarAutoSettleAfterDays: null }),
  );

  const env = {
    ...Object.fromEntries(
      Object.entries(process.env).filter(
        ([key]) => !key.startsWith("T3CODE_") && !key.startsWith("RUST_ANYTHING_"),
      ),
    ),
    CI: "1",
    NO_COLOR: "1",
    T3CODE_HOME: base,
    T3CODE_TELEMETRY_ENABLED: "false",
    T3CODE_NATIVE_SERVICE_LAUNCHER: "1",
    NODE_DISABLE_COMPILE_CACHE: "0",
    NODE_COMPILE_CACHE: NodePath.join(base, "node-cache"),
  };
  if (kind === "rust") env.RUST_ANYTHING_FALLBACK_LOG = fallbackLog;
  const server = NodeNet.createServer().listen(0, "127.0.0.1");
  await NodeEvents.once(server, "listening");
  const port = server.address().port;
  await new Promise((done) => server.close(done));
  const origin = "http://127.0.0.1:" + port;
  const app = kind === "rust" ? rust : process.execPath;
  const args = kind === "rust" ? [] : [reference];
  const child = NodeChildProcess.spawn(
    app,
    [
      ...args,
      "serve",
      "--host",
      "127.0.0.1",
      "--port",
      String(port),
      "--base-dir",
      base,
      "--dev-url",
      "http://127.0.0.1:1",
      "--no-browser",
    ],
    { env, windowsHide: true },
  );
  const closed = NodeEvents.once(child, "exit");
  let logs = "";
  child.stdout.on("data", (data) => (logs = (logs + data).slice(-3000)));
  child.stderr.on("data", (data) => (logs = (logs + data).slice(-3000)));
  let socket;
  const close = async () => {
    socket?.close();
    if (child.exitCode === null) child.kill();
    await closed;
    if (kind === "rust" && NodeFS.existsSync(fallbackLog)) {
      NodeAssert.equal(NodeFS.readFileSync(fallbackLog, "utf8").trim(), "", "Rust fell back");
    }
  };
  try {
    const deadline = Date.now() + 300_000;
    for (;;) {
      const response = await fetch(origin + "/.well-known/t3/environment", {
        signal: AbortSignal.timeout(1000),
      }).catch(() => null);
      await response?.body?.cancel();
      if (response?.ok) break;
      NodeAssert.ok(
        child.exitCode === null && Date.now() < deadline,
        kind + " startup exited=" + child.exitCode + "\n" + logs,
      );
      await NodeTimersPromises.setTimeout(100);
    }
    const pairing = NodeChildProcess.execFileSync(
      app,
      [...args, "pair", "--base-dir", base, "--scope", "orchestration:read"],
      { env, encoding: "utf8", timeout: 180_000, windowsHide: true },
    );
    const credential = /^Token: (.+)$/m.exec(pairing)?.[1];
    NodeAssert.ok(credential, kind + " pairing");
    const auth = await fetch(origin + "/api/auth/browser-session", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ credential }),
    });
    NodeAssert.equal(auth.status, 200);
    const cookie = auth.headers.getSetCookie()[0].split(";")[0];
    await auth.body.cancel();
    const get = async (path, threadId = "fixture-thread") => {
      const res = await fetch(origin + "/api/orchestration/threads/" + threadId + path, {
        headers: { cookie, "x-t3-orchestration-protocol": "2" },
      });
      NodeAssert.equal(
        res.status,
        200,
        kind + " " + path + " " + (res.ok ? "" : await res.text()) + "\n" + logs,
      );
      return await res.json();
    };
    const connect = async () => {
      const ticket = await fetch(origin + "/api/auth/websocket-ticket/rpc", {
        method: "POST",
        headers: { cookie },
      });
      NodeAssert.equal(ticket.status, 200);
      socket = new WebSocket(
        origin.replace("http:", "ws:") +
          "/ws?orchestrationProtocol=2&wsTicket=" +
          encodeURIComponent((await ticket.json()).ticket),
      );
      await NodeEvents.once(socket, "open", { signal: AbortSignal.timeout(5000) });
      return socket;
    };
    return { get, connect, origin, cookie, logs: () => logs, [Symbol.asyncDispose]: close };
  } catch (error) {
    await close();
    throw error;
  }
}

function cleanup(base) {
  try {
    NodeFS.rmSync(base, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 });
  } catch (error) {
    console.warn("Scratch cleanup:", error.code);
  }
}

async function readLifecycle(socket, id, waitForMigration) {
  const lifecycle = [];
  const frames = NodeEvents.on(socket, "message", { signal: AbortSignal.timeout(10_000) });
  socket.send(
    JSON.stringify({
      _tag: "Request",
      id,
      tag: "subscribeServerLifecycle",
      headers: [],
      payload: {},
    }),
  );
  for await (const [message] of frames) {
    const frame = JSON.parse(message.data);
    if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
    if (frame.requestId !== id) continue;
    NodeAssert.equal(frame._tag, "Chunk", JSON.stringify(frame));
    lifecycle.push(...frame.values);
    socket.send(JSON.stringify({ _tag: "Ack", requestId: id }));
    if (
      lifecycle.some(({ type }) => type === "ready") &&
      (!waitForMigration ||
        lifecycle.some(
          ({ type, payload }) => type === "legacyThreadMigration" && payload.status === "complete",
        ))
    )
      break;
  }
  socket.send(JSON.stringify({ _tag: "Interrupt", requestId: id }));
  return lifecycle;
}

async function assertLifecycle(socket, kind, pending) {
  if (pending) await readLifecycle(socket, "await-migration", true);
  const lifecycle = await readLifecycle(socket, "lifecycle", pending !== 0);
  NodeAssert.deepEqual(
    lifecycle.map(({ sequence, type, version }) => [sequence, type, version]),
    pending
      ? [
          [2, "welcome", 1],
          [3, "ready", 1],
          [4, "legacyThreadMigration", 1],
        ]
      : [
          [1, "welcome", 1],
          [2, "ready", 1],
        ],
    kind + " late lifecycle snapshot",
  );
  if (pending) {
    NodeAssert.deepEqual(lifecycle.at(-1).payload, {
      status: "complete",
      totalThreadCount: pending,
    });
  }
}

async function run(kind) {
  const base = NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "t3-history-proof-"));
  try {
    await using server = await startServer(kind, base);
    const { get, connect, origin, cookie, logs } = server;
    using db = new NodeSqlite.DatabaseSync(NodePath.join(base, "userdata/statev2.sqlite"));
    const thread = {
      id: "fixture-thread",
      projectId: "fixture-project",
      title: "History fixture",
      providerInstanceId: "codex",
      modelSelection: { instanceId: "codex", model: "gpt-test" },
      runtimeMode: "full-access",
      interactionMode: "default",
      branch: null,
      worktreePath: null,
      forkedFrom: null,
      activeProviderThreadId: null,
      lineage: {
        rootThreadId: "fixture-thread",
        parentThreadId: null,
        relationshipToParent: null,
      },
      createdBy: "user",
      creationSource: "web",
      createdAt: at,
      updatedAt: at,
      archivedAt: null,
      deletedAt: null,
    };
    db.exec("BEGIN");
    db.prepare(
      "INSERT INTO projection_projects (project_id,title,workspace_root,scripts_json,created_at,updated_at) VALUES ('fixture-project','History project',?,'[]',?,?)",
    ).run(base, at, at);
    db.prepare(
      "INSERT INTO orchestration_v2_projection_threads (thread_id,project_id,title,default_provider,provider_instance_id,runtime_mode,interaction_mode,created_at,updated_at,payload_json) VALUES ('fixture-thread','fixture-project','History fixture','codex','codex','full-access','default',?,?,?)",
    ).run(at, at, JSON.stringify(thread));
    const insertItem = db.prepare(
      "INSERT INTO orchestration_v2_projection_turn_items (turn_item_id,thread_id,ordinal,type,status,updated_at,payload_json) VALUES (?,'fixture-thread',?,'user_message','completed',?,?)",
    );
    const insertMessage = db.prepare(
      "INSERT INTO orchestration_v2_projection_messages (message_id,thread_id,role,streaming,created_at,updated_at,payload_json) VALUES (?,'fixture-thread','user',0,?,?,?)",
    );
    const message = (n) => ({
      id: "message-" + n,
      threadId: thread.id,
      runId: null,
      nodeId: null,
      role: "user",
      text: "Question " + n,
      createdBy: "user",
      creationSource: "web",
      attachments: [],
      streaming: false,
      createdAt: at,
      updatedAt: at,
    });
    const item = (n) => ({
      id: "item-" + n,
      threadId: thread.id,
      ordinal: n,
      runId: null,
      nodeId: null,
      providerThreadId: null,
      providerTurnId: null,
      nativeItemRef: null,
      parentItemId: null,
      status: "completed",
      title: null,
      startedAt: at,
      completedAt: at,
      updatedAt: at,
      type: "user_message",
      messageId: "message-" + n,
      text: "Question " + n,
      inputIntent: "turn_start",
      attachments: [],
      createdBy: "user",
      creationSource: "web",
    });
    for (let n = 1; n <= 1250; n++) {
      insertItem.run("item-" + n, n, at, JSON.stringify(item(n)));
      insertMessage.run("message-" + n, at, at, JSON.stringify(message(n)));
    }
    const event = db.prepare(
      "INSERT INTO orchestration_events(event_id,aggregate_kind,stream_id,stream_version,event_type,occurred_at,actor_kind,payload_json,metadata_json,application_event_version) VALUES (?,'thread','fixture-thread',?,?,?,'server',?,'{}',2)",
    );
    const { lastInsertRowid: afterSequence } = event.run(
      "fixture-created",
      1,
      "thread.created",
      at,
      JSON.stringify(thread),
    );
    event.run("fixture-message", 2, "message.updated", at, JSON.stringify(message(1250)));
    event.run("fixture-future", 3, "future.event", at, "{}");
    event.run("fixture-turn-item", 4, "turn-item.updated", at, JSON.stringify(item(1250)));
    const {
      messageId: _messageId,
      inputIntent: _inputIntent,
      attachments: _attachments,
      createdBy: _createdBy,
      creationSource: _creationSource,
      text: _text,
      ...baseItem
    } = item(1250);
    event.run(
      "fixture-reasoning",
      5,
      "turn-item.updated",
      at,
      JSON.stringify({
        ...baseItem,
        id: "reasoning-1",
        ordinal: 1251,
        type: "reasoning",
        text: "Reasoning body",
        streaming: false,
      }),
    );
    event.run(
      "fixture-stream-early",
      6,
      "turn-item.updated",
      at,
      JSON.stringify({
        ...baseItem,
        id: "reasoning-2",
        ordinal: 1252,
        type: "reasoning",
        status: "running",
        text: "First part",
        streaming: true,
      }),
    );
    event.run(
      "fixture-stream-later",
      7,
      "turn-item.updated",
      at,
      JSON.stringify({
        ...baseItem,
        id: "reasoning-2",
        ordinal: 1252,
        type: "reasoning",
        status: "running",
        text: "Latest part",
        streaming: true,
      }),
    );
    const files = Array.from({ length: 201 }, (_, i) => ({
      path: "file-" + i,
      kind: "modified",
      additions: 1,
      deletions: 0,
    }));
    event.run(
      "fixture-checkpoint",
      8,
      "checkpoint.captured",
      at,
      JSON.stringify({
        id: "checkpoint",
        threadId: thread.id,
        scopeId: "scope",
        runId: null,
        nodeId: "node",
        parentCheckpointId: null,
        ordinalWithinScope: 1,
        appRunOrdinal: 1,
        ref: "ref",
        status: "ready",
        files,
        capturedAt: at,
      }),
    );
    const { lastInsertRowid: richCursor } = event.run(
      "fixture-fork-event",
      9,
      "turn-item.updated",
      at,
      JSON.stringify({
        ...baseItem,
        providerThreadId: undefined,
        id: "fork-event",
        ordinal: 1253,
        type: "fork",
        source: { type: "run", threadId: thread.id, runId: "source-run" },
        targetThreadId: "target-thread",
      }),
    );
    db.exec("COMMIT");
    const compact = await get("/bounded?compactTurnItems=1&compactIds=1&dedupeBodies=1");
    NodeAssert.equal(compact.turnItemsOmitLocalVisible, true);
    NodeAssert.deepEqual(compact.projection.turnItems, []);
    NodeAssert.ok(compact.ids.length > 0);
    expand(compact.projection, compact.ids);
    const recent = compact.projection.visibleTurnItems.map((row) => [
      row.sourceItemId,
      row.item.text,
      row.item.textOmitted,
    ]);
    const cursor = encodeCursor("item-1241", 1241);
    const detached = await get(
      "/history?cursor=" + cursor + "&throughEntryId=message-20&detach=1&compactIds=1",
    );
    NodeAssert.equal(detached.detached, true);
    NodeAssert.ok(detached.ids.length > 0);
    expand(detached, detached.ids);
    const old = await get("/history?cursor=" + detached.nextCursor);
    const nearby = await get("/history?cursor=" + cursor + "&throughEntryId=message-1230&detach=1");
    NodeAssert.equal(nearby.detached, undefined);
    const socket = await connect();
    await assertLifecycle(socket, kind, 0);
    const initialFrames = NodeEvents.on(socket, "message", {
      signal: AbortSignal.timeout(20_000),
    });
    socket.send(
      JSON.stringify({
        _tag: "Request",
        id: "7",
        tag: "orchestration.subscribeThread",
        headers: [],
        payload: {
          threadId: thread.id,
          acceptBoundedSnapshot: true,
          acceptCompactTurnItems: true,
          acceptCompactIds: true,
          acceptDedupedBodies: true,
          requestCompletionMarker: true,
        },
      }),
    );
    let socketRecent;
    for await (const [message] of initialFrames) {
      const frame = JSON.parse(message.data);
      if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
      if (frame.requestId !== "7") continue;
      NodeAssert.equal(frame._tag, "Chunk", JSON.stringify(frame).slice(0, 1000));
      const snapshot = frame.values.find((item) => item.kind === "snapshot");
      if (snapshot) {
        NodeAssert.equal(snapshot.turnItemsOmitLocalVisible, true);
        NodeAssert.equal(snapshot.projection.turnItems.length, 0);
        NodeAssert.ok(snapshot.ids.length);
        expand(snapshot.projection, snapshot.ids);
        socketRecent = snapshot.projection.visibleTurnItems.map((row) => [
          row.sourceItemId,
          row.item.text,
          row.item.textOmitted,
        ]);
      }
      if (frame.values.some((item) => item.kind === "synchronized")) break;
      socket.send(JSON.stringify({ _tag: "Ack", requestId: "7" }));
    }
    NodeAssert.deepEqual(socketRecent, recent);
    socket.send(JSON.stringify({ _tag: "Interrupt", requestId: "7" }));
    const frames = NodeEvents.on(socket, "message", { signal: AbortSignal.timeout(10_000) });
    socket.send(
      JSON.stringify({
        _tag: "Request",
        id: "1",
        tag: "orchestration.subscribeThread",
        headers: [],
        payload: {
          threadId: thread.id,
          afterSequence: Number(afterSequence),
          acceptDedupedBodies: true,
          requestCompletionMarker: true,
        },
      }),
    );
    const events = [];
    for await (const [message] of frames) {
      const frame = JSON.parse(message.data);
      if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
      if (frame.requestId !== "1") continue;
      NodeAssert.equal(frame._tag, "Chunk", JSON.stringify(frame));
      let done = false;
      for (const item of frame.values) {
        if (item.kind === "synchronized") {
          done = true;
          continue;
        }
        NodeAssert.equal(item.kind, "event", JSON.stringify(item).slice(0, 2000));
        if (item.event.type === "checkpoint.captured") {
          events.push([
            item.event.type,
            item.event.payload.files.length,
            item.event.payload.filesTotal.count,
          ]);
        } else {
          events.push([
            item.event.type,
            item.event.payload.type,
            item.event.payload.text,
            item.event.payload.textOmitted,
          ]);
        }
      }
      if (done) break;
      socket.send(JSON.stringify({ _tag: "Ack", requestId: "1" }));
    }
    NodeAssert.deepEqual(events, [
      ["message.updated", undefined, "Question 1250", undefined],
      ["turn-item.updated", "user_message", "", true],
      ["turn-item.updated", "reasoning", "Reasoning body", undefined],
      ["turn-item.updated", "reasoning", "Latest part", undefined],
      ["checkpoint.captured", 200, 201],
      ["turn-item.updated", "fork", undefined, undefined],
    ]);
    socket.send(JSON.stringify({ _tag: "Interrupt", requestId: "1" }));
    const rich = await replayFixtures();
    rich.push(
      {
        type: "turn-item.updated",
        payload: {
          ...baseItem,
          id: "wrapped-error",
          ordinal: 1255,
          type: "dynamic_tool",
          toolName: "send_to_user",
          input: { message: "hello" },
          output: {
            content: [
              {
                type: "text",
                text: {
                  text: JSON.stringify({ is_error: true, sentMessage: "hello", body: "hidden" }),
                },
              },
            ],
          },
        },
      },
      {
        type: "turn-item.updated",
        payload: {
          ...baseItem,
          id: "terminal-output",
          ordinal: 1256,
          type: "dynamic_tool",
          toolName: "lookup",
          input: {},
          output: {
            output:
              "provider prelude\nCommand output:\n" +
              JSON.stringify({ _tag: "OrchestratorMcpFailure", taskId: "task-id" }),
          },
        },
      },
      ...[undefined, 0, 7].map((exitCode, i) => ({
        type: "turn-item.updated",
        payload: {
          ...baseItem,
          id: "command-" + i,
          ordinal: 1257 + i,
          type: "command_execution",
          input: "lookup missing",
          output: "command not found",
          exitCode,
        },
      })),
      {
        type: "plan.updated",
        payload: {
          id: "todo",
          threadId: thread.id,
          runId: null,
          nodeId: "node",
          status: "active",
          kind: "todo_list",
          steps: [{ id: "step", text: "Test parity", status: "running" }],
        },
      },
      {
        type: "turn-item.updated",
        payload: {
          ...baseItem,
          id: "tool-summary",
          ordinal: 1254,
          type: "dynamic_tool",
          toolName: "mcp__t3_code_direct__t3_thread_read",
          input: { threadId: "example" },
          output: {
            structuredContent: {
              thread: {
                threadId: "example",
                title: " Read thread ",
                link: "https://example.invalid",
              },
              items: [{ text: "body" }],
            },
          },
        },
      },
    );
    const richFrames = NodeEvents.on(socket, "message", { signal: AbortSignal.timeout(20_000) });
    db.exec("BEGIN");
    for (const [i, { type, payload }] of rich.entries()) {
      if ("threadId" in payload) payload.threadId = thread.id;
      if (type.startsWith("thread.") && "projectId" in payload) payload.id = thread.id;
      if (type.startsWith("context-transfer.")) payload.sourceThreadId = thread.id;
      event.run("fixture-rich-" + i, 10 + i, type, at, JSON.stringify(payload));
    }
    db.exec("COMMIT");
    socket.send(
      JSON.stringify({
        _tag: "Request",
        id: "3",
        tag: "orchestration.subscribeThread",
        headers: [],
        payload: {
          threadId: thread.id,
          afterSequence: Number(richCursor),
          requestCompletionMarker: true,
        },
      }),
    );
    const richEvents = [];
    for await (const [message] of richFrames) {
      const frame = JSON.parse(message.data);
      if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
      if (frame.requestId !== "3") continue;
      NodeAssert.equal(frame._tag, "Chunk", JSON.stringify(frame).slice(0, 4000));
      for (const event of frame.values) {
        if (event.kind === "synchronized") break;
        NodeAssert.equal(event.kind, "event", JSON.stringify(event).slice(0, 350));
        richEvents.push(event.event);
      }
      if (frame.values.some((event) => event.kind === "synchronized")) break;
      socket.send(JSON.stringify({ _tag: "Ack", requestId: "3" }));
    }
    NodeAssert.equal(richEvents.length, rich.length);
    const replayed = (id) => richEvents.find((event) => event.payload?.id === id)?.payload;
    NodeAssert.deepEqual(replayed("wrapped-error").output, {
      isError: true,
      sentMessage: "hello",
    });
    NodeAssert.deepEqual(replayed("terminal-output").output, {
      isError: true,
      taskId: "task-id",
    });
    for (const [i, failed] of [true, undefined, true].entries()) {
      const command = replayed("command-" + i);
      NodeAssert.equal(command.outputIndicatesFailure, failed);
      NodeAssert.equal(command.outputOmitted, true);
      NodeAssert.equal(command.output, undefined);
    }
    socket.send(JSON.stringify({ _tag: "Interrupt", requestId: "3" }));
    const forkId = "fixture-child";
    const runId = "fixture-run";
    const fork = { type: "run", threadId: thread.id, runId };
    const childThread = {
      ...thread,
      id: forkId,
      title: "Child",
      forkedFrom: fork,
      lineage: {
        rootThreadId: thread.id,
        parentThreadId: thread.id,
        relationshipToParent: "fork",
      },
    };
    db.exec("BEGIN");
    db.prepare(
      "INSERT INTO orchestration_v2_projection_threads (thread_id,project_id,title,default_provider,provider_instance_id,runtime_mode,interaction_mode,created_at,updated_at,payload_json,fork_run_ids_json) VALUES (?,'fixture-project','Child','codex','codex','full-access','default',?,?,?,?)",
    ).run(forkId, at, at, JSON.stringify(childThread), JSON.stringify([runId]));
    const persistRun = db.prepare(
      "INSERT INTO orchestration_v2_projection_runs (run_id,thread_id,ordinal,provider,provider_instance_id,status,requested_at,payload_json) VALUES (?,?,?,'codex','codex','completed',?,?)",
    );
    for (const [ordinal, id] of [
      [1, runId],
      [2, "later-run"],
    ]) {
      persistRun.run(
        id,
        thread.id,
        ordinal,
        at,
        JSON.stringify({
          id,
          threadId: thread.id,
          ordinal,
          providerInstanceId: "codex",
          modelSelection: thread.modelSelection,
          userMessageId: "message-1250",
          providerThreadId: null,
          rootNodeId: null,
          activeAttemptId: null,
          status: "completed",
          requestedAt: at,
          startedAt: at,
          completedAt: at,
          checkpointId: null,
          contextHandoffId: null,
        }),
      );
    }
    const persistTool = db.prepare(
      "INSERT INTO orchestration_v2_projection_turn_items (turn_item_id,thread_id,run_id,ordinal,type,status,updated_at,payload_json) VALUES (?,?,?,?,?,'completed',?,?)",
    );
    for (const [ordinal, id, sourceRun] of [
      [1301, "visible-tool", runId],
      [1302, "hidden-tool", "later-run"],
    ]) {
      persistTool.run(
        id,
        thread.id,
        sourceRun,
        ordinal,
        "dynamic_tool",
        at,
        JSON.stringify({
          ...baseItem,
          id,
          ordinal,
          runId: sourceRun,
          type: "dynamic_tool",
          toolName: "lookup",
          input: { query: "needle" },
          output: {
            response: "tool result",
            content: [{ type: "image", mimeType: "image/png", data: "AA==" }],
          },
        }),
      );
    }
    persistTool.run(
      "note",
      forkId,
      null,
      1,
      "system_notice",
      at,
      JSON.stringify({
        ...baseItem,
        id: "note",
        threadId: forkId,
        ordinal: 1,
        type: "system_notice",
        message: "Child only",
      }),
    );
    db.exec("COMMIT");
    const childResponse = await fetch(
      origin + "/api/orchestration/threads/" + forkId + "/bounded",
      {
        headers: { cookie, "x-t3-orchestration-protocol": "2" },
      },
    );
    NodeAssert.equal(childResponse.status, 200, await childResponse.clone().text());
    const childSnapshot = await childResponse.json();
    const inheritance = childSnapshot.projection.visibleTurnItems.map((row) => [
      row.visibility,
      row.sourceThreadId,
      row.sourceItemId,
      row.item.input,
      row.item.outputOmitted,
    ]);
    NodeAssert.deepEqual(inheritance, [
      ["inherited", thread.id, "visible-tool", { query: "needle" }, true],
      ["synthetic", thread.id, "turn-item:fork:" + forkId, undefined, undefined],
      ["local", forkId, "note", undefined, undefined],
    ]);
    const rpc = async (requestId, tag, payload) => {
      const incoming = NodeEvents.on(socket, "message", { signal: AbortSignal.timeout(10_000) });
      socket.send(JSON.stringify({ _tag: "Request", id: requestId, tag, headers: [], payload }));
      for await (const [message] of incoming) {
        const frame = JSON.parse(message.data);
        if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
        if (frame.requestId !== requestId) continue;
        NodeAssert.equal(frame._tag, "Exit", JSON.stringify(frame).slice(0, 2000));
        NodeAssert.equal(frame.exit._tag, "Success", JSON.stringify(frame).slice(0, 2000));
        return frame.exit.value;
      }
    };
    const { item: toolDetail } = await rpc("4", "orchestration.getTurnItem", {
      threadId: thread.id,
      itemId: "visible-tool",
    });
    NodeAssert.deepEqual(toolDetail.input, { query: "needle" });
    NodeAssert.deepEqual(
      await rpc("6", "orchestration.getTurnItem", { threadId: forkId, itemId: "visible-tool" }),
      { item: null },
    );
    NodeAssert.equal(toolDetail.output.response, "tool result");
    NodeAssert.deepEqual(
      await rpc("5", "orchestration.getTurnItem", { threadId: forkId, itemId: "hidden-tool" }),
      { item: null },
    );
    db.prepare(
      "UPDATE orchestration_v2_projection_threads SET archived_at=?,payload_json=json_set(payload_json,'$.archivedAt',?) WHERE thread_id=?",
    ).run(at, at, forkId);
    const archived = await rpc("8", "orchestration.getArchivedShellSnapshot", {});
    const childShell = archived.threads.find((thread) => thread.id === forkId);
    NodeAssert.ok(childShell, JSON.stringify(archived).slice(0, 1200));
    const counts = [childShell.itemCount, childShell.visibleItemCount];
    NodeAssert.deepEqual(counts, [1, 3]);
    db.prepare(
      "UPDATE orchestration_v2_projection_threads SET payload_json = json_set(payload_json,'$.forkedFrom.runId','missing-run') WHERE thread_id=?",
    ).run(forkId);
    const missingRun = await fetch(origin + "/api/orchestration/threads/" + forkId + "/bounded", {
      headers: { cookie, "x-t3-orchestration-protocol": "2" },
    });
    NodeAssert.equal(missingRun.status, 200, await missingRun.clone().text());
    const missingRunRows = (await missingRun.json()).projection.visibleTurnItems.map(
      (row) => row.sourceItemId,
    );
    NodeAssert.deepEqual(missingRunRows, ["turn-item:fork:" + forkId, "note"]);
    const subject = "fixture-cohort";
    const latest = "cohort-latest";
    const active = "cohort-active";
    db.exec("BEGIN");
    db.prepare(
      "INSERT INTO orchestration_v2_projection_threads (thread_id,project_id,title,default_provider,provider_instance_id,runtime_mode,interaction_mode,created_at,updated_at,payload_json) VALUES (?,'fixture-project','Cohort','codex','codex','full-access','default',?,?,?)",
    ).run(
      subject,
      at,
      at,
      JSON.stringify({
        ...thread,
        id: subject,
        title: "Cohort",
        lineage: { ...thread.lineage, rootThreadId: subject },
      }),
    );
    for (const [ordinal, id, status] of [
      [1, "cohort-stale", "completed"],
      [2, active, "running"],
      [3, latest, "completed"],
    ]) {
      persistRun.run(
        id,
        subject,
        ordinal,
        at,
        JSON.stringify({
          id,
          threadId: subject,
          ordinal,
          providerInstanceId: "codex",
          modelSelection: thread.modelSelection,
          userMessageId: "cohort-prompt-1",
          providerThreadId: null,
          rootNodeId: null,
          activeAttemptId: null,
          status,
          requestedAt: at,
          startedAt: at,
          completedAt: status === "completed" ? at : null,
          checkpointId: null,
          contextHandoffId: null,
        }),
      );
      db.prepare("UPDATE orchestration_v2_projection_runs SET status=? WHERE run_id=?").run(
        status,
        id,
      );
    }
    const messages = db.prepare(
      "INSERT INTO orchestration_v2_projection_messages (message_id,thread_id,run_id,role,streaming,created_at,updated_at,payload_json) VALUES (?,?,?,?,0,?,?,?)",
    );
    const saveMessage = (id, runId, role, text) =>
      messages.run(
        id,
        subject,
        runId,
        role,
        at,
        at,
        JSON.stringify({
          ...message(1),
          id,
          threadId: subject,
          runId,
          role,
          text,
          createdBy: role === "user" ? "user" : "agent",
        }),
      );
    for (let n = 1; n <= 12; n++) {
      const id = "cohort-prompt-" + n,
        itemId = "cohort-item-" + n,
        text = "x".repeat(36000);
      saveMessage(id, null, "user", text);
      persistTool.run(
        itemId,
        subject,
        null,
        n * 10,
        "user_message",
        at,
        JSON.stringify({
          ...item(n),
          id: itemId,
          threadId: subject,
          ordinal: n * 10,
          messageId: id,
          text,
        }),
      );
    }
    saveMessage("latest-hidden", latest, "assistant", "Latest completed run response");
    const { inputIntent: _promptIntent, ...prompt } = item(1);
    persistTool.run(
      "latest-hidden-row",
      subject,
      latest,
      15,
      "assistant_message",
      at,
      JSON.stringify({
        ...prompt,
        id: "latest-hidden-row",
        threadId: subject,
        runId: latest,
        ordinal: 15,
        type: "assistant_message",
        messageId: "latest-hidden",
        text: "Latest completed run response",
        streaming: false,
        createdBy: "agent",
        creationSource: "server",
      }),
    );
    saveMessage("active-hidden", active, "assistant", "Active run response outside timeline");
    for (const [ordinal, id] of [
      [6, "old-plan"],
      [121, "visible-plan"],
    ]) {
      db.prepare(
        "INSERT INTO orchestration_v2_projection_plans (plan_id,thread_id,run_id,node_id,kind,status,payload_json) VALUES (?,?,?,'plan-node','proposed_plan','completed',?)",
      ).run(
        id,
        subject,
        latest,
        JSON.stringify({
          id,
          threadId: subject,
          runId: latest,
          nodeId: "plan-node",
          kind: "proposed_plan",
          status: "completed",
          markdown: "Plan body",
        }),
      );
      persistTool.run(
        id + "-row",
        subject,
        latest,
        ordinal,
        "proposed_plan",
        at,
        JSON.stringify({
          ...baseItem,
          id: id + "-row",
          threadId: subject,
          runId: latest,
          ordinal,
          type: "proposed_plan",
          planId: id,
          markdown: "Plan body",
          streaming: false,
        }),
      );
    }
    for (const [ordinal, id, status] of [
      [7, "old-handoff", "failed"],
      [122, "visible-handoff", "failed"],
      [null, "ready-handoff", "ready"],
    ]) {
      const strategy = "manual_context";
      db.prepare(
        "INSERT INTO orchestration_v2_projection_context_handoffs (context_handoff_id,thread_id,target_run_id,to_provider_thread_id,strategy,status,updated_at,payload_json) VALUES (?,?,?,'target-provider',?,?,?,?)",
      ).run(
        id,
        subject,
        latest,
        strategy,
        status,
        at,
        JSON.stringify({
          id,
          threadId: subject,
          targetRunId: latest,
          fromProviderThreadIds: [],
          toProviderThreadId: "target-provider",
          coveredRunOrdinals: { from: 1, to: 1 },
          strategy,
          status,
          summaryMessageId: null,
          summaryText: "Summary",
          createdByProviderInstanceId: null,
          createdAt: at,
          updatedAt: at,
        }),
      );
      if (ordinal !== null)
        persistTool.run(
          id + "-row",
          subject,
          latest,
          ordinal,
          "handoff",
          at,
          JSON.stringify({
            ...baseItem,
            id: id + "-row",
            threadId: subject,
            runId: latest,
            ordinal,
            type: "handoff",
            contextHandoffId: id,
            fromProviderThreadIds: [],
            toProviderThreadId: "target-provider",
            fromProviderInstanceIds: [],
            toProviderInstanceId: "codex",
            strategy,
            summary: "Summary",
          }),
        );
    }
    db.prepare(
      "INSERT INTO orchestration_v2_projection_runtime_requests (runtime_request_id,thread_id,node_id,kind,status,created_at,payload_json) VALUES ('closed-control',?,'unrelated-node','auth_refresh','resolved',?,?)",
    ).run(
      subject,
      at,
      JSON.stringify({
        id: "closed-control",
        nodeId: "unrelated-node",
        providerTurnId: null,
        nativeRequestRef: null,
        kind: "auth_refresh",
        status: "resolved",
        responseCapability: { type: "live", providerSessionId: "inactive" },
        createdAt: at,
        resolvedAt: at,
        obsolete: "x".repeat(650000),
      }),
    );
    for (const [id, runId, status] of [
      ["old-todo", "cohort-stale", "active"],
      ["latest-todo", latest, "completed"],
    ]) {
      db.prepare(
        "INSERT INTO orchestration_v2_projection_plans (plan_id,thread_id,run_id,node_id,kind,status,payload_json) VALUES (?,?,?,'todo-node','todo_list',?,?)",
      ).run(
        id,
        subject,
        runId,
        status,
        JSON.stringify({
          id,
          threadId: subject,
          runId,
          nodeId: "todo-node",
          kind: "todo_list",
          status,
          steps: [{ id: "step", text: "Check retention", status: "completed" }],
        }),
      );
    }
    db.exec("COMMIT");
    const cohortResponse = await fetch(
      origin + "/api/orchestration/threads/" + subject + "/bounded",
      {
        headers: { cookie, "x-t3-orchestration-protocol": "2" },
      },
    );
    NodeAssert.equal(
      cohortResponse.status,
      200,
      (await cohortResponse.clone().text()) +
        "\n" +
        logs().slice(logs().lastIndexOf("environment api operation failed")),
    );
    const snapshot = (await cohortResponse.json()).projection;
    const cohort = {
      runs: snapshot.runs.map((row) => row.id),
      messages: snapshot.messages.map((row) => row.id),
      controls: snapshot.runtimeRequests.map((row) => row.id),
      plans: snapshot.plans.map((row) => [row.id, row.detailInTurnItem, row.markdown]),
      handoffs: snapshot.contextHandoffs.map((row) => [
        row.id,
        row.detailInTurnItem,
        row.summaryText,
      ]),
      timeline: snapshot.visibleTurnItems.map((row) => row.sourceItemId),
    };
    NodeAssert.deepEqual(cohort.runs, [active, latest]);
    NodeAssert.deepEqual(cohort.controls, []);
    NodeAssert.deepEqual(cohort.plans, [
      ["visible-plan", true, ""],
      ["latest-todo", undefined, undefined],
    ]);
    NodeAssert.deepEqual(cohort.handoffs, [
      ["visible-handoff", true, ""],
      ["ready-handoff", undefined, ""],
    ]);
    NodeAssert.ok(cohort.messages.includes("latest-hidden"), JSON.stringify(cohort));
    NodeAssert.ok(cohort.messages.includes("active-hidden"), JSON.stringify(cohort));
    NodeAssert.equal(cohort.timeline.length, 12, JSON.stringify(cohort));
    db.exec("BEGIN");
    db.prepare(
      "INSERT INTO orchestration_v2_projection_runtime_requests (runtime_request_id,thread_id,node_id,kind,status,created_at,payload_json) VALUES ('pending-card',?,'card-node','command','pending',?,?)",
    ).run(
      subject,
      at,
      JSON.stringify({
        id: "pending-card",
        nodeId: "card-node",
        providerTurnId: null,
        nativeRequestRef: null,
        kind: "command",
        status: "pending",
        responseCapability: { type: "live", providerSessionId: "active" },
        createdAt: at,
        resolvedAt: null,
      }),
    );
    persistTool.run(
      "pending-card-row",
      subject,
      null,
      5,
      "approval_request",
      at,
      JSON.stringify({
        ...baseItem,
        id: "pending-card-row",
        threadId: subject,
        nodeId: "card-node",
        ordinal: 5,
        type: "approval_request",
        status: "waiting",
        requestId: "pending-card",
        requestKind: "command",
        reason: "r".repeat(420000),
      }),
    );
    db.prepare(
      "UPDATE orchestration_v2_projection_turn_items SET node_id='card-node',status='waiting' WHERE turn_item_id='pending-card-row'",
    ).run();
    db.exec("COMMIT");
    const reserveResponse = await fetch(
      origin + "/api/orchestration/threads/" + subject + "/bounded",
      {
        headers: { cookie, "x-t3-orchestration-protocol": "2" },
      },
    );
    NodeAssert.equal(reserveResponse.status, 200, await reserveResponse.clone().text());
    const reserved = (await reserveResponse.json()).projection;
    cohort.withPendingCard = {
      controls: reserved.runtimeRequests.map((row) => row.id),
      timeline: reserved.visibleTurnItems.map((row) => row.sourceItemId),
      dependencies: reserved.turnItems
        .filter((row) => row.type === "approval_request")
        .map((row) => [row.id, row.reason.length]),
    };
    NodeAssert.deepEqual(cohort.withPendingCard.controls, ["pending-card"]);
    NodeAssert.deepEqual(cohort.withPendingCard.dependencies, [["pending-card-row", 420000]]);
    NodeAssert.ok(
      cohort.withPendingCard.timeline.length < cohort.timeline.length,
      JSON.stringify(cohort.withPendingCard),
    );
    saveMessage(
      "latest-without-item",
      latest,
      "assistant",
      "Completed latest run message without timeline item",
    );
    const withoutItemResponse = await fetch(
      origin + "/api/orchestration/threads/" + subject + "/bounded",
      {
        headers: { cookie, "x-t3-orchestration-protocol": "2" },
      },
    );
    NodeAssert.equal(withoutItemResponse.status, 200);
    const withoutItem = (await withoutItemResponse.json()).projection.messages.some(
      (row) => row.id === "latest-without-item",
    );
    NodeAssert.equal(withoutItem, kind === "rust");
    console.log(
      kind +
        " bounded latest-run message with no timeline item: " +
        (withoutItem ? "included" : "omitted"),
    );
    for (const [offset, id, status, startedAt] of [
      [1, "queued-prompt", "queued", null],
      [2, "discarded-prompt", "cancelled", null],
      [3, "started-cancelled-prompt", "cancelled", at],
    ]) {
      const runId = id + "-run";
      const ordinal = 3 + offset;
      persistRun.run(
        runId,
        subject,
        ordinal,
        at,
        JSON.stringify({
          id: runId,
          threadId: subject,
          ordinal,
          providerInstanceId: "codex",
          modelSelection: thread.modelSelection,
          userMessageId: id,
          providerThreadId: null,
          rootNodeId: null,
          activeAttemptId: null,
          status,
          startedAt,
          requestedAt: at,
          completedAt: status === "cancelled" ? at : null,
          checkpointId: null,
          contextHandoffId: null,
        }),
      );
      db.prepare("UPDATE orchestration_v2_projection_runs SET status=? WHERE run_id=?").run(
        status,
        runId,
      );
      saveMessage(id, runId, "user", id);
      persistTool.run(
        id,
        subject,
        runId,
        122 + offset,
        "user_message",
        at,
        JSON.stringify({
          ...item(1),
          id,
          threadId: subject,
          runId,
          ordinal: 122 + offset,
          messageId: id,
          text: id,
          inputIntent: "queued_turn",
        }),
      );
    }
    const visibilityProjection = await rpc("9", "orchestration.getThreadProjection", {
      threadId: subject,
    });
    const visibility = visibilityProjection.visibleTurnItems
      .map((row) => row.sourceItemId)
      .filter((id) =>
        ["queued-prompt", "discarded-prompt", "started-cancelled-prompt"].includes(id),
      );
    NodeAssert.deepEqual(visibility, ["started-cancelled-prompt"]);
    db.prepare(
      "UPDATE orchestration_v2_projection_threads SET payload_json = json_set(payload_json,'$.forkedFrom.runId',?) WHERE thread_id=?",
    ).run(runId, forkId);
    const deleteFrames = NodeEvents.on(socket, "message", { signal: AbortSignal.timeout(10000) });
    const deletedAt = "2026-12-05T01:03:03.000Z";
    db.exec("BEGIN");
    db.prepare(
      "UPDATE orchestration_v2_projection_threads SET deleted_at=? WHERE thread_id='fixture-thread'",
    ).run(deletedAt);
    event.run(
      "fixture-deleted",
      10 + rich.length,
      "thread.deleted",
      at,
      JSON.stringify({ ...thread, deletedAt }),
    );
    db.exec("COMMIT");
    socket.send(
      JSON.stringify({
        _tag: "Request",
        id: "2",
        tag: "orchestration.subscribeThread",
        headers: [],
        payload: {
          threadId: thread.id,
          afterSequence: Number(afterSequence),
          requestCompletionMarker: true,
        },
      }),
    );
    const deletion = [];
    for await (const [message] of deleteFrames) {
      const frame = JSON.parse(message.data);
      if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
      if (frame.requestId !== "2") continue;
      NodeAssert.equal(frame._tag, "Chunk", JSON.stringify(frame));
      for (const item of frame.values) deletion.push(item.event?.type ?? item.kind);
      if (deletion.includes("synchronized")) break;
      socket.send(JSON.stringify({ _tag: "Ack", requestId: "2" }));
    }
    NodeAssert.deepEqual(deletion, ["thread.deleted", "synchronized"]);
    return {
      deletion,
      cohort,
      inheritance,
      socketRecent,
      counts,
      visibility,
      toolDetail,
      richEvents,
      recent,
      detached: detached.items.map((row) => row.sourceItemId),
      previous: old.items.map((row) => row.sourceItemId),
      nearby: nearby.items.map((row) => row.sourceItemId),
      events,
    };
  } finally {
    cleanup(base);
  }
}

async function runLegacy(kind) {
  const base = NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "t3-history-legacy-"));
  try {
    const userdata = NodePath.join(base, "userdata");
    NodeFS.mkdirSync(userdata);
    const legacy = NodePath.join(userdata, "state.sqlite");
    NodeChildProcess.execFileSync(rust, ["__migrate-database", legacy, "54", "migrate"]);
    {
      using db = new NodeSqlite.DatabaseSync(legacy);
      db.prepare(`INSERT INTO projection_projects
        (project_id,title,workspace_root,scripts_json,created_at,updated_at)
        VALUES ('legacy-project','Legacy project',?,'[]',?,?)`).run(base, at, at);
      db.prepare(`INSERT INTO projection_threads
        (thread_id,project_id,title,branch,created_at,updated_at)
        VALUES ('legacy-thread','legacy-project','Legacy thread','main',?,?)`).run(at, at);
      db.prepare(
        "UPDATE projection_threads SET model_selection_json=? WHERE thread_id='legacy-thread'",
      ).run(JSON.stringify({ instanceId: "codex", model: "legacy-model" }));
      const attachment = {
        type: "file",
        id: "legacy-file",
        name: "notes.txt",
        mimeType: "text/plain",
        sizeBytes: 12,
      };
      const insert = db.prepare(`INSERT INTO projection_thread_messages
        (message_id,thread_id,role,text,is_streaming,created_at,updated_at,attachments_json,context_json)
        VALUES (?,'legacy-thread',?,?,?,?,?,?,?)`);
      for (const [id, role, streaming] of [
        ["01", "user", 0],
        ["02", "assistant", 0],
        ["03", "system", 0],
        ["04", "user", 0],
        ["05", "assistant", 1],
      ]) {
        insert.run(
          "legacy-" + id,
          role,
          "message " + id,
          streaming,
          at,
          at,
          id === "01" ? JSON.stringify([attachment]) : null,
          id === "01" ? JSON.stringify({ version: 1, records: [] }) : null,
        );
      }
      db.prepare(`INSERT INTO projection_threads
          (thread_id,project_id,title,created_at,updated_at)
          VALUES ('legacy-broken','legacy-project','Broken transcript',?,?)`).run(at, at);
      const broken = db.prepare(`INSERT INTO projection_thread_messages
          (message_id,thread_id,role,text,is_streaming,created_at,updated_at)
          VALUES (?,'legacy-broken',?,?,0,?,?)`);
      broken.run("broken-01", "assistant", "roll back this message", at, at);
      broken.run("broken-02", "assistant", "fail on this message", at, at);
      broken.run("broken-03", "user", "valid shell preview", at, at);
      db.exec(`CREATE TRIGGER fail_legacy_transcript BEFORE INSERT ON orchestration_events
          WHEN NEW.event_id='migration:v1:message:broken-02'
          BEGIN SELECT RAISE(ABORT, 'fixture transcript failure'); END`);
      NodeAssert.equal(
        db.prepare("SELECT max(migration_id) AS id FROM effect_sql_migrations").get().id,
        54,
      );
    }

    const sourceBefore = NodeFS.readFileSync(legacy);
    const read = async (pending) => {
      await using server = await startServer(kind, base);
      const { connect, get } = server;
      const socket = await connect();
      await assertLifecycle(socket, kind, pending);
      using db = new NodeSqlite.DatabaseSync(NodePath.join(userdata, "statev2.sqlite"), {
        readOnly: true,
      });
      const migration =
        db.prepare(`SELECT transcript_imported_at AS at, imported_message_count AS count, last_error AS error
          FROM orchestration_v2_legacy_imports WHERE thread_id=?`);
      const healthy = migration.get("legacy-thread");
      NodeAssert.ok(healthy.at, "unopened transcript was hydrated");
      NodeAssert.equal(healthy.count, 4);
      NodeAssert.equal(healthy.error, null);
      NodeAssert.deepEqual(
        { ...migration.get("legacy-broken") },
        {
          at: null,
          count: 1,
          error: "Transcript hydration failed; retry on next open.",
        },
      );
      NodeAssert.deepEqual(
        db
          .prepare(`SELECT message_id FROM orchestration_v2_projection_messages
            WHERE thread_id='legacy-broken' ORDER BY message_id`)
          .all()
          .map(({ message_id }) => message_id),
        ["broken-03"],
      );
      const frames = NodeEvents.on(socket, "message", { signal: AbortSignal.timeout(20_000) });
      socket.send(
        JSON.stringify({
          _tag: "Request",
          id: "legacy",
          tag: "orchestration.subscribeThread",
          headers: [],
          payload: { threadId: "legacy-thread", requestCompletionMarker: true },
        }),
      );
      let first;
      for await (const [message] of frames) {
        const frame = JSON.parse(message.data);
        if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
        if (frame.requestId !== "legacy") continue;
        NodeAssert.equal(frame._tag, "Chunk", JSON.stringify(frame));
        first ??= frame.values.find((item) => item.kind === "snapshot");
        if (frame.values.some((item) => item.kind === "synchronized")) break;
        socket.send(JSON.stringify({ _tag: "Ack", requestId: "legacy" }));
      }
      NodeAssert.ok(first, kind + " first legacy snapshot");
      const again = await get("", "legacy-thread");
      const project = ({ projection }) => ({
        title: projection.thread.title,
        branch: projection.thread.branch,
        origin: projection.thread.historyOrigin,
        model: projection.thread.modelSelection.model,
        attachments: projection.messages[0].attachments,
        context: projection.messages[0].context,
        messages: projection.messages.map(({ id, role, text, streaming }) => [
          id,
          role,
          text,
          streaming,
        ]),
        items: projection.visibleTurnItems.map(({ item }) => [
          item.id,
          item.ordinal,
          item.type,
          item.status,
        ]),
      });
      const result = project(first);
      NodeAssert.deepEqual(project(again), result);
      NodeAssert.equal(again.snapshotSequence, first.snapshotSequence);
      NodeAssert.equal(result.model, "legacy-model");
      NodeAssert.deepEqual(
        result.attachments.map(({ name }) => name),
        ["notes.txt"],
      );
      NodeAssert.deepEqual(result.context, { version: 1, records: [] });
      NodeAssert.deepEqual(result.messages, [
        ["legacy-01", "user", "message 01", false],
        ["legacy-02", "assistant", "message 02", false],
        ["legacy-04", "user", "message 04", false],
        ["legacy-05", "assistant", "message 05", false],
      ]);
      NodeAssert.deepEqual(result.items, [
        ["migration:v1:turn-item:legacy-01", 1, "user_message", "completed"],
        ["migration:v1:turn-item:legacy-02", 2, "assistant_message", "completed"],
        ["migration:v1:turn-item:legacy-04", 3, "user_message", "completed"],
        ["migration:v1:turn-item:legacy-05", 4, "assistant_message", "interrupted"],
      ]);
      const marker = db
        .prepare(`SELECT transcript_imported_at AS at, imported_message_count AS count
        FROM orchestration_v2_legacy_imports WHERE thread_id='legacy-thread'`)
        .get();
      NodeAssert.ok(marker.at);
      NodeAssert.equal(marker.count, 4);
      const events = db
        .prepare(`SELECT event_id FROM orchestration_events
        WHERE application_event_version=2 AND stream_id='legacy-thread' ORDER BY event_id`)
        .all()
        .map((row) => row.event_id);
      NodeAssert.equal(events.length, 10);
      const positions = db
        .prepare(`SELECT ordinal FROM orchestration_v2_turn_item_positions
        WHERE thread_id='legacy-thread' ORDER BY ordinal`)
        .all()
        .map((row) => row.ordinal);
      NodeAssert.deepEqual(positions, [1, 2, 3, 4]);
      return { result, sequence: first.snapshotSequence, events, importedAt: marker.at };
    };
    const first = await read(2);
    NodeAssert.deepEqual(await read(1), first, kind + " restart");
    NodeAssert.deepEqual(NodeFS.readFileSync(legacy), sourceBefore);
    using source = new NodeSqlite.DatabaseSync(legacy, { readOnly: true });
    NodeAssert.equal(
      source.prepare("SELECT max(migration_id) AS id FROM effect_sql_migrations").get().id,
      54,
    );
    NodeAssert.equal(
      source.prepare("SELECT count(*) AS count FROM projection_thread_messages").get().count,
      8,
    );
    console.log(
      kind +
        ": V1 lifecycle snapshot, unopened hydration, failure isolation, source preservation, and restart passed",
    );
    return { ...first.result, events: first.events };
  } finally {
    cleanup(base);
  }
}

async function runHydrationContention(kind) {
  const base = NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "t3-history-hydration-"));
  const thread = "large-legacy-thread";
  const total = 10_000;
  const messageId = (n) => "large-" + String(n).padStart(5, "0");
  const userdata = NodePath.join(base, "userdata");
  const legacy = NodePath.join(userdata, "state.sqlite");
  const v2 = NodePath.join(userdata, "statev2.sqlite");
  try {
    NodeFS.mkdirSync(userdata);
    NodeChildProcess.execFileSync(rust, ["__migrate-database", legacy, "54", "migrate"]);
    {
      using db = new NodeSqlite.DatabaseSync(legacy);
      db.prepare(`INSERT INTO projection_projects
        (project_id,title,workspace_root,scripts_json,created_at,updated_at)
        VALUES ('hydration-project','Hydration project',?,'[]',?,?)`).run(base, at, at);
      db.prepare(`INSERT INTO projection_threads
        (thread_id,project_id,title,created_at,updated_at)
        VALUES (?,'hydration-project','Large legacy thread',?,?)`).run(thread, at, at);
      const insert = db.prepare(`INSERT INTO projection_thread_messages
        (message_id,thread_id,role,text,is_streaming,created_at,updated_at)
        VALUES (?,?,?,?,0,?,?)`);
      db.exec("BEGIN");
      for (let i = 1; i <= total; i++) {
        insert.run(messageId(i), thread, i % 2 ? "user" : "assistant", "x".repeat(1024), at, at);
      }
      db.exec(`CREATE TRIGGER pause_transcript BEFORE INSERT ON orchestration_events
        WHEN NEW.event_id = 'migration:v1:message:large-09001'
        BEGIN SELECT RAISE(ABORT, 'interrupt hydration'); END;
        COMMIT`);
    }
    const source = NodeFS.readFileSync(legacy);
    const progress = (db) =>
      db
        .prepare(`SELECT transcript_imported_at AS completed,
        last_error AS error, imported_message_count AS published,
        (SELECT count(*) FROM orchestration_v2_projection_messages WHERE thread_id=?1) AS written
      FROM orchestration_v2_legacy_imports WHERE thread_id=?1`)
        .get(thread);
    const waitFor = async (db, server, predicate) => {
      const deadline = Date.now() + 600_000;
      for (;;) {
        const row = progress(db);
        if (predicate(row)) return row;
        NodeAssert.ok(
          Date.now() < deadline,
          "hydration progress timed out: " + JSON.stringify(row) + "\n" + server.logs(),
        );
        await NodeTimersPromises.setTimeout(50);
      }
    };
    // Rust publishes only the two previews until a transcript is complete. Node's counts
    // follow the rows written so far, so its pending values are recorded, not compared.
    const pending = (label, value) => {
      if (kind === "rust") NodeAssert.equal(value, 2, label);
      else console.log("node " + label + " while pending: " + value);
    };
    let interrupted;
    {
      await using server = await startServer(kind, base);
      using db = new NodeSqlite.DatabaseSync(v2, { timeout: 5_000 });
      const staged = await waitFor(db, server, (row) => row.written > 2 || row.error);
      NodeAssert.ok(staged.written > 2 && staged.written < total, JSON.stringify(staged));
      NodeAssert.equal(staged.completed, null);
      NodeAssert.equal(staged.error, null);
      pending("published count", staged.published);
      const writerStarted = performance.now();
      db.exec("BEGIN IMMEDIATE; CREATE TABLE pairing_probe (id INTEGER); COMMIT");
      console.log(
        `Independent SQLite writer committed in ${Math.round(performance.now() - writerStarted)} ms`,
      );
      const started = performance.now();
      const pairing = await new Promise((resolve, reject) => {
        const env = Object.fromEntries(
          Object.entries(process.env).filter(([key]) => !key.startsWith("T3CODE_")),
        );
        NodeChildProcess.execFile(
          kind === "rust" ? rust : process.execPath,
          [
            ...(kind === "rust" ? [] : [reference]),
            "pair",
            "--base-dir",
            base,
            "--scope",
            "orchestration:read",
          ],
          // The Node CLI spends seconds loading before it opens the database.
          { env, timeout: kind === "rust" ? 5_000 : 120_000, windowsHide: true },
          (error, stdout) => (error ? reject(error) : resolve(stdout)),
        );
      });
      NodeAssert.match(pairing, /^Token: /m);
      const afterPairing = progress(db);
      NodeAssert.equal(afterPairing.completed, null);
      NodeAssert.equal(afterPairing.error, null);
      console.log(
        `Pairing completed in ${Math.round(performance.now() - started)} ms with hydration pending`,
      );

      const socket = await server.connect();
      const frames = NodeEvents.on(socket, "message", { signal: AbortSignal.timeout(10_000) });
      socket.send(
        JSON.stringify({
          _tag: "Request",
          id: "shell",
          tag: "orchestration.subscribeShell",
          headers: [],
          payload: {},
        }),
      );
      for await (const [message] of frames) {
        const frame = JSON.parse(message.data);
        if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
        if (frame.requestId !== "shell") continue;
        NodeAssert.equal(frame._tag, "Chunk");
        const shell = frame.values.find(({ kind }) => kind === "snapshot")?.snapshot;
        pending("shell itemCount", shell?.threads.find(({ id }) => id === thread)?.itemCount);
        socket.send(JSON.stringify({ _tag: "Interrupt", requestId: "shell" }));
        break;
      }
      socket.send(
        JSON.stringify({
          _tag: "Request",
          id: "family",
          tag: "orchestration.getThreadFamily",
          headers: [],
          payload: { threadId: thread },
        }),
      );
      for await (const [message] of frames) {
        const frame = JSON.parse(message.data);
        if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
        if (frame.requestId !== "family") continue;
        NodeAssert.equal(frame._tag, "Exit", JSON.stringify(frame).slice(0, 2000));
        const member = frame.exit.value.threads.find(({ id }) => id === thread);
        pending("family itemCount", member?.itemCount);
        pending("family visibleItemCount", member?.visibleItemCount);
        break;
      }
      interrupted = await waitFor(db, server, (row) => row.error);
      NodeAssert.equal(interrupted.completed, null);
      NodeAssert.equal(interrupted.written, 9_002);
      pending("published count after the abort", interrupted.published);
      await assertLifecycle(socket, kind, 1);

      // The stdio bridge is how only Rust agents reach these tools.
      if (kind === "rust") {
        // Bind the real local MCP bridge to a fixture run without starting a provider.
        db.prepare(`INSERT INTO native_provider_jobs
          (run_id,thread_id,project_id,selection,mode,prompt,state)
          VALUES('hydration-mcp',?,'hydration-project',?,'full-access','Fixture','running')`).run(
          thread,
          JSON.stringify({ instanceId: "codex", model: "gpt-test" }),
        );
        const mcp = (name, args) =>
          JSON.stringify({
            jsonrpc: "2.0",
            id: name,
            method: "tools/call",
            params: { name, arguments: args },
          });
        const [list, read] = NodeChildProcess.execFileSync(
          rust,
          ["__agent-mcp", userdata, "hydration-mcp"],
          {
            encoding: "utf8",
            timeout: 30_000,
            windowsHide: true,
            input:
              [
                mcp("t3_thread_list", { projectId: "hydration-project" }),
                mcp("t3_thread_read", { threadId: thread }),
              ].join("\n") + "\n",
          },
        )
          .trim()
          .split("\n")
          .map(JSON.parse);
        NodeAssert.equal(
          list.result.structuredContent.threads.find(({ threadId }) => threadId === thread)
            ?.itemCount,
          2,
        );
        NodeAssert.equal(read.result.isError, true);
        NodeAssert.equal(read.result.structuredContent, undefined);
        db.exec("DELETE FROM native_provider_jobs WHERE run_id='hydration-mcp'");
        console.log("Pending shell and MCP list published only the two previews");
      }
    }
    NodeAssert.deepEqual(NodeFS.readFileSync(legacy), source);
    {
      using db = new NodeSqlite.DatabaseSync(v2);
      const persisted = progress(db);
      NodeAssert.equal(persisted.completed, null);
      NodeAssert.ok(persisted.written >= interrupted.written && persisted.written < total);
      db.exec("DROP TRIGGER pause_transcript");
    }
    {
      await using server = await startServer(kind, base);
      using db = new NodeSqlite.DatabaseSync(v2, { readOnly: true });
      const complete = await waitFor(db, server, (row) => row.completed);
      await assertLifecycle(await server.connect(), kind, 1);
      const snapshot = await server.get("", thread);
      NodeAssert.equal(snapshot.projection.messages.length, total);
      NodeAssert.equal(snapshot.projection.visibleTurnItems.length, total);
      NodeAssert.deepEqual(
        snapshot.projection.visibleTurnItems.map(({ item }) => item.messageId),
        Array.from({ length: total }, (_, index) => messageId(index + 1)),
      );
      NodeAssert.ok(complete.completed);
      NodeAssert.equal(complete.error, null);
      NodeAssert.equal(complete.published, total);
      NodeAssert.equal(complete.written, total);
      NodeAssert.equal(
        db
          .prepare(
            "SELECT count(*) AS n FROM orchestration_events WHERE stream_id=? AND application_event_version=2",
          )
          .get(thread).n,
        total * 2 + 2,
      );
    }
    NodeAssert.deepEqual(NodeFS.readFileSync(legacy), source);
    console.log(kind + " bounded hydration, pending shell count, pairing and restart passed");
  } finally {
    cleanup(base);
  }
}

// The web client's requests (`deferWork=1`) over turns whose work groups fold, so a page's rows
// are far fewer than the rows it covers.
async function runFolded(kind) {
  const base = NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "t3-history-folded-"));
  try {
    await using server = await startServer(kind, base);
    using db = new NodeSqlite.DatabaseSync(NodePath.join(base, "userdata/statev2.sqlite"));
    const threadId = "fixture-thread";
    const common = { threadId, createdAt: at, updatedAt: at };
    db.exec("BEGIN");
    db.prepare(
      "INSERT INTO projection_projects (project_id,title,workspace_root,scripts_json,created_at,updated_at) VALUES ('fixture-project','P',?,'[]',?,?)",
    ).run(base, at, at);
    db.prepare(
      "INSERT INTO orchestration_v2_projection_threads (thread_id,project_id,title,default_provider,provider_instance_id,runtime_mode,interaction_mode,created_at,updated_at,payload_json) VALUES (?,'fixture-project','T','codex','codex','full-access','default',?,?,?)",
    ).run(
      threadId,
      at,
      at,
      JSON.stringify({
        ...common,
        id: threadId,
        projectId: "fixture-project",
        title: "T",
        providerInstanceId: "codex",
        modelSelection: { instanceId: "codex", model: "gpt-test" },
        runtimeMode: "full-access",
        interactionMode: "default",
        branch: null,
        worktreePath: null,
        forkedFrom: null,
        activeProviderThreadId: null,
        lineage: { rootThreadId: threadId, parentThreadId: null, relationshipToParent: null },
        createdBy: "user",
        creationSource: "web",
        archivedAt: null,
        deletedAt: null,
      }),
    );
    const run = db.prepare(
      "INSERT INTO orchestration_v2_projection_runs (run_id,thread_id,ordinal,provider,provider_instance_id,status,requested_at,completed_at,payload_json) VALUES (?,?,?,'codex','codex','completed',?,?,?)",
    );
    const item = db.prepare(
      "INSERT INTO orchestration_v2_projection_turn_items (turn_item_id,thread_id,run_id,node_id,ordinal,type,status,updated_at,payload_json) VALUES (?,?,?,?,?,?,'completed',?,?)",
    );
    let ordinal = 0;
    for (let turn = 1; turn <= 200; turn++) {
      const runId = "run-" + turn;
      const nodeId = "node-" + turn;
      run.run(
        runId,
        threadId,
        turn,
        at,
        at,
        JSON.stringify({
          id: runId,
          threadId,
          ordinal: turn,
          providerInstanceId: "codex",
          modelSelection: { instanceId: "codex", model: "gpt-test" },
          providerThreadId: null,
          userMessageId: "user-" + turn,
          rootNodeId: nodeId,
          activeAttemptId: null,
          status: "completed",
          queueHeld: false,
          requestedAt: at,
          startedAt: at,
          completedAt: at,
          checkpointId: null,
          contextHandoffId: null,
        }),
      );
      const add = (id, type, extra) => {
        ordinal++;
        item.run(
          id,
          threadId,
          runId,
          nodeId,
          ordinal,
          type,
          at,
          JSON.stringify({
            ...common,
            id,
            runId,
            nodeId,
            providerThreadId: null,
            providerTurnId: null,
            nativeItemRef: null,
            parentItemId: null,
            ordinal,
            status: "completed",
            title: null,
            startedAt: at,
            completedAt: at,
            type,
            ...extra,
          }),
        );
      };
      const say = (id, intent) =>
        add(id, "user_message", {
          messageId: id.replace("u-", "user-"),
          text: id,
          inputIntent: intent,
          attachments: [],
          createdBy: "user",
          creationSource: "web",
        });
      const commands = (from, count) => {
        for (let index = from; index < from + count; index++)
          add(`c-${turn}-${index}`, "command_execution", {
            input: "ls",
            output: "file",
            exitCode: 0,
          });
      };
      say("u-" + turn, "turn_start");
      if (turn > 120 && turn <= 126) commands(1, 400);
      else if (turn === 131) {
        commands(1, 200);
        add("stop-" + turn, "run_interrupt_request", { message: "stop" });
        add("stopped-" + turn, "run_interrupt_result", { message: "stopped" });
      } else if (turn === 132) {
        commands(1, 300);
        say("steer-" + turn, "steer");
        commands(301, 100);
      } else commands(1, 3);
      add("a-" + turn, "assistant_message", {
        messageId: "assistant-" + turn,
        text: "Answer " + turn,
        streaming: false,
        createdBy: "agent",
        creationSource: "server",
      });
    }
    db.exec("COMMIT");

    const shape = (rows) =>
      rows.map((row) => [row.sourceItemId, row.visibility, row.item.deferredWork ?? null]);
    const anchor = (cursor) =>
      cursor && JSON.parse(Buffer.from(cursor, "base64url").toString()).si;
    const open = await server.get(
      "/bounded?deferWork=1&compactTurnItems=1&dedupeBodies=1&compactIds=1",
    );
    expand(open.projection, open.ids ?? []);
    const pages = [
      [shape(open.projection.visibleTurnItems), anchor(open.historyCursor), open.hasMoreHistory],
    ];
    const page = async (query) => {
      const body = await server.get("/history?" + query);
      pages.push([
        query.replace(/cursor=[^&]*/, "cursor=" + anchor(/cursor=([^&]*)/.exec(query)[1])),
        shape(body.items),
        anchor(body.nextCursor),
        body.detached ?? false,
      ]);
      return body;
    };
    for (let cursor = open.historyCursor; cursor;)
      cursor = (await page("cursor=" + cursor + "&deferWork=1")).nextCursor;
    const newest = encodeCursor("a-200", ordinal);
    for (const target of ["user-2", "c-123-200", "user-121", "c-131-5", "user-132"]) {
      const jumped = await page(
        `cursor=${newest}&throughEntryId=${target}&detach=1&deferWork=1`,
      );
      if (jumped.nextCursor) await page("cursor=" + jumped.nextCursor + "&deferWork=1");
    }
    NodeAssert.ok(
      pages.some((entry) => entry[3] === true),
      "no jump was detached",
    );
    return pages;
  } finally {
    cleanup(base);
  }
}

if (process.argv[2] === "hydration") {
  const only = process.argv[3];
  for (const kind of only ? [only] : ["node", "rust"]) await runHydrationContention(kind);
  process.exit(0);
}

const kinds = process.argv.length > 2 ? process.argv.slice(2) : ["node", "rust"];
NodeAssert.ok(
  kinds.every((kind) => kind === "node" || kind === "rust"),
  "Expected node and/or rust",
);
const results = [];
NodeFS.accessSync(rust);
for (const kind of kinds) {
  const legacy = await runLegacy(kind);
  results.push({ legacy, folded: await runFolded(kind), ...(await run(kind)) });
  console.log(
    `${kind}: authenticated bounded snapshots, history cursors, tool details, counts, deletion, and ${results.at(-1).richEvents.length} rich replay records passed`,
  );
}
if (results.length === 2) {
  for (const key of Object.keys(results[0])) {
    if (key === "richEvents") {
      NodeAssert.equal(results[1][key].length, results[0][key].length);
      for (const [index, event] of results[0][key].entries()) {
        NodeAssert.deepEqual(
          results[1][key][index],
          event,
          `Replay differs at ${index} ${event.type} ${event.payload.type ?? ""}`,
        );
      }
    } else {
      NodeAssert.deepEqual(results[1][key], results[0][key], key);
    }
  }
  console.log("Node/Rust history and replay comparison passed");
}
