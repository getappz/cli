import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeEvents from "node:events";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeReadline from "node:readline";
import * as NodeSqlite from "node:sqlite";

async function call(mcp, args, name = "t3_queue") {
  const request = {
    jsonrpc: "2.0",
    id: 1,
    method: "tools/call",
    params: { name, arguments: args },
  };
  let frame;
  if (mcp.command) {
    const result = NodeChildProcess.spawnSync(mcp.command, mcp.args, {
      input: JSON.stringify(request) + "\n",
      encoding: "utf8",
      timeout: 10_000,
    });
    if (result.error) throw result.error;
    if (result.status !== 0) return { denied: true };
    frame = JSON.parse(result.stdout);
  } else {
    const send = (body) =>
      fetch(mcp.url, {
        method: "POST",
        headers: {
          ...mcp.http_headers,
          "content-type": "application/json",
          accept: "application/json, text/event-stream",
          ...(mcp.session ? { "mcp-session-id": mcp.session } : {}),
        },
        body: JSON.stringify(body),
        signal: AbortSignal.timeout(10_000),
      });
    if (!mcp.session) {
      const init = await send({
        jsonrpc: "2.0",
        id: 0,
        method: "initialize",
        params: {
          protocolVersion: "2025-06-18",
          capabilities: {},
          clientInfo: { name: "queue-fixture", version: "1" },
        },
      });
      mcp.session = init.headers.get("mcp-session-id");
      await init.body.cancel();
      NodeAssert.equal(init.status, 200);
      NodeAssert.ok(mcp.session);
      const initialized = await send({ jsonrpc: "2.0", method: "notifications/initialized" });
      await initialized.body?.cancel();
      NodeAssert.equal(initialized.status, 202);
    }
    const response = await send(request);
    const body = await response.text();
    if (response.status === 401 || response.status === 403) return { denied: true };
    NodeAssert.equal(response.status, 200, body);
    frame = JSON.parse(
      response.headers.get("content-type").startsWith("text/event-stream")
        ? body
            .split("\n")
            .find((line) => line.startsWith("data: "))
            .slice(6)
        : body,
    );
  }
  if (frame.error || frame.result?.isError)
    return { denied: true, detail: frame.error ?? frame.result };
  return frame.result?.structuredContent ?? JSON.parse(frame.result.content[0].text);
}

