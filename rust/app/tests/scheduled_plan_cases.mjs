import * as NodeAssert from "node:assert/strict";
import * as NodeFSP from "node:fs/promises";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import * as NodeTimersPromises from "node:timers/promises";

export async function scheduledPlanCases({ base, rpc, success, workspace, managed }) {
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
    const results = ["stored-plan-mode-reaches-provider", "bound-run-uses-current-thread-modes"];
    if (managed) {
      const denied = await rpc("scheduledTasks.upsert", {
        ...input,
        id: "above-ceiling",
        enabled: true,
        runtimeMode: "full-access",
      });
      NodeAssert.equal(denied._tag, "Failure", JSON.stringify(denied));
      NodeAssert.match(
        JSON.stringify(denied),
        /Scheduling fixture limits threads to Auto-accept edits/,
      );
      results.push("fresh-schedule-cannot-exceed-managed-ceiling");
      if (managed.writePolicy) {
        await checkLivePolicyChanges({
          db,
          input,
          threadId,
          managed,
          success,
          until,
          turnJournal,
        });
        console.error(
          "Rust-only managed checks passed for submission and dispatch denial, invalid policy, and scheduled execution after restart.",
        );
      }
    }
    return results;
  } finally {
    db.close();
  }
}

async function checkLivePolicyChanges({
  db,
  input,
  threadId,
  managed,
  success,
  until,
  turnJournal,
}) {
  const { policy, writePolicy, restart } = managed;
  const journalBefore = await NodeFSP.readFile(turnJournal, "utf8");
  const bound = { ...input, threadId, runtimeMode: "full-access", interactionMode: "default" };
  const readTask = db.prepare(
    "SELECT last_run_status, last_run_error FROM scheduled_tasks WHERE task_id=?",
  );
  const save = (task) => success("scheduledTasks.upsert", task);
  const run = (id) => success("scheduledTasks.runNow", { id });
  await save({ ...input, id: "forbidden-fresh-mode", runtimeMode: "full-access" });
  const wrongMode = await run("forbidden-fresh-mode");
  NodeAssert.equal(wrongMode.task.lastRunStatus, "failed");
  NodeAssert.match(wrongMode.task.lastRunError, /limits threads to Auto-accept edits/);

  const failed = await save({
    ...input,
    id: "forbidden-provider",
    modelSelection: {
      instanceId: "other-provider",
      model: "claude-sonnet-4-6",
    },
  });
  const wrongProvider = await run(failed.task.id);
  NodeAssert.equal(wrongProvider.task.lastRunStatus, "failed");
  NodeAssert.match(wrongProvider.task.lastRunError, /does not allow the claudeAgent provider/);

  const editable = new NodeSqlite.DatabaseSync(db.location());
  editable.exec("PRAGMA busy_timeout=5000");
  try {
    // Hold these fixture jobs at insertion, before the real worker can claim them.
    editable.exec(`
      CREATE TRIGGER hold_policy_test_job AFTER INSERT ON native_provider_jobs
      WHEN NEW.prompt LIKE 'Held policy fixture:%'
      BEGIN
        UPDATE orchestration_v2_projection_runs
        SET payload_json=json_set(payload_json, '$.queueHeld', json('true'))
        WHERE run_id=NEW.run_id;
      END;`);
    const tighter = structuredClone(policy);
    tighter.limits.maxRuntimeMode = "approval-required";
    const blockedProvider = structuredClone(policy);
    blockedProvider.limits.providers.allowedDrivers = ["claudeAgent"];
    const unsupportedConfig = structuredClone(policy);
    unsupportedConfig.limits.providers.instances.codex.launchArgs = "--fixture-unsupported";
    const invalid = { ...policy, schemaVersion: 999 };
    for (const [id, next, expected] of [
      ["tighten-runtime", tighter, /limits threads to Supervised/],
      ["tighten-provider", blockedProvider, /does not allow the codex provider/],
      ["tighten-config", unsupportedConfig, /configuration requires an unsupported option/],
      ["invalid-policy", invalid, /cannot use the managed policy/],
    ]) {
      await writePolicy(policy);
      const prompt = "Held policy fixture: " + id;
      await save({ ...bound, id, prompt });
      const accepted = await run(id);
      NodeAssert.equal(accepted.task.lastRunStatus, "succeeded", JSON.stringify(accepted.task));
      const job = db
        .prepare("SELECT run_id, state FROM native_provider_jobs WHERE prompt=?")
        .get(prompt);
      NodeAssert.equal(job.state, "queued");
      await writePolicy(next);
      const denied = await run(id);
      NodeAssert.equal(
        denied.task.lastRunStatus,
        "failed",
        id + ": " + JSON.stringify(denied.task),
      );
      NodeAssert.match(denied.task.lastRunError, expected);

      // The repeat Run Now owns the schedule's latest status. Inspect the held job separately.
      editable
        .prepare(`
        UPDATE orchestration_v2_projection_runs
        SET payload_json=json_remove(payload_json, '$.queueHeld') WHERE run_id=?
      `)
        .run(job.run_id);
      await until("Worker did not deny " + id, () => {
        const jobState = db
          .prepare("SELECT state, error FROM native_provider_jobs WHERE run_id=?")
          .get(job.run_id);
        if (jobState.state === "failed") {
          NodeAssert.match(jobState.error, expected);
          return true;
        }
        NodeAssert.ok(["queued", "running"].includes(jobState.state), JSON.stringify(jobState));
        return false;
      });
    }
    NodeAssert.equal(await NodeFSP.readFile(turnJournal, "utf8"), journalBefore);

    await writePolicy(policy);
    const automatic = {
      ...input,
      id: "managed-startup",
      enabled: true,
      prompt: "Run after managed startup.",
    };
    await save(automatic);
    await restart();
    editable
      .prepare("UPDATE scheduled_tasks SET next_run_at=? WHERE task_id=?")
      .run("2000-01-01T00:00:00.000Z", automatic.id);
    await until("Schedule did not run after managed startup", async () => {
      const task = readTask.get(automatic.id);
      NodeAssert.notEqual(task.last_run_status, "failed", task.last_run_error);
      const journal = await NodeFSP.readFile(turnJournal, "utf8");
      return task.last_run_status === "succeeded" && journal.includes(automatic.prompt);
    });
  } finally {
    editable.close();
  }
}
