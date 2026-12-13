// Paired Node/Rust cases for `delegate_task` with a linked environment as its target: the task runs
// as a thread there, its result wakes the parent here, and a cancel or Stop here reaches it. The
// linked environment is Node, or the Rust binary with PEER=rust. Needs git and rustc.
//
//   node rust/app/tests/linked_delegation_parity.mjs <Rust binary> [node|rust]
import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeFSP from "node:fs/promises";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import * as NodeTest from "node:test";

import { withParent } from "./fixtures/paired_parent.mjs";
import { buildFixtureCodex, waitFor, withServer } from "./fixtures/paired_server.mjs";

const [binary, selected] = process.argv.slice(2);
NodeAssert.ok(binary, "Usage: node linked_delegation_parity.mjs <Rust binary> [node|rust]");
const scratch = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-linked-delegation-"));
const codex = await buildFixtureCodex(scratch);
const outcomes = new Map();

/** Settings for a server whose workspace is a checkout of the same repository as its peer's. */
const settings = (home) => {
  const workspace = NodePath.join(home, "workspace");
  const git = (...args) =>
    NodeChildProcess.execFileSync("git", args, { cwd: workspace, stdio: "ignore" });
  git("init", "--quiet", "--initial-branch=main");
  git("config", "user.email", "test@example.invalid");
  git("config", "user.name", "Test");
  git("config", "commit.gpgsign", "false");
  git("commit", "--quiet", "--allow-empty", "-m", "initial");
  git("remote", "add", "origin", "https://GitHub.com/Acme/Linked.git");
  return {
    linkedEnvironmentsEnabled: true,
    providerInstances: {
      codex: { driver: "codex", enabled: true, config: { binaryPath: codex } },
    },
  };
};

const bodyOf = (result) => {
  const text = result.content?.[0]?.text ?? "";
  return result.structuredContent ?? (text.startsWith("{") ? JSON.parse(text) : {});
};

