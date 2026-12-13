// Paired Node/Rust cases for `delegate_task`, `task_status` and `task_cancel`, called as a thread
// over disposable state: a task settles, wakes its parent, and can be stopped, by an agent or with
// its parent. The only provider is a fixture Codex. Needs rustc.
//
//   node rust/app/tests/delegation_parity.mjs <Rust binary> [node|rust]
import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeFSP from "node:fs/promises";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeTest from "node:test";
import * as NodeUtil from "node:util";

import { withParent } from "./fixtures/paired_parent.mjs";
import { buildFixtureCodex, waitFor } from "./fixtures/paired_server.mjs";

const [binary, selected] = process.argv.slice(2);
NodeAssert.ok(binary, "Usage: node delegation_parity.mjs <Rust binary> [node|rust]");
const scratch = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-delegation-"));
const codex = await buildFixtureCodex(scratch);
const outcomes = new Map();
NodeTest.after(() =>
  NodeFSP.rm(scratch, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 }),
);

/** The workspace is a checkout, so a child can get one of its own. */
const settings = (home) => {
  const workspace = NodePath.join(home, "workspace");
  const git = (...args) =>
    NodeChildProcess.execFileSync("git", args, { cwd: workspace, stdio: "ignore" });
  git("init", "--quiet", "--initial-branch=main");
  git("config", "user.email", "test@example.invalid");
  git("config", "user.name", "Test");
  git("config", "commit.gpgsign", "false");
  git("commit", "--quiet", "--allow-empty", "-m", "initial");
  return {
    providerInstances: {
      codex: { driver: "codex", enabled: true, config: { binaryPath: codex } },
    },
  };
};

/** A result or refusal, without generated ids and timing-dependent fields. */
function outcome(result) {
  if (result.rpcError) return "rejected";
  const text = result.content?.[0]?.text ?? "";
  const body = result.structuredContent ?? (text.startsWith("{") ? JSON.parse(text) : {});
  if (result.isError)
    return body.code === undefined ? "rejected" : { code: body.code, message: body.message };
  if (body.workState === undefined) return { status: body.status };
  return {
    status: body.status,
    workState: body.workState,
    summary: body.summary,
    latestTerminalStatus: body.latestTerminalStatus,
    provider: body.providerInstanceId,
    model: body.model,
    transferred: body.resultContextTransferId !== null,
    pendingRuns: body.hasPendingChildRuns,
    question: body.hasPendingQuestion,
    approval: body.pendingApproval,
    timedOut: body.waitTimedOut,
    wakes: body.next !== undefined,
  };
}

