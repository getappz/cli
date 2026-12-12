// Paired Node/Rust cases for in-thread find over disposable state. No provider runs.
//
//   node rust/app/tests/thread_find_parity.mjs <Rust binary> [node|rust]
//
// With FIND_WITHOUT_NODE=1 and a PATH that has no `node`, run the `rust` side alone to check
// that the Rust server says it needs Node.js instead of answering.
import * as NodeAssert from "node:assert/strict";
import * as NodeFSP from "node:fs/promises";
import { open, paired, seededAt, seedProject, seedThread } from "./mcp_parity.mjs";

let ordinal = 0;

function seedItem(state, threadId, id, type, fields) {
  using db = open(state);
  ordinal += 1;
  const payload = {
    id,
    threadId,
    runId: null,
    nodeId: null,
    providerThreadId: null,
    providerTurnId: null,
    nativeItemRef: null,
    parentItemId: null,
    ordinal,
    status: "completed",
    title: null,
    startedAt: null,
    completedAt: null,
    updatedAt: seededAt,
    type,
    ...fields,
  };
  db.prepare(
    `INSERT INTO orchestration_v2_projection_turn_items
      (turn_item_id,thread_id,run_id,ordinal,type,status,updated_at,payload_json)
      VALUES (?,?,NULL,?,?,'completed',?,?)`,
  ).run(id, threadId, ordinal, type, seededAt, JSON.stringify(payload));
}

const user = (state, id, text) =>
  seedItem(state, "main", id, "user_message", {
    createdBy: "user",
    creationSource: "web",
    messageId: "message-" + id,
    inputIntent: "turn_start",
    text,
    attachments: [],
  });

const assistant = (state, id, text, streaming = false) =>
  seedItem(state, "main", id, "assistant_message", {
    messageId: "message-" + id,
    text,
    streaming,
  });

/** Marks the thread changed, as a committed event does. */
function touch(state, version) {
  using db = open(state);
  db.prepare(
    `INSERT INTO orchestration_events
      (event_id,aggregate_kind,stream_id,stream_version,event_type,occurred_at,
       command_id,causation_event_id,correlation_id,actor_kind,payload_json,metadata_json,
       application_event_version)
      VALUES (?,'thread','main',?,'turn-item.updated',?,NULL,NULL,NULL,'server','{}','{}',2)`,
  ).run("find-event-" + version, version, seededAt);
}

paired("in-thread find", async (context, seen) => {
  const { state, home } = context;
  await NodeFSP.mkdir(home + "/workspace", { recursive: true });
  seedProject(state, home + "/workspace");
  seedThread(state, "main");
  user(state, "u1", "Find the **need**le in `src/needle.ts`, not [here](https://needle.test).");
  assistant(state, "a1", "needle NEEDLE İneedle\n\n| needle | hay |\n| - | - |\n| 1 | needle |");
  assistant(state, "a2", "");
  seedItem(state, "main", "p1", "proposed_plan", {
    planId: "plan-1",
    markdown: "# Needle plan\n\n1. Thread the needle\n\n```ts\nconst needle = 1;\n```",
    streaming: false,
  });
  user(state, "u2", "last needle");

  const call = async (label, input, tag = "orchestration.searchThread") => {
    const exit = await context.rpc(tag, { threadId: "main", ...input });
    if (process.env.FIND_WITHOUT_NODE) {
      NodeAssert.equal(exit._tag, "Failure", JSON.stringify(exit));
      NodeAssert.match(exit.cause[0].error.cause.message, /Node\.js/);
      return undefined;
    }
    NodeAssert.equal(exit._tag, "Success", label + ": " + JSON.stringify(exit));
    seen[label] = tag.endsWith("Stream") ? exit.chunks : exit.value;
    return exit.value;
  };

  const first = await call("first", { query: "needle" });
  if (process.env.FIND_WITHOUT_NODE) return;
  NodeAssert.ok(first.totalMatches > 5, JSON.stringify(first));

  await call("index", { query: "needle", index: 3 });
  await call("past the end", { query: "needle", index: 500 });
  await call("previous from the start", { query: "needle", offset: -1 });
  await call("from an entry", { query: "needle", start: { entryId: "message-a1", occurrence: 1 } });
  await call("empty reply", { query: "empty response" });
  await call("dark theme", { query: "needle", theme: "dark" });
  await call("nothing", { query: "zzqqxx" });
  await call("stream", { query: "need" }, "orchestration.searchThreadStream");
  NodeAssert.equal(seen.stream.at(-1).complete, undefined);
  await call(
    "stream from an entry",
    { query: "plan", start: { entryId: "p1", occurrence: 0 } },
    "orchestration.searchThreadStream",
  );

  // The reader outlives the request, so it must see what was committed since.
  assistant(state, "a3", "one more needle");
  touch(state, 1);
  const after = await call("after a new reply", { query: "needle" });
  NodeAssert.equal(after.totalMatches, first.totalMatches + 1);

  for (const [label, input] of [
    ["missing thread", { threadId: "absent", query: "needle" }],
    ["blank query", { threadId: "main", query: "   " }],
  ]) {
    const exit = await context.rpc("orchestration.searchThread", input);
    NodeAssert.equal(exit._tag, "Failure", label + ": " + JSON.stringify(exit));
    // Node rejects an invalid query while decoding; only the refusal itself is compared.
    if (label === "missing thread") seen[label] = exit.cause[0].error._tag;
  }

  const config = await context.rpc("server.getConfig", {});
  seen.capability = [config.value.threadFind, config.value.threadFindProgressive];
});