export async function checkQueueSteering({ build, cli, cwd, gate, home, status, trace, waitFor }) {
  const requests = () =>
    NodeFS.existsSync(trace)
      ? NodeFS.readFileSync(trace, "utf8").trim().split("\n").filter(Boolean).map(JSON.parse)
      : [];
  const start = async (prompt) => {
    const run = cli(
      "thread",
      "start",
      cwd,
      prompt,
      "--provider",
      "codex",
      "--model",
      "gpt-5.6-luna",
    );
    const frame = await waitFor(
      () => requests().find((event) => event.prompt?.endsWith(prompt)),
      prompt,
    );
    NodeAssert.ok(frame.mcp, "Fake provider did not receive a thread MCP configuration");
    await waitFor(() => status(run.runId) === "running", "Active run did not start");
    return { ...run, ...frame };
  };
  const caller = await start("queue fixture caller");
  const target = await start("queue fixture target");
  const first = cli("thread", "send", target.threadId, "original queued text");
  const second = cli("thread", "send", target.threadId, "other queued text");
  const args = { threadId: target.threadId, queuedRunId: first.runId };
  const queue = (action, extra) => call(caller.mcp, { action, ...args, ...extra });
  const changed = (reply) => NodeAssert.ok(reply.sequence > 0, JSON.stringify(reply));
  const denied = (reply) => NodeAssert.equal(reply.denied, true, JSON.stringify(reply));
  const db = new NodeSqlite.DatabaseSync(NodePath.join(home, "userdata", "statev2.sqlite"));
  try {
    db.exec("PRAGMA busy_timeout=5000");
    const setMode = (runtime, interaction, thread) =>
      db
        .prepare(
          `UPDATE orchestration_v2_projection_threads SET runtime_mode=?,interaction_mode=?,
        payload_json=json_set(payload_json,'$.runtimeMode',?,'$.interactionMode',?) WHERE thread_id=?`,
        )
        .run(runtime, interaction, runtime, interaction, thread);
    setMode("full-access", "default", target.threadId);
    denied(await queue("edit", { text: "forbidden runtime mode" }));
    setMode("approval-required", "plan", caller.threadId);
    setMode("approval-required", "default", target.threadId);
    denied(await queue("edit", { text: "forbidden interaction mode" }));
    setMode("approval-required", "default", caller.threadId);
    const setLink = (thread, origin) =>
      db
        .prepare(
          `UPDATE orchestration_v2_projection_threads SET payload_json=
        CASE WHEN ?1 IS NULL THEN json_remove(payload_json,'$.linkOrigin')
             ELSE json_set(payload_json,'$.linkOrigin',json(?1)) END WHERE thread_id=?2`,
        )
        .run(origin && JSON.stringify(origin), thread);
    const link = {
      sessionId: "fixture-link",
      label: "Local fixture link",
      access: "approval-required",
    };
    setLink(caller.threadId, link);
    denied(await queue("edit", { text: "forbidden link scope" }));
    NodeAssert.equal((await queue("read")).text, "original queued text");
    setLink(target.threadId, link);
    changed(await queue("edit", { text: "edited within the same link" }));
    setLink(caller.threadId, null);
    setLink(target.threadId, null);

    changed(await queue("edit", { text: "promoted fixture text" }));
    changed(await queue("reorder", { beforeRunId: null }));
    NodeAssert.deepEqual(
      (await queue("list")).items.map(({ queuedRunId }) => queuedRunId),
      [second.runId, first.runId],
    );
    denied(await queue("promote_to_steer", { targetRunId: caller.runId }));
    NodeAssert.equal(status(first.runId), "queued");
    changed(await queue("promote_to_steer", { targetRunId: target.runId }));
    const steer = await waitFor(
      () =>
        requests().find(
          (event) => event.method === "turn/steer" && event.text.endsWith("promoted fixture text"),
        ),
      "Queued message never reached Codex turn/steer",
    );
    NodeAssert.equal(steer.expectedTurnId, target.turnId);
    await waitFor(
      () => status(first.runId) === "cancelled",
      "Promoted queue entry was not consumed",
    );
    NodeAssert.deepEqual(
      (await queue("list")).items.map(({ queuedRunId }) => queuedRunId),
      [second.runId],
    );
    const projected = db
      .prepare(`SELECT run_id, json_extract(payload_json,'$.inputIntent') AS intent
      FROM orchestration_v2_projection_turn_items WHERE run_id=? AND type='user_message'
      AND json_extract(payload_json,'$.text')=?`)
      .get(target.runId, "promoted fixture text");
    NodeAssert.equal(projected?.intent, "promoted_queued_to_steer");

    changed(await queue("cancel", { queuedRunId: second.runId }));
    // Steering would join the current session instead of starting the fresh one the sender asked for.
    const isolated = await call(
      caller.mcp,
      { threadId: target.threadId, message: "fresh queued text", freshContext: true },
      "t3_thread_send",
    );
    NodeAssert.ok(isolated.runId, JSON.stringify(isolated));
    denied(
      await queue("promote_to_steer", { queuedRunId: isolated.runId, targetRunId: target.runId }),
    );
    NodeAssert.equal(status(isolated.runId), "queued");
    changed(await queue("cancel", { queuedRunId: isolated.runId }));
    if (build) {
      const rejected = cli("thread", "send", target.threadId, "reject promotion");
      changed(
        await queue("promote_to_steer", { queuedRunId: rejected.runId, targetRunId: target.runId }),
      );
      await waitFor(
        () =>
          requests().some(
            ({ method, text }) => method === "turn/steer" && text.endsWith("reject promotion"),
          ),
        "Rejected steer did not reach Codex",
      );
      await waitFor(
        () =>
          !db
            .prepare("SELECT 1 FROM native_queued_steers WHERE queued_run_id=?")
            .get(rejected.runId),
        "Provider rejection did not release the queued message",
      );
      NodeAssert.equal(status(rejected.runId), "queued");
      changed(await queue("cancel", { queuedRunId: rejected.runId }));
    }
    const remaining = cli("thread", "send", target.threadId, "preserve after inactive caller");
    const interrupt = (extra) =>
      call(caller.mcp, { threadId: target.threadId, ...extra }, "t3_thread_interrupt");
    NodeAssert.deepEqual(await interrupt({ runId: first.runId }), {
      threadId: target.threadId,
      runId: first.runId,
      status: "cancelled",
    });
    // `stop` ignores runId and holds the queue, so `remaining` never starts.
    NodeAssert.deepEqual(
      await interrupt({ stop: true, runId: caller.runId, clientRequestId: "stop-target" }),
      { threadId: target.threadId, runId: target.runId, status: "interrupt_requested" },
    );
    await waitFor(() => status(target.runId) === "interrupted", "Stop did not interrupt the turn");
    NodeAssert.deepEqual(await interrupt({}), {
      threadId: target.threadId,
      runId: null,
      status: "no_active_run",
    });
    NodeFS.writeFileSync(gate, "");
    await waitFor(() => status(caller.runId) === "completed", "Calling run did not finish");
    denied(await queue("cancel", { queuedRunId: remaining.runId }));
    NodeAssert.equal(status(remaining.runId), "queued");
    NodeAssert.equal(
      requests().filter(({ method }) => method === "turn/steer").length,
      build ? 2 : 1,
    );
    NodeAssert.equal(requests().filter(({ method }) => method === "turn/start").length, 2);
    console.log(
      "Queue steering, delivery, consumption, modes, link scope and inactive caller passed",
    );
  } finally {
    db.close();
  }
}