async function cases({ agent, db, state }) {
  const seen = {};
  const tools = await agent.tools();
  seen.listed = ["delegate_task", "task_status", "task_cancel"].map((wanted) =>
    tools.some(({ name }) => name === wanted),
  );
  const taskId = (result) => result.structuredContent?.taskId;
  const row = (id) => {
    const raw = db
      .prepare("SELECT payload_json FROM orchestration_v2_projection_subagents WHERE subagent_id=?")
      .get(id);
    return raw && JSON.parse(raw.payload_json);
  };
  const wakes = () =>
    db
      .prepare(
        `SELECT payload_json FROM orchestration_v2_projection_messages
          WHERE thread_id='parent' AND json_type(payload_json,'$.delegatedCompletion')='object'`,
      )
      .all()
      .map(({ payload_json }) => JSON.parse(payload_json));

  const started = await agent.call("delegate_task", {
    task: "Report back [answer]",
    title: "Async",
    clientRequestId: "async",
  });
  NodeAssert.ok(taskId(started), JSON.stringify(started));
  await waitFor(
    () => wakes().length === 1,
    () => "The parent was not woken: " + JSON.stringify(row(taskId(started))),
  );
  const [wake] = wakes();
  await waitFor(
    () => row(taskId(started)).completionDelivery?.state === "delivered",
    () => "The wake was not delivered: " + JSON.stringify(row(taskId(started))),
  );
  const parentRuns = db
    .prepare(
      "SELECT run_id FROM orchestration_v2_projection_runs WHERE thread_id='parent' ORDER BY ordinal",
    )
    .all();
  // The parent's turn is still open, so the result joins it instead of queueing behind it.
  seen.steered = { runs: parentRuns.length, joined: wake.runId === parentRuns[0].run_id };
  seen.wake = wake.text
    .replaceAll(taskId(started), "<task>")
    .replaceAll(row(taskId(started)).childThreadId, "<child>");
  seen.settled = outcome(await agent.call("task_status", { taskId: taskId(started) }));
  // What the transcript shows for the wake: a notification, never the message's text.
  // A notification drops its message id, so it is found by the run it joined.
  const shown = JSON.parse(
    db
      .prepare(
        `SELECT payload_json FROM orchestration_v2_projection_turn_items
          WHERE thread_id='parent' AND run_id=?
            AND (type='notification' OR json_extract(payload_json,'$.messageId')=?)`,
      )
      .get(wake.runId, wake.id).payload_json,
  );
  seen.wakeItem = {
    type: shown.type,
    text: shown.text,
    outcome: shown.outcome,
    summary: shown.summary,
    source: shown.source && {
      ...shown.source,
      taskIds: shown.source.taskIds.length,
      childThreadId: Boolean(shown.source.childThreadId),
    },
  };
  const task = row(taskId(started));
  seen.row = {
    status: task.status,
    result: task.result,
    title: task.title,
    completionWake: task.completionWake,
  };
  seen.records = {
    node: db
      .prepare("SELECT status,kind FROM orchestration_v2_projection_nodes WHERE node_id=?")
      .get(task.id),
    item: db
      .prepare(
        "SELECT status,type FROM orchestration_v2_projection_turn_items WHERE thread_id='parent' AND node_id=? AND type='subagent'",
      )
      .get(task.id),
    transfers: db
      .prepare(
        "SELECT type,status FROM orchestration_v2_projection_context_transfers WHERE source_thread_id IN ('parent',?) ORDER BY type",
      )
      .all(task.childThreadId),
  };
  const child = JSON.parse(
    db
      .prepare("SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?")
      .get(task.childThreadId).payload_json,
  );
  seen.child = {
    title: child.title,
    parent: child.lineage.parentThreadId,
    relationship: child.lineage.relationshipToParent,
    runtimeMode: child.runtimeMode,
    createdBy: child.createdBy,
  };

  const waited = await agent.call("delegate_task", {
    task: "Answer now [answer]",
    mode: "wait",
    clientRequestId: "wait",
  });
  // The wait can return before the settled task's transfer is written, on either server.
  seen.waited = { ...outcome(waited), transferred: undefined };

  const held = await agent.call("delegate_task", { task: "Keep working", clientRequestId: "held" });
  NodeAssert.ok(taskId(held), JSON.stringify(held));
  await waitFor(
    async () =>
      (await agent.call("task_status", { taskId: taskId(held) })).structuredContent?.status ===
      "running",
    () => "The held task did not start",
  );
  // Running starts before the provider does, and a cancel in that gap reports differently.
  await waitFor(
    () =>
      db
        .prepare(
          `SELECT 1 FROM orchestration_v2_projection_provider_turns t
             JOIN orchestration_v2_projection_run_attempts a ON a.attempt_id=t.run_attempt_id
             JOIN orchestration_v2_projection_runs r ON r.run_id=a.run_id
            WHERE r.thread_id=? AND t.status='running'`,
        )
        .get(row(taskId(held)).childThreadId),
    () => "The held task's provider turn did not start",
  );
  seen.running = outcome(await agent.call("task_status", { taskId: taskId(held) }));
  seen.cancel = outcome(
    await agent.call("task_cancel", { taskId: taskId(held), reason: "enough" }),
  );
  await waitFor(
    () => row(taskId(held)).status !== "running",
    () => "The cancelled task did not settle",
  );
  seen.cancelled = outcome(await agent.call("task_status", { taskId: taskId(held) }));
  // What the child's transcript records for the cancel: the Stop and its reason.
  seen.cancelStop = db
    .prepare(
      `SELECT status,json_extract(payload_json,'$.title') AS title,
              json_extract(payload_json,'$.message') AS message
         FROM orchestration_v2_projection_turn_items
        WHERE thread_id=? AND type='run_interrupt_request'`,
    )
    .all(row(taskId(held)).childThreadId)
    .map((item) => ({ ...item }));
  seen.cancelFinished = outcome(await agent.call("task_cancel", { taskId: taskId(started) }));
  // A Stop on a thread with nothing running is still recorded, on its last run.
  const idle = row(taskId(started)).childThreadId;
  seen.idleStop = outcome(await agent.call("t3_thread_interrupt", { threadId: idle, stop: true }));
  seen.idleStopRecords = db
    .prepare(
      `SELECT run.status AS run,json_extract(item.payload_json,'$.message') AS message,
              json_extract(item.payload_json,'$.providerTurnId') AS turn
         FROM orchestration_v2_projection_turn_items AS item
         JOIN orchestration_v2_projection_runs AS run USING(run_id)
        WHERE item.thread_id=? AND item.type='run_interrupt_request'`,
    )
    .all(idle)
    .map((item) => ({ ...item }));
  seen.unknown = Boolean((await agent.call("task_status", { taskId: "node:absent" })).isError);
  seen.broader = outcome(
    await agent.call("delegate_task", { task: "x", runtimeMode: "full-access" }),
  );
  // A child in its own checkout starts from the parent's commit.
  const isolated = await agent.call("delegate_task", {
    task: "Report back [answer]",
    isolation: "worktree",
    clientRequestId: "isolated",
  });
  NodeAssert.ok(taskId(isolated), JSON.stringify(isolated));
  await waitFor(
    () => row(taskId(isolated)).status === "completed",
    () => "The isolated task did not finish: " + JSON.stringify(row(taskId(isolated))),
  );
  const thread = (id) =>
    JSON.parse(
      db
        .prepare("SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?")
        .get(id).payload_json,
    );
  const own = thread(row(taskId(isolated)).childThreadId);
  const head = (cwd) =>
    NodeChildProcess.execFileSync("git", ["-C", cwd, "rev-parse", "HEAD"]).toString().trim();
  seen.isolated = {
    ownCheckout: own.worktreePath !== null && own.worktreePath !== thread("parent").worktreePath,
    atParentCommit: head(own.worktreePath) === head(NodePath.join(state, "..", "workspace")),
    branched: own.branch !== null && own.branch !== "main",
  };
  return seen;
}

