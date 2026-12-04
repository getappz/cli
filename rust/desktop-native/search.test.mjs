import * as NodeAssert from "node:assert/strict";
import * as NodeTest from "node:test";
import { createThreadSearch } from "./search.mjs";

const shell = {
  projects: [{ id: "p" }, { id: "q" }],
  threads: [
    { id: "a", title: "Café orders", projectId: "p", branch: "main" },
    { id: "b", title: "Cashier", projectId: "p", branch: "feature/inventory" },
    { id: "c", title: "Kitchen", projectId: "p" },
    { id: "d", title: "Cafeteria", projectId: "q" },
    {
      id: "fork",
      title: "hidden café",
      projectId: "p",
      lineage: { relationshipToParent: "subagent" },
    },
  ],
};
const msg = (threadId, quality) => ({
  threadId,
  projectId: "p",
  snippet: "Café coffee",
  source: "user",
  quality,
  messageId: "message-" + threadId,
});
NodeTest.test(
  "ranks shell titles before deduplicated, ranked message results within the requested projects",
  async () => {
    const frames = [],
      calls = [];
    const search = createThreadSearch(
      async (tag, payload) => {
        calls.push([tag, payload]);
        return { matches: [msg("c", 0.3), msg("b", 1), msg("a", 1), msg("d", 1)] };
      },
      (r) => frames.push(r),
      0,
    );
    await search({ requestId: "one", query: "cafe", projectIds: ["p"] }, shell);
    NodeAssert.deepEqual(calls, [
      ["orchestration.searchThreads", { query: "cafe", projectIds: ["p"] }],
    ]);
    NodeAssert.deepEqual(
      frames[0].rows.map((r) => r.threadId),
      ["a"],
    );
    NodeAssert.equal(frames[0].pending, true);
    const { rows, pending } = frames.at(-1);
    NodeAssert.equal(pending, false);
    NodeAssert.deepEqual(
      rows.map((r) => r.threadId),
      ["a", "b", "c"],
    );
    NodeAssert.equal(rows[0].snippet, undefined);
    NodeAssert.equal(rows[1].messageId, "message-b");
    NodeAssert.equal(rows[1].findQuery, "Café");
  },
);
NodeTest.test(
  "a newer query invalidates pending search, ignores late replies and leaves local results on RPC errors",
  async () => {
    const frames = [],
      slow = Promise.withResolvers(),
      started = Promise.withResolvers();
    const search = createThreadSearch(
      async (_tag, payload) => {
        if (payload.query === "cafe") {
          started.resolve();
          return slow.promise;
        }
        throw Error("server unavailable");
      },
      (r) => frames.push(r),
      0,
    );
    const first = search({ requestId: "stale", query: "cafe" }, shell);
    await started.promise;
    await search({ requestId: "latest", query: "inventory" }, shell);
    slow.resolve({ matches: [msg("c", 1)] });
    await first;
    NodeAssert.equal(frames.at(-1).requestId, "latest");
    NodeAssert.ok(frames.at(-1).error);
    NodeAssert.deepEqual(
      frames.at(-1).rows.map((r) => r.threadId),
      ["b"],
    );
    await search({ requestId: "short", query: "ca" }, shell);
    NodeAssert.equal(frames.at(-1).pending, false);
    NodeAssert.equal(frames.at(-1).error, undefined);
  },
);
