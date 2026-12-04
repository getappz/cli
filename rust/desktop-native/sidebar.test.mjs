import * as NodeAssert from "node:assert/strict";
import * as NodeTest from "node:test";
const assert = NodeAssert;
const { test } = NodeTest;
import { watchSidebar } from "./sidebar.mjs";
import {
  sidebarProjection,
  createInboxReturnTracker,
} from "../../packages/client-runtime/src/state/sidebarProjection.ts";

const at = "2026-10-01T00:00:00.000Z";
function thread(id, fields = {}) {
  return {
    id,
    projectId: "p",
    title: id,
    providerInstanceId: "codex",
    modelSelection: { instanceId: "codex", model: "example" },
    runtimeMode: "full-access",
    interactionMode: "default",
    branch: null,
    worktreePath: null,
    activeProviderThreadId: null,
    lineage: { rootThreadId: id, parentThreadId: null, relationshipToParent: null },
    forkedFrom: null,
    createdBy: "user",
    creationSource: "mobile",
    latestRunId: null,
    activeRunId: null,
    status: "idle",
    pendingRuntimeRequest: null,
    latestVisibleMessage: null,
    latestUserMessageAt: null,
    hasActionableProposedPlan: false,
    itemCount: 0,
    visibleItemCount: 0,
    createdAt: at,
    updatedAt: at,
    archivedAt: null,
    settledOverride: null,
    settledAt: null,
    deletedAt: null,
    ...fields,
  };
}
test("live shelf ordering, precedence, attention and project identity match Electron's selectors", () => {
  const tracker = createInboxReturnTracker();
  const projects = ["p", "checkout", "other"].map((id) => ({
    id,
    title: id,
    workspaceRoot: "/" + id,
    repositoryIdentity:
      id === "other"
        ? null
        : { canonicalKey: "hosting/repo", displayName: "Repo", rootPath: "/" + id },
  }));
  const running = { latestRunId: "r", activeRunId: "r", status: "running" };
  const threads = [
    thread("new", { createdAt: "2026-12-01T00:00:00.000Z" }),
    thread("old"),
    thread("working", running),
    thread("working-new", { ...running, latestUserAuthoredMessageAt: "2026-11-01T00:00:00.000Z" }),
    thread("pinned", { ...running, pinnedAt: at }),
    thread("settled", { pinnedAt: at, settledOverride: "settled", settledAt: at }),
    thread("snoozed", { settledOverride: "settled", snoozedUntil: "2099-01-01T00:00:00.000Z" }),
    thread("child", {
      lineage: { rootThreadId: "old", parentThreadId: "old", relationshipToParent: "subagent" },
    }),
    thread("archived", { archivedAt: at }),
  ];
  const project = (rows) => sidebarProjection("e", projects, rows, tracker, at);
  try {
    const view = project(threads);
    assert.deepEqual(view.active, ["new", "old"]);
    assert.deepEqual(view.working, ["working-new", "working"]);
    assert.deepEqual(new Set(view.combined), new Set(["old", "new", "working", "working-new"]));
    assert.deepEqual(view.pinned, ["pinned"]);
    assert.deepEqual(view.settled, ["settled"]);
    assert.deepEqual(view.snoozed, ["snoozed"]);
    assert.deepEqual(
      view.groups.map((g) => g.members),
      [["p", "checkout"], ["other"]],
    );
    assert.equal(view.groups[0].title, "Repo");
    const failed = project(
      threads.map((t) => (t.id === "working" ? { ...t, status: "failed", activeRunId: null } : t)),
    );
    assert.equal(failed.active[0], "working");
    assert.ok(!failed.working.includes("working"));
    const woke = sidebarProjection("e", projects, threads, tracker, "2100-01-01T00:00:00.000Z");
    assert.ok(woke.settled.includes("snoozed"));
  } finally {
    tracker.observe(null);
  }
});

test("repository-only enrichment and stale removals preserve the active thread directory", async () => {
  const project = (id) => ({ id, title: id, workspaceRoot: "/" + id, repositoryIdentity: null });
  const p = project("p"),
    q = project("q");
  const initial = { projects: [p, q], threads: [thread("visible")], snapshotSequence: 10 };
  let receive;
  const updated = Promise.withResolvers();
  const errors = [];
  const stop = watchSidebar({
    initial,
    rpc: async (method, _input, callback) => {
      if (method === "orchestration.subscribeShell") receive = callback;
    },
    update: (value) => {
      if (value.groups.length === 1) updated.resolve(value);
    },
    unavailable: () => errors.push("unavailable"),
  });
  try {
    const repositoryIdentity = {
      canonicalKey: "example/repo",
      displayName: "Repo",
      locator: {
        source: "git-remote",
        remoteName: "origin",
        remoteUrl: "https://example.invalid/repo",
      },
    };
    receive({
      kind: "snapshot",
      resolvedRepositoryIdentityRoots: ["/p", "/q"],
      snapshot: {
        projects: [
          { ...p, repositoryIdentity },
          { ...q, repositoryIdentity },
        ],
        threads: [],
        archivedThreads: [],
        snapshotSequence: 30,
      },
    });
    receive({ kind: "thread.removed", location: "active", sequence: 9, threadId: "visible" });
    const view = await updated.promise;
    assert.deepEqual(errors, []);
    assert.deepEqual(view.combined, ["visible"]);
    assert.deepEqual(view.groups[0].members, ["p", "q"]);
  } finally {
    stop();
  }
});