/**
 * The Stop button on a parent with a running delegate. The parent's own turn is still running, has
 * completed, or was interrupted without a Stop, which leaves the delegate running.
 */
async function stopCase({ agent, db, ui, endTurn }, parentTurn) {
  const held = await agent.call("delegate_task", { task: "Keep working" });
  const id = held.structuredContent?.taskId;
  NodeAssert.ok(id, JSON.stringify(held));
  await waitFor(
    async () =>
      (await agent.call("task_status", { taskId: id })).structuredContent?.status === "running",
    () => "The held task did not start",
  );
  const task = () =>
    JSON.parse(
      db
        .prepare(
          "SELECT payload_json FROM orchestration_v2_projection_subagents WHERE subagent_id=?",
        )
        .get(id).payload_json,
    );
  const child = task().childThreadId;
  const runs = (thread) =>
    db
      .prepare(
        "SELECT status FROM orchestration_v2_projection_runs WHERE thread_id=? ORDER BY ordinal",
      )
      .all(thread)
      .map(({ status }) => status);
  const snapshot = () => ({
    parent: runs("parent"),
    child: runs(child),
    task: task().status,
    delivery: task().completionDelivery?.state,
  });
  const { run_id: runId } = db
    .prepare(
      "SELECT run_id FROM orchestration_v2_projection_runs WHERE thread_id='parent' ORDER BY ordinal",
    )
    .get();
  const interrupt = async (commandId, holdQueue) =>
    (
      await ui("orchestration.dispatchCommand", {
        type: "run.interrupt",
        commandId,
        threadId: "parent",
        runId,
        ...(holdQueue ? { holdQueue } : {}),
      })
    )._tag;

  const seen = {};
  if (parentTurn !== "running") {
    if (parentTurn === "completed") await endTurn();
    else seen.interrupt = await interrupt("interrupt", false);
    await waitFor(
      () => runs("parent")[0] === parentTurn,
      () => "The parent turn did not end: " + JSON.stringify(snapshot()),
    );
    seen.ended = snapshot();
  }
  seen.stop = await interrupt("stop", true);
  // Node refuses to Stop an interrupted turn.
  if (parentTurn === "interrupted") return seen;
  await waitFor(
    () => task().status !== "running",
    () => "The delegate was not stopped: " + seen.stop + " " + JSON.stringify(snapshot()),
  );
  seen.stopped = snapshot();
  return seen;
}

