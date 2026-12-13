// Paired Node/Rust cases for `threadHandoff.cancel`, over disposable state. Neither a move request
// card nor a waiting move can be raised on Rust, so both are written as Node stores them. Needs
// rustc.
//
//   node rust/app/tests/handoff_cancel_parity.mjs <Rust binary> [node|rust]
import * as NodeAssert from "node:assert/strict";
import * as NodeFSP from "node:fs/promises";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import * as NodeTest from "node:test";

import { withParent } from "./fixtures/paired_parent.mjs";
import { buildFixtureCodex } from "./fixtures/paired_server.mjs";

const [binary, selected] = process.argv.slice(2);
NodeAssert.ok(binary, "Usage: node handoff_cancel_parity.mjs <Rust binary> [node|rust]");
const scratch = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-handoff-cancel-"));
const codex = await buildFixtureCodex(scratch);
const outcomes = new Map();
NodeTest.after(() =>
  NodeFSP.rm(scratch, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 }),
);

const settings = () => ({
  providerInstances: {
    codex: { driver: "codex", enabled: true, config: { binaryPath: codex } },
  },
});

async function cases({ state, ui }) {
  using db = new NodeSqlite.DatabaseSync(NodePath.join(state, "statev2.sqlite"));
  db.exec("PRAGMA busy_timeout=5000");
  const cancel = async (payload) => {
    const exit = await ui("threadHandoff.cancel", payload);
    if (exit._tag === "Success") return "Success";
    const { _tag, reason, message } = exit.cause[0].error ?? {};
    return _tag === "ThreadHandoffError" ? { reason, message } : (_tag ?? "rejected");
  };
  const thread = () =>
    JSON.parse(
      db
        .prepare(
          "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id='parent'",
        )
        .get().payload_json,
    );

  const run = JSON.parse(
    db
      .prepare("SELECT payload_json FROM orchestration_v2_projection_runs WHERE thread_id='parent'")
      .get().payload_json,
  );
  const at = new Date().toISOString();
  const card = {
    id: "turn-item:handoff-request:seeded",
    threadId: "parent",
    runId: run.id,
    nodeId: run.rootNodeId,
    providerThreadId: run.providerThreadId,
    providerTurnId: null,
    nativeItemRef: null,
    parentItemId: null,
    ordinal: 9000,
    status: "waiting",
    title: "Move this thread",
    startedAt: at,
    completedAt: null,
    updatedAt: at,
    type: "handoff_request",
    label: "Elsewhere",
    handoffStatus: "pending",
  };
  db.prepare(
    `INSERT INTO orchestration_v2_projection_turn_items
       (turn_item_id,thread_id,run_id,node_id,ordinal,type,status,updated_at,payload_json)
     VALUES (?,?,?,?,9000,'handoff_request','waiting',?,?)`,
  ).run(card.id, "parent", run.id, run.rootNodeId, at, JSON.stringify(card));

  const seen = {
    unknownThread: await cancel({ threadId: "nowhere" }),
    nothingToCancel: await cancel({ threadId: "parent" }),
    unknownCard: await cancel({ threadId: "parent", turnItemId: "turn-item:none" }),
    decline: await cancel({ threadId: "parent", turnItemId: card.id }),
    declineAgain: await cancel({ threadId: "parent", turnItemId: card.id }),
  };
  const row = db
    .prepare(
      "SELECT status,payload_json FROM orchestration_v2_projection_turn_items WHERE turn_item_id=?",
    )
    .get(card.id);
  const { status, handoffStatus, completedAt, label } = JSON.parse(row.payload_json);
  seen.card = {
    row: row.status,
    status,
    handoffStatus,
    completed: completedAt !== null,
    label,
  };

  db.prepare(
    `UPDATE orchestration_v2_projection_threads
        SET payload_json=json_set(payload_json,'$.handoff',json(?)) WHERE thread_id='parent'`,
  ).run(
    JSON.stringify({
      state: "pending",
      handoffId: "seeded",
      environmentId: "elsewhere",
      label: "Elsewhere",
      projectId: "project",
      acceptedAt: at,
    }),
  );
  seen.drop = await cancel({ threadId: "parent" });
  seen.handoffAfter = thread().handoff ?? null;
  seen.dropAgain = await cancel({ threadId: "parent" });
  return seen;
}

for (const [name, native] of [
  ["node", undefined],
  ["rust", NodePath.resolve(binary)],
]) {
  if (selected && selected !== name) continue;
  NodeTest.test(name + " handoff cancel", { timeout: 300_000 }, () =>
    withParent(native, { scratch, settings }, async (parent) => {
      const seen = await cases(parent);
      outcomes.set(name, seen);
      if (selected || process.env.DUMP) console.log("SEEN " + JSON.stringify(seen));
      NodeAssert.equal(seen.decline, "Success");
      NodeAssert.equal(seen.card.handoffStatus, "declined");
      NodeAssert.equal(seen.drop, "Success");
      NodeAssert.equal(seen.handoffAfter, null);
    }),
  );
}

NodeTest.test("Node and Rust decided alike", { skip: selected !== undefined }, () => {
  NodeAssert.deepEqual(outcomes.get("rust"), outcomes.get("node"));
});
