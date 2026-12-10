import * as NodeAssert from "node:assert/strict";
import * as NodeFSP from "node:fs/promises";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import * as NodeTimersPromises from "node:timers/promises";

export async function scheduledPlanCases({ base, success, workspace }) {
  const modes = { runtimeMode: "auto-accept-edits", interactionMode: "plan" };
  const launch = {
    projectId: "plan-project",
    title: "Scheduled plan",
    modelSelection: { instanceId: "codex", model: "gpt-5.4" },
    workspaceStrategy: { type: "root" },
    ...modes,
  };
  await success("projects.mutate", {
    type: "project.create",
    commandId: "schedule-plan-create-project",
    projectId: launch.projectId,
    title: "Scheduled plan project",
    workspaceRoot: workspace,
  });
  const input = {
    ...launch,
    id: "schedule-plan-fresh",
    prompt: "Plan the fixture report.",
    enabled: false,
    schedule: { type: "interval", everyMs: 3_600_000 },
    threadMode: "continue",
  };
  const { task: saved } = await success("scheduledTasks.upsert", input);
  NodeAssert.equal(saved.runtimeMode, modes.runtimeMode);
  NodeAssert.equal(saved.interactionMode, modes.interactionMode);

  const db = new NodeSqlite.DatabaseSync(NodePath.join(base, "userdata", "statev2.sqlite"), {
    readOnly: true,
  });
  db.exec("PRAGMA busy_timeout=5000");
  async function until(description, read) {
    const deadline = Date.now() + 30_000;
    while (true) {
      const result = await read();
      if (result) return result;
      NodeAssert.ok(Date.now() < deadline, description);
      await NodeTimersPromises.setTimeout(100);
    }
  }
  const turnJournal = NodePath.join(workspace, "provider-turns.jsonl");
  try {
    const runTask = async (id, count) => {
      const response = await success("scheduledTasks.runNow", { id });
      NodeAssert.equal(response.task.lastRunStatus, "succeeded", JSON.stringify(response.task));
      const threadId = response.threadId ?? response.task.threadId;
      NodeAssert.ok(threadId);
      const runs = db.prepare(
        "SELECT status FROM orchestration_v2_projection_runs WHERE thread_id=? ORDER BY ordinal",
      );
      await until("Fake provider turn did not complete for " + id, () => {
        const rows = runs.all(threadId);
        if (rows.some(({ status }) => status === "failed")) {
          const signals = db
            .prepare(
              "SELECT json_extract(payload_json, '$.failure.message') AS message FROM orchestration_events WHERE stream_id=? AND json_extract(payload_json, '$.failure.message') IS NOT NULL",
            )
            .all(threadId);
          NodeAssert.fail(JSON.stringify(signals));
        }
        return rows.length === count && rows.every(({ status }) => status === "completed");
      });
      const projection = db
        .prepare(
          "SELECT runtime_mode, interaction_mode, payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?",
        )
        .get(threadId);
      NodeAssert.equal(projection.runtime_mode, modes.runtimeMode);
      NodeAssert.equal(projection.interaction_mode, modes.interactionMode);
      const thread = JSON.parse(projection.payload_json);
      NodeAssert.equal(thread.runtimeMode, modes.runtimeMode);
      NodeAssert.equal(thread.interactionMode, modes.interactionMode);
      const attempts = db
        .prepare(
          "SELECT payload_json FROM orchestration_v2_projection_run_attempts WHERE thread_id=?",
        )
        .all(threadId);
      NodeAssert.equal(attempts.length, count);
      for (const attempt of attempts) {
        NodeAssert.deepEqual(JSON.parse(attempt.payload_json).startedModes, modes);
      }
      return threadId;
    };
    const threadId = await runTask(input.id, 1);
    const { task: bound } = await success("scheduledTasks.upsert", {
      ...input,
      id: "schedule-plan-bound",
      threadId,
      runtimeMode: "full-access",
      interactionMode: "default",
    });
    NodeAssert.equal(bound.runtimeMode, "full-access");
    NodeAssert.equal(bound.interactionMode, "default");
    NodeAssert.equal(await runTask(bound.id, 2), threadId);

    const observed = (await NodeFSP.readFile(turnJournal, "utf8"))
      .trim()
      .split(/\r?\n/)
      .map(JSON.parse)
      .filter(({ input }) => input.some(({ text }) => text?.includes("Plan the fixture report.")));
    NodeAssert.equal(observed.length, 2);
    for (const params of observed) {
      NodeAssert.equal(params.collaborationMode?.mode, "plan");
      NodeAssert.equal(params.sandboxPolicy?.type, "workspaceWrite");
    }
    return ["stored-plan-mode-reaches-provider", "bound-run-uses-current-thread-modes"];
  } finally {
    db.close();
  }
}
