// Paired Node/Rust cases for a native subagent's child work over disposable state. No provider runs.
//
//   node rust/app/tests/child_work_parity.mjs <Rust binary> [node|rust]
//
// With CHILD_WORK_WITHOUT_NODE=1 and a PATH that has no `node`, run the `rust` side alone to
// check that the Rust server says it needs Node.js instead of answering.
import * as NodeAssert from "node:assert/strict";
import * as NodeCrypto from "node:crypto";
import * as NodeFSP from "node:fs/promises";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import * as NodeURL from "node:url";
import {
  autoApproved,
  CHILD,
  LAUNCH,
  ROOT,
  transcriptLines,
} from "../../../apps/server/src/provider/acp/AntigravityChildWork.testkit.ts";
import { open, paired, seededAt, seedProject, seedThread } from "./mcp_parity.mjs";

const BATCH = "35bea692fa95447fbdae6333fec5515f";

function insert(state, table, columns, payload) {
  using db = open(state);
  const names = [...Object.keys(columns), "payload_json"];
  db.prepare(
    `INSERT INTO orchestration_v2_projection_${table} (${names.join(",")})
      VALUES (${names.map(() => "?").join(",")})`,
  ).run(...Object.values(columns), JSON.stringify(payload));
}

/** The records Node keeps for one Antigravity subagent batch launched by thread `parent`. */
function seedBatch(state) {
  const provider = { provider: "antigravity", provider_instance_id: "antigravity" };
  insert(
    state,
    "subagents",
    {
      subagent_id: "subagent",
      thread_id: "parent",
      run_id: "run",
      parent_node_id: "node",
      driver: "antigravity",
      ...provider,
      child_thread_id: "child",
      origin: "provider_native",
      status: "completed",
      updated_at: seededAt,
    },
    {
      id: "subagent",
      threadId: "parent",
      runId: "run",
      parentNodeId: "node",
      origin: "provider_native",
      createdBy: "agent",
      driver: "antigravity",
      providerInstanceId: "antigravity",
      providerThreadId: "provider-thread",
      childThreadId: "child",
      nativeTaskRef: { driver: "antigravity", nativeId: BATCH, strength: "strong" },
      prompt: LAUNCH.prompt,
      title: LAUNCH.role,
      model: null,
      status: "completed",
      result: null,
      startedAt: null,
      completedAt: null,
      updatedAt: seededAt,
    },
  );
  insert(
    state,
    "runs",
    {
      run_id: "run",
      thread_id: "parent",
      ordinal: 1,
      ...provider,
      provider_thread_id: "provider-thread",
      status: "completed",
      requested_at: seededAt,
    },
    {
      id: "run",
      threadId: "parent",
      ordinal: 1,
      providerInstanceId: "antigravity",
      modelSelection: { instanceId: "antigravity", model: "gemini" },
      providerThreadId: "provider-thread",
      userMessageId: "message",
      rootNodeId: "node",
      activeAttemptId: "attempt",
      status: "completed",
      requestedAt: seededAt,
      startedAt: seededAt,
      completedAt: seededAt,
      checkpointId: null,
      contextHandoffId: null,
    },
  );
  insert(
    state,
    "run_attempts",
    {
      attempt_id: "attempt",
      thread_id: "parent",
      run_id: "run",
      attempt_ordinal: 1,
      root_node_id: "node",
      ...provider,
      provider_thread_id: "provider-thread",
      status: "completed",
    },
    {
      id: "attempt",
      nativeThreadId: ROOT,
      runId: "run",
      attemptOrdinal: 1,
      rootNodeId: "node",
      providerInstanceId: "antigravity",
      providerThreadId: "provider-thread",
      providerTurnId: null,
      reason: "initial",
      status: "completed",
      startedAt: seededAt,
      completedAt: seededAt,
    },
  );
  insert(
    state,
    "provider_threads",
    {
      provider_thread_id: "provider-thread",
      thread_id: "parent",
      driver: "antigravity",
      ...provider,
      status: "idle",
      updated_at: seededAt,
    },
    {
      id: "provider-thread",
      driver: "antigravity",
      providerInstanceId: "antigravity",
      providerSessionId: null,
      appThreadId: "parent",
      ownerNodeId: null,
      nativeThreadRef: { driver: "antigravity", nativeId: ROOT, strength: "strong" },
      nativeConversationHeadRef: null,
      status: "idle",
      firstRunOrdinal: 1,
      lastRunOrdinal: 1,
      handoffIds: [],
      forkedFrom: null,
      createdAt: seededAt,
      updatedAt: seededAt,
    },
  );
}

/** The runtime's own records of that batch, under the instance's profile in the state directory. */
async function seedProfile(state) {
  const key = NodeCrypto.createHash("sha256").update("antigravity").digest("hex");
  const acp = NodePath.join(state, "providers", "antigravity", key, "antigravity-acp");
  const logs = NodePath.join(acp, "brain", CHILD, ".system_generated", "logs");
  await NodeFSP.mkdir(NodePath.join(acp, "conversations"), { recursive: true });
  await NodeFSP.mkdir(logs, { recursive: true });
  const transcript = NodePath.join(logs, "transcript.jsonl");
  await NodeFSP.writeFile(
    transcript,
    transcriptLines.map((line) => JSON.stringify(line)).join("\n") + "\n",
  );
  const database = new NodeSqlite.DatabaseSync(NodePath.join(acp, "conversations", ROOT + ".db"));
  database.exec(
    "CREATE TABLE steps (idx integer PRIMARY KEY, step_type integer NOT NULL DEFAULT 0, step_format integer NOT NULL DEFAULT 0, step_payload blob)",
  );
  const step = database.prepare(
    "INSERT INTO steps (idx, step_type, step_payload) VALUES (?, ?, ?)",
  );
  for (const row of autoApproved(NodeURL.pathToFileURL(transcript).href)) step.run(...row);
  database.close();
}

paired("native child work", async (context, seen) => {
  const { state, home } = context;
  await NodeFSP.mkdir(home + "/workspace", { recursive: true });
  seedProject(state, home + "/workspace");
  seedThread(state, "parent");
  seedThread(state, "child", {
    creationSource: "provider",
    forkedFrom: { type: "node", threadId: "parent", nodeId: "subagent" },
    lineage: { rootThreadId: "parent", parentThreadId: "parent", relationshipToParent: "subagent" },
  });
  seedBatch(state);
  await seedProfile(state);

  const call = (threadId) => context.rpc("orchestration.getNativeChildWork", { threadId });
  if (process.env.CHILD_WORK_WITHOUT_NODE) {
    const exit = await call("child");
    NodeAssert.equal(exit._tag, "Failure", JSON.stringify(exit));
    NodeAssert.match(exit.cause[0].error.cause.message, /Node\.js/);
    return;
  }
  for (const [label, threadId] of [
    ["native subagent", "child"],
    ["ordinary thread", "parent"],
  ]) {
    const exit = await call(threadId);
    NodeAssert.equal(exit._tag, "Success", label + ": " + JSON.stringify(exit));
    seen[label] = exit.value;
  }
  const [work] = seen["native subagent"].children;
  NodeAssert.equal(work?.conversationId, CHILD, JSON.stringify(seen));
  NodeAssert.ok(work.steps?.length > 0, JSON.stringify(work));

  const missing = await call("absent");
  NodeAssert.equal(missing._tag, "Failure", JSON.stringify(missing));
  const { _tag, threadId } = missing.cause[0].error;
  seen["missing thread"] = [_tag, threadId];
});
