// Paired Node/Rust cases for `t3_thread_interrupt` over disposable state. No provider runs, so
// only runs that need no provider session are interrupted.
//
//   node rust/app/tests/thread_interrupt_parity.mjs <Rust binary> [node|rust]
import * as NodeFSP from "node:fs/promises";
import * as NodePath from "node:path";

import { open, outcome, paired, seededAt, seedProject, seedThread } from "./mcp_parity.mjs";

function seedRun(state, threadId, id, ordinal, status) {
  using db = open(state);
  db.prepare(
    `INSERT INTO orchestration_v2_projection_runs
      (run_id,thread_id,ordinal,provider,provider_instance_id,status,requested_at,payload_json)
      VALUES (?,?,?,'codex','codex',?,?,?)`,
  ).run(
    id,
    threadId,
    ordinal,
    status,
    seededAt,
    JSON.stringify({
      id,
      threadId,
      ordinal,
      providerInstanceId: "codex",
      modelSelection: { instanceId: "codex", model: "gpt-5.4" },
      userMessageId: `message-${id}`,
      providerThreadId: null,
      rootNodeId: null,
      activeAttemptId: null,
      status,
      requestedAt: seededAt,
      startedAt: seededAt,
      completedAt: status === "completed" ? seededAt : null,
      checkpointId: null,
      contextHandoffId: null,
    }),
  );
}

// Node's failure text also carries Effect's `_tag`, which Rust's coded tools leave out.
function result(answer) {
  const seen = outcome(answer);
  if (!seen.isError) return seen;
  const { code, message } = JSON.parse(seen.text);
  return { code, message };
}

paired("thread interrupt", async ({ home, state, client }, seen) => {
  const checkout = NodePath.join(home, "checkout");
  await NodeFSP.mkdir(checkout);
  seedProject(state, checkout);
  seedThread(state, "idle");
  seedThread(state, "done");
  seedRun(state, "done", "run-1", 1, "completed");
  const agent = await client("full-access");
  const reader = await client("read-only");
  const call = (args) => agent.call("t3_thread_interrupt", args);

  seen.listed = (await agent.tools()).some(({ name }) => name === "t3_thread_interrupt");
  seen.missingThread = result(await call({ threadId: "nowhere" }));
  seen.idle = result(await call({ threadId: "idle" }));
  seen.idleRetry = result(await call({ threadId: "idle", clientRequestId: "same" }));
  seen.unknownRun = result(await call({ threadId: "done", runId: "run-9" }));
  seen.endedRun = result(await call({ threadId: "done", runId: "run-1" }));
  seen.endedNoRun = result(await call({ threadId: "done" }));
  seen.readOnly = result(await reader.call("t3_thread_interrupt", { threadId: "idle" }));
});