for (const [name, native] of [
  ["node", undefined],
  ["rust", NodePath.resolve(binary)],
]) {
  if (selected && selected !== name) continue;
  for (const parentTurn of ["running", "completed", "interrupted"]) {
    NodeTest.test(`${name} delegation stop, parent ${parentTurn}`, { timeout: 600_000 }, () =>
      withParent(native, { scratch, settings }, async (parent) => {
        const seen = await stopCase(parent, parentTurn);
        outcomes.set(parentTurn + ":" + name, seen);
        if (selected || process.env.DUMP) console.log("SEEN " + JSON.stringify(seen));
        if (parentTurn === "interrupted") {
          NodeAssert.equal(seen.ended.delivery, "disposed");
          return;
        }
        NodeAssert.equal(seen.stop, "Success");
        NodeAssert.deepEqual(seen.stopped.child, ["interrupted"]);
        NodeAssert.equal(seen.stopped.delivery, "disposed");
      }),
    );
  }
  NodeTest.test(name + " delegation", { timeout: 600_000 }, () =>
    withParent(native, { scratch, settings }, async (parent) => {
      const seen = await cases(parent);
      outcomes.set(name, seen);
      if (selected || process.env.DUMP) console.log("SEEN " + JSON.stringify(seen));
      NodeAssert.deepEqual(seen.listed, [true, true, true]);
      NodeAssert.deepEqual(seen.steered, { runs: 1, joined: true });
      NodeAssert.equal(seen.settled.status, "completed");
      NodeAssert.equal(seen.settled.summary, "the report");
      NodeAssert.equal(seen.waited.summary, "the report");
      NodeAssert.equal(seen.cancel.status, "cancel_requested");
      NodeAssert.deepEqual(seen.cancelStop, [
        {
          status: "completed",
          title: "Interrupt requested",
          message: "Stopped by an agent: enough",
        },
      ]);
    }),
  );
}

NodeTest.test("Node and Rust decided alike", { skip: selected !== undefined }, () => {
  const differences = ["", "running:", "completed:", "interrupted:"].flatMap((scenario) => {
    const node = outcomes.get(scenario + "node");
    const rust = outcomes.get(scenario + "rust");
    NodeAssert.ok(node && rust, "both servers must have run");
    return Object.keys(node)
      .filter((label) => !NodeUtil.isDeepStrictEqual(node[label], rust[label]))
      .map((label) => ({ label: scenario + label, node: node[label], rust: rust[label] }));
  });
  NodeAssert.deepEqual(differences, []);
});