// A stdio bridge's upload URL lasts only as long as the bridge, so it stays open until the bytes land.
async function uploadAs(mcp, origin, upload, bytes) {
  const name = "t3_attachment_prepare_upload";
  const post = async (issued) => {
    NodeAssert.ok(issued.attachmentId, JSON.stringify(issued));
    const transfer = await fetch(origin + issued.relativeUrl, {
      method: "POST",
      body: bytes,
      signal: AbortSignal.timeout(10_000),
    });
    NodeAssert.equal(transfer.status, 204, await transfer.text());
    return issued.attachmentId;
  };
  if (!mcp.command) return post(await call(mcp, { upload }, name));
  const bridge = NodeChildProcess.spawn(mcp.command, mcp.args, {
    stdio: ["pipe", "pipe", "inherit"],
    windowsHide: true,
  });
  try {
    const lines = NodeReadline.createInterface({ input: bridge.stdout });
    const reply = NodeEvents.once(lines, "line", { signal: AbortSignal.timeout(10_000) });
    const request = { name, arguments: { upload } };
    bridge.stdin.write(
      JSON.stringify({ jsonrpc: "2.0", id: 1, method: "tools/call", params: request }) + "\n",
    );
    const [line] = await reply;
    return await post(JSON.parse(line).result.structuredContent);
  } finally {
    bridge.stdin.end();
  }
}

