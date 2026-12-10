import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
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