async function cases({ agent, db, ui }, peer) {
  const seen = {};
  const linked = await ui("peerLinks.link", {
    url: peer.origin,
    pairingCode: peer.pairingCode(),
    access: "full-access",
  });
  NodeAssert.equal(linked._tag, "Success", JSON.stringify(linked));
  using there = new NodeSqlite.DatabaseSync(peer.database, { readOnly: true });
  there.exec("PRAGMA busy_timeout=5000");

  const row = (id) =>
    JSON.parse(
      db
        .prepare(
          "SELECT payload_json FROM orchestration_v2_projection_subagents WHERE subagent_id=?",
        )
        .get(id).payload_json,
    );
  const runsThere = (id) =>
    there
      .prepare(
        "SELECT status FROM orchestration_v2_projection_runs WHERE thread_id=? ORDER BY ordinal",
      )
      .all(row(id).remoteChild.threadId)
      .map(({ status }) => status);
  const woken = (id) =>
    db
      .prepare(
        `SELECT payload_json FROM orchestration_v2_projection_messages
          WHERE thread_id='parent' AND json_type(payload_json,'$.delegatedCompletion')='object'`,
      )
      .all()
      .some(({ payload_json }) =>
        JSON.parse(payload_json).delegatedCompletion.taskIds.includes(id),
      );
  const outcome = (result) => {
    if (result.rpcError) return "rejected";
    const body = bodyOf(result);
    if (result.isError)
      return body.code === undefined ? "rejected" : { code: body.code, message: body.message };
    if (body.workState === undefined) return { status: body.status };
    return {
      status: body.status,
      workState: body.workState,
      summary: body.summary,
      childThreadId: body.childThreadId,
      there: body.remoteChild?.environmentId === peer.environmentId,
      link: /^\[.*\]\(t3-thread:\/\/v2\/.+\/.+\)$/.test(body.link ?? ""),
      provider: body.providerInstanceId,
      model: body.model,
    };
  };
  const delegate = (args) =>
    agent.call("delegate_task", { target: { environmentId: peer.environmentId }, ...args });
  const taskId = (result) => {
    const id = bodyOf(result).taskId;
    NodeAssert.ok(id, JSON.stringify(result));
    return id;
  };

  seen.worktree = outcome(await delegate({ task: "x", isolation: "worktree" }));
  seen.unlinked = outcome(
    await agent.call("delegate_task", { task: "x", target: { environmentId: "elsewhere" } }),
  );

  seen.waited = outcome(
    await delegate({
      task: "Report back [answer]",
      title: "Waited",
      mode: "wait",
      timeoutMs: 45_000,
      clientRequestId: "waited",
    }),
  );

  const started = taskId(
    await delegate({ task: "Report later [answer]", clientRequestId: "later" }),
  );
  await waitFor(
    () => woken(started),
    () => "The parent was not woken: " + JSON.stringify(row(started)),
  );
  seen.later = outcome(await agent.call("task_status", { taskId: started }));
  seen.backlink = JSON.parse(
    there
      .prepare("SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?")
      .get(row(started).remoteChild.threadId).payload_json,
  ).delegatedFrom?.threadId;

  // A send to a finished task's thread there is a new task here, once however often it is retried.
  const followUp = async () =>
    bodyOf(
      await agent.call("t3_thread_send", {
        environmentId: peer.environmentId,
        threadId: row(started).remoteChild.threadId,
        message: "Report again [answer]",
        clientRequestId: "again",
      }),
    );
  const sent = await followUp();
  NodeAssert.ok(sent.taskId, JSON.stringify(sent));
  await waitFor(
    () => woken(sent.taskId),
    () => "The parent was not woken: " + JSON.stringify(row(sent.taskId)),
  );
  seen.followed = {
    // The thread there starts or queues the message by how far its last turn got; both count.
    delivery: ["started", "queued"].includes(sent.delivery),
    ...outcome(await agent.call("task_status", { taskId: sent.taskId })),
    childThreadId: undefined,
    replayed: (await followUp()).taskId === sent.taskId,
    task: (({ driver, title, prompt, completionWake }) => ({
      driver,
      title,
      prompt,
      completionWake,
    }))(row(sent.taskId)),
  };

  const running = (id) =>
    waitFor(
      () => runsThere(id).at(-1) === "running",
      () => "The task did not start there: " + JSON.stringify(runsThere(id)),
    );
  const ended = (id) =>
    waitFor(
      () => row(id).status !== "running" && runsThere(id).at(-1) === "interrupted",
      () => "Not stopped: " + JSON.stringify([row(id).status, runsThere(id)]),
    );

  const held = taskId(await delegate({ task: "Hold", clientRequestId: "held" }));
  await running(held);
  seen.cancel = outcome(
    await agent.call("task_cancel", { taskId: held, reason: "no longer needed" }),
  );
  await ended(held);
  seen.cancelled = outcome(await agent.call("task_status", { taskId: held }));

  const stopped = taskId(await delegate({ task: "Hold for a Stop", clientRequestId: "stopped" }));
  await running(stopped);
  const { run_id: runId } = db
    .prepare(
      "SELECT run_id FROM orchestration_v2_projection_runs WHERE thread_id='parent' AND status='running'",
    )
    .get();
  const stop = await ui("orchestration.dispatchCommand", {
    type: "run.interrupt",
    commandId: "stop",
    threadId: "parent",
    runId,
    holdQueue: true,
  });
  seen.stop = stop._tag;
  await ended(stopped);
  seen.stopped = {
    status: row(stopped).status,
    delivery: row(stopped).completionDelivery?.state,
    there: runsThere(stopped),
  };
  return seen;
}

const peerBinary = process.env.PEER === "rust" ? NodePath.resolve(binary) : undefined;
await withServer(peerBinary, { scratch, settings }, async (server) => {
  const descriptor = await (await fetch(server.origin + "/.well-known/t3/environment")).json();
  using db = new NodeSqlite.DatabaseSync(NodePath.join(server.state, "statev2.sqlite"), {
    readOnly: true,
  });
  db.exec("PRAGMA busy_timeout=5000");
  const peer = {
    database: NodePath.join(server.state, "statev2.sqlite"),
    origin: server.origin,
    environmentId: descriptor.environmentId,
    pairingCode: () =>
      server
        .cli("pair")
        .match(/^Token: (.+)$/m)[1]
        .trim(),
  };

  for (const [name, native] of [
    ["node", undefined],
    ["rust", NodePath.resolve(binary)],
  ]) {
    if (selected && selected !== name) continue;
    await NodeTest.test(name + " linked delegation", { timeout: 300_000 }, () =>
      withParent(native, { scratch, settings, scopes: ["access:write"] }, async (parent) => {
        const seen = await cases(parent, peer);
        outcomes.set(name, seen);
        if (selected || process.env.DUMP) console.log("SEEN " + JSON.stringify(seen));
        NodeAssert.equal(seen.waited.summary, "the report");
        NodeAssert.equal(seen.later.status, "completed");
        NodeAssert.equal(seen.cancelled.status, "cancelled");
        NodeAssert.equal(seen.stop, "Success");
        NodeAssert.equal(seen.stopped.delivery, "disposed");
      }),
    );
  }
});

NodeTest.test("Node and Rust decided alike", { skip: selected !== undefined }, () => {
  NodeAssert.deepEqual(outcomes.get("rust"), outcomes.get("node"));
});

// Not an `after` hook: it would run between the two servers, with the second one still to start.
await NodeFSP.rm(scratch, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 });
