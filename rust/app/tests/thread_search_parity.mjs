// Paired Node/Rust cases for `orchestration.searchThreads` over disposable state. No provider runs.
//
//   node rust/app/tests/thread_search_parity.mjs <Rust binary> [node|rust]
import * as NodeAssert from "node:assert/strict";
import * as NodeFSP from "node:fs/promises";
import { open, paired, seededAt, seedProject, seedThread } from "./mcp_parity.mjs";

const longAgo = "2026-01-02T03:04:05.000Z";
// One clock reading, so both servers hold the same pick.
const pickedAt = Date.now() - 60_000;
const settled = (extra = {}) => ({
  settledOverride: "settled",
  settledAt: longAgo,
  createdAt: longAgo,
  updatedAt: longAgo,
  ...extra,
});

function seedMessage(state, messageId, threadId, role, text, extra = {}) {
  using db = open(state);
  const payload = {
    id: messageId,
    threadId,
    runId: null,
    nodeId: null,
    role,
    text,
    attachments: [],
    streaming: false,
    createdBy: role === "user" ? "user" : "agent",
    createdAt: longAgo,
    updatedAt: longAgo,
    ...extra,
  };
  db.prepare(
    `INSERT INTO orchestration_v2_projection_messages
      (message_id,thread_id,run_id,role,streaming,created_at,updated_at,payload_json)
      VALUES (?,?,NULL,?,?,?,?,?)`,
  ).run(
    messageId,
    threadId,
    role,
    payload.streaming ? 1 : 0,
    payload.createdAt,
    payload.updatedAt,
    JSON.stringify(payload),
  );
}

paired("thread search", async (context, seen) => {
  const { state, home } = context;
  await NodeFSP.mkdir(home + "/workspace", { recursive: true });
  seedProject(state, home + "/workspace");
  seedProject(state, home + "/workspace", "other-project");
  seedThread(state, "polish", { title: "Sidebar polish" });
  seedThread(state, "release", { title: "Release notes" });
  seedThread(state, "elsewhere", { title: "Elsewhere", projectId: "other-project" });
  seedThread(state, "child", {
    title: "Sidebar child",
    lineage: {
      rootThreadId: "polish",
      parentThreadId: "polish",
      relationshipToParent: "subagent",
    },
  });
  seedThread(state, "archived", { title: "Sidebar archived", archivedAt: seededAt });
  seedThread(state, "old-title", settled({ title: "Old sidebar rewrite" }));
  seedThread(state, "old-message", settled({ title: "Unrelated" }));
  seedThread(
    state,
    "old-picked",
    settled({
      title: "Sidebar leftovers",
      opens: {
        openedAt: pickedAt,
        score: 3,
        picks: [{ query: "sidebar", at: pickedAt }],
      },
    }),
  );
  {
    // The shared seeder names columns after the id; a real projection mirrors the payload.
    using db = open(state);
    db.exec(`UPDATE orchestration_v2_projection_threads SET
      title=json_extract(payload_json,'$.title'),
      created_at=json_extract(payload_json,'$.createdAt'),
      updated_at=json_extract(payload_json,'$.updatedAt')`);
  }
  seedMessage(state, "m-release", "release", "user", "Please fix the sidebar before the release");
  seedMessage(
    state,
    "m-release-2",
    "release",
    "assistant",
    "The **sidebar** fix is in [the sidebar file](https://example.test/sidebar).",
  );
  seedMessage(state, "m-other", "elsewhere", "assistant", "Résumé of the sidebars");
  seedMessage(state, "m-child", "child", "user", "sidebar from a subagent");
  seedMessage(state, "m-streaming", "polish", "assistant", "streaming sidebar", {
    streaming: true,
  });
  seedMessage(state, "async-answer:1", "polish", "user", "sidebar answer card");
  seedMessage(state, "m-old", "old-message", "user", "the sidebar was broken for months");

  const search = async (label, input) => {
    const exit = await context.rpc("orchestration.searchThreads", input);
    NodeAssert.equal(exit._tag, "Success", label + ": " + JSON.stringify(exit));
    // Rows come from each server's shell reader, which its own fixtures cover: compare which
    // rows came back, in order, not every field.
    seen[label] = {
      ...exit.value,
      threads: exit.value.threads?.map(({ id, projectId, title, settledAt }) => ({
        id,
        projectId,
        title,
        settledAt,
      })),
    };
    return exit.value;
  };
  const ids = (result) => result.matches.map((match) => match.threadId).sort();

  const all = await search("messages", { query: "sidebar" });
  NodeAssert.deepEqual(ids(all), ["elsewhere", "old-message", "release"]);
  await search("limited", { query: "sidebar", limit: 1 });
  await search("one project", { query: "sidebar", projectIds: ["other-project"] });
  await search("no projects", { query: "sidebar", projectIds: [] });
  await search("accents", { query: "resume sidebars" });
  await search("exact", { query: '"sidebar fix"' });
  await search("short word", { query: "sidebar of" });
  await search("nothing", { query: "zzqqxx" });
  await search("titles only", { query: "sidebar", titlesOnly: true });

  const older = await search("older settled", {
    query: "sidebar",
    olderSettledBefore: seededAt,
  });
  NodeAssert.equal(older.threads[0]?.id, "old-picked", "a picked thread comes first");
  NodeAssert.deepEqual(older.threads.map((thread) => thread.id).sort(), [
    "old-message",
    "old-picked",
    "old-title",
  ]);
  await search("older titles only", {
    query: "sidebar",
    olderSettledBefore: seededAt,
    titlesOnly: true,
  });
  await search("environment label", {
    query: "laptop sidebar",
    olderSettledBefore: seededAt,
    environmentLabel: "laptop",
    titlesOnly: true,
  });
  await search("none older", { query: "sidebar", olderSettledBefore: longAgo, titlesOnly: true });

  for (const input of [{ query: "s" }, { query: "sidebar", limit: 51 }]) {
    const exit = await context.rpc("orchestration.searchThreads", input);
    NodeAssert.equal(exit._tag, "Failure", JSON.stringify(exit));
  }
});