export async function checkQueuePromotion(context) {
  const { build, cli, cwd, gate, home, origin, rpc, status, trace, waitFor } = context;
  const requests = (method) =>
    NodeFS.readFileSync(trace, "utf8")
      .trim()
      .split("\n")
      .map(JSON.parse)
      .filter((event) => event.method === method);
  const turnStart = (text) =>
    waitFor(
      () => requests("turn/start").find((event) => event.prompt?.endsWith(text)),
      `No turn started for ${text}`,
    );
  const steer = (text) =>
    waitFor(
      () => requests("turn/steer").find((event) => event.text?.includes(text)),
      `No steer carried ${text}`,
    );
  const release = (name) => NodeFS.writeFileSync(`${gate}.${name}`, "");
  const start = (prompt) =>
    cli("thread", "start", cwd, prompt, "--provider", "codex", "--model", "gpt-5.6-luna");
  const running = async (prompt) => {
    const run = start(prompt);
    const frame = await turnStart(prompt);
    await waitFor(() => status(run.runId) === "running", `${prompt} did not start`);
    return { ...run, ...frame };
  };
  const send = (target, text) => cli("thread", "send", target.threadId, text);
  NodeFS.rmSync(gate, { force: true });
  const caller = await running("[finish:caller] promotion caller");
  const queue = (target, action, extra) =>
    call(caller.mcp, { action, threadId: target.threadId, ...extra });
  const promote = (target, queued) =>
    queue(target, "promote_to_steer", { queuedRunId: queued.runId, targetRunId: target.runId });
  const order = async (target) =>
    (await queue(target, "list")).items.map(({ queuedRunId }) => queuedRunId);
  let command = 0;
  const dispatch = async (payload) => {
    const exit = await rpc("orchestration.dispatchCommand", {
      commandId: `promotion-${(command += 1)}`,
      ...payload,
    });
    NodeAssert.equal(exit._tag, "Success", JSON.stringify(exit));
  };
  // A signed-in person is not held to the caller's limit.
  const personPromotes = (target, queued) =>
    dispatch({
      type: "queued-message.promote-to-steer",
      threadId: target.threadId,
      queuedRunId: queued.runId,
      targetRunId: target.runId,
    });
  const changed = (reply) => NodeAssert.ok(reply.sequence > 0, JSON.stringify(reply));
  const denied = (reply) => NodeAssert.equal(reply.denied, true, JSON.stringify(reply));
  const db = new NodeSqlite.DatabaseSync(NodePath.join(home, "userdata", "statev2.sqlite"), {
    readOnly: true,
  });
  try {
    db.exec("PRAGMA busy_timeout=5000");
    const field = (table, key, id, path) =>
      db
        .prepare(
          `SELECT json_extract(payload_json,'${path}') AS value FROM ${table} WHERE ${key}=?`,
        )
        .get(id)?.value ?? null;
    const parkedOn = (run) =>
      field("orchestration_v2_projection_runs", "run_id", run.runId, "$.steerWhenReadyRunId");

    // A turn that is not running yet takes promoted messages once it is, in queue order.
    const parkedTarget = start("[start:parked] parked target");
    await turnStart("parked target");
    const one = send(parkedTarget, "parked one");
    const two = send(parkedTarget, "parked two");
    const three = send(parkedTarget, "parked three");
    changed(
      await queue(parkedTarget, "reorder", { queuedRunId: two.runId, beforeRunId: one.runId }),
    );
    denied(await promote(parkedTarget, one));
    await personPromotes(parkedTarget, one);
    await personPromotes(parkedTarget, two);
    await personPromotes(parkedTarget, three);
    NodeAssert.equal(status(one.runId), "queued");
    NodeAssert.equal(parkedOn(one), parkedTarget.runId);
    // A restricted agent's rewrite takes the message back off the turn.
    changed(
      await queue(parkedTarget, "edit", { queuedRunId: three.runId, text: "rewritten three" }),
    );
    NodeAssert.equal(parkedOn(three), null);
    release("parked");
    await waitFor(
      () => status(one.runId) === "cancelled" && status(two.runId) === "cancelled",
      "Parked messages were not delivered",
    );
    await steer("parked one");
    NodeAssert.deepEqual(
      requests("turn/steer")
        .map(({ text }) => text)
        .filter((text) => text.includes("parked ") || text.includes("rewritten"))
        .map((text) => text.slice(text.lastIndexOf("parked "))),
      ["parked two", "parked one"],
    );
    NodeAssert.deepEqual(await order(parkedTarget), [three.runId]);
    changed(await queue(parkedTarget, "cancel", { queuedRunId: three.runId }));
    console.log("Parked promotion, queue order and restricted rewrite passed");

    // A restarting turn takes the message after its replacement starts.
    const restarting = await running("[interrupt:restart] restart target");
    const joins = send(restarting, "joins after restart");
    await dispatch({
      type: "message.dispatch",
      threadId: restarting.threadId,
      messageId: "promotion-restart",
      text: "restart instruction",
      attachments: [],
      dispatchMode: { type: "restart_active", targetRunId: restarting.runId },
      createdBy: "user",
      creationSource: "web",
    });
    await waitFor(() => requests("turn/interrupt").length > 0, "Restart did not interrupt");
    denied(await promote(restarting, joins));
    await personPromotes(restarting, joins);
    NodeAssert.equal(status(joins.runId), "queued");
    NodeAssert.equal(parkedOn(joins), restarting.runId);
    release("restart");
    await turnStart("restart instruction");
    await steer("joins after restart");
    await waitFor(() => status(joins.runId) === "cancelled", "Restarted turn did not take it");
    console.log("Promotion into a restarting turn passed");

    // A queued attachment and model pick go with the message.
    const rich = await running("[finish:rich] attachment target");
    const bytes = "queued attachment bytes\n";
    const upload = {
      type: "file",
      name: "notes.txt",
      mimeType: "text/plain",
      sizeBytes: Buffer.byteLength(bytes),
    };
    const attachmentId = await uploadAs(caller.mcp, origin, upload, bytes);
    await dispatch({
      type: "message.dispatch",
      threadId: rich.threadId,
      messageId: "promotion-attachment",
      text: "queued with attachment",
      attachments: [{ ...upload, id: attachmentId }],
      modelSelection: { instanceId: "codex", model: "gpt-5.6-sol" },
      dispatchMode: { type: "queue_after_active" },
      createdBy: "user",
      creationSource: "web",
    });
    const [attached] = await order(rich);
    changed(await promote(rich, { runId: attached }));
    const delivered = await steer("queued with attachment");
    NodeAssert.match(JSON.stringify(delivered.input), /notes\.txt|-txt/);
    await waitFor(() => status(attached) === "cancelled", "Attachment promotion was not consumed");
    NodeAssert.equal(
      field(
        "orchestration_v2_projection_threads",
        "thread_id",
        rich.threadId,
        "$.modelSelection.model",
      ),
      "gpt-5.6-sol",
    );
    release("rich");
    console.log("Attachment and model pick promotion passed");

    // A command is never steered; promoting one only moves it first.
    const commands = await running("[finish:commands] command target");
    const plain = send(commands, "plain waiting");
    const slash = send(commands, "/status please");
    changed(await promote(commands, slash));
    NodeAssert.deepEqual(await order(commands), [slash.runId, plain.runId]);
    denied(await promote(commands, slash));
    changed(await queue(commands, "cancel", { queuedRunId: slash.runId }));
    changed(await queue(commands, "cancel", { queuedRunId: plain.runId }));
    release("commands");
    console.log("Command promotion passed");

    // Rust caps concurrent turns; finished targets keep this one from waiting out the load gate.
    // A compacting turn takes no input, so promoting skips the compaction.
    const compaction = start("[finish:history] compaction target");
    release("history");
    await waitFor(() => status(compaction.runId) === "completed", "History turn did not finish");
    const compact = send(compaction, "/compact");
    await waitFor(
      () => ["starting", "running"].includes(status(compact.runId)),
      "Compaction did not start",
    );
    const waiting = send(compaction, "queued first");
    const past = send(compaction, "past compaction");
    changed(await promote({ ...compaction, runId: compact.runId }, past));
    await turnStart("past compaction");
    await waitFor(() => status(compact.runId) === "interrupted", "Compaction was not stopped");
    NodeAssert.equal(status(waiting.runId), "queued");
    const skipped = db
      .prepare(
        `SELECT json_extract(payload_json,'$.message') AS message
           FROM orchestration_v2_projection_turn_items
          WHERE run_id=? AND type='run_interrupt_request'`,
      )
      .get(compact.runId);
    NodeAssert.equal(skipped?.message, "Skipped compaction to send a queued message");
    changed(await queue(compaction, "cancel", { queuedRunId: waiting.runId }));
    console.log("Compaction skip passed");

    // A declined steer is not lost: the message runs as its own turn, once, after this one.
    const declining = await running("[finish:declined] declining target");
    const rejected = send(declining, "also reject promotion");
    send(declining, "[finish:later] after the declined one");
    changed(await promote(declining, rejected));
    await steer("also reject promotion");
    const before = requests("turn/start").length;
    release("later");
    release("declined");
    const recovered = () =>
      requests("turn/start")
        .slice(before)
        .map(({ prompt }) =>
          ["also reject promotion", "after the declined one"].find((text) => prompt.endsWith(text)),
        )
        .filter(Boolean);
    await waitFor(() => recovered().length >= 2 && recovered(), "Declined message did not run");
    // Node can start the later message before it re-queues the declined one.
    NodeAssert.deepEqual(
      build ? recovered() : recovered().toSorted(),
      build
        ? ["also reject promotion", "after the declined one"]
        : ["after the declined one", "also reject promotion"],
    );
    console.log("Declined promotion recovery passed");
    release("caller");
  } finally {
    db.close();
  }
}
