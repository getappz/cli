import * as NodeAssert from "node:assert/strict";
import * as NodeTest from "node:test";
import { openProject, reopenThread } from "./projects.mjs";

NodeTest.test(
  "project paths use the destination platform and restore an archived project",
  async () => {
    const mutations = [];
    const rpc = async (method, value) => {
      if (method === "server.getConfig") return { environment: { platform: { os: "linux" } } };
      NodeAssert.equal(method, "projects.mutate");
      mutations.push(value);
    };
    const open = (path, root, projects) =>
      openProject({ path, requestId: "sample" }, root, projects, rpc);
    await NodeAssert.rejects(open("./child", null, []), /active project/);
    await NodeAssert.rejects(open("C:\\\\test", null, []), /only supported on Windows/);
    const existing = { id: "existing", workspaceRoot: "/work/child" };
    NodeAssert.equal(await open("./child", "/work", [existing]), "existing");
    NodeAssert.deepEqual(mutations, []);
    await open("./child", "/work", [{ ...existing, archivedAt: "2026-01-01" }]);
    NodeAssert.equal(mutations[0].archived, false);
    NodeAssert.equal(await open("./new", "/work", []), "native-project-sample");
    NodeAssert.equal(mutations[1].workspaceRoot, "/work/new");
    NodeAssert.equal(mutations[1].title, "new");
  },
);

NodeTest.test("reopening a project selects the most recent active thread or starts a draft", () => {
  const base = {
    projectId: "p",
    archivedAt: null,
    createdAt: "2026-01-01",
    updatedAt: "2026-01-01",
  };
  const recent = { ...base, id: "b", latestUserMessageAt: "2026-02-01" };
  const threads = [{ ...base, id: "a" }, recent, { ...recent, id: "z", archivedAt: "2026-03-01" }];
  NodeAssert.equal(reopenThread(threads, "p"), "b");
  NodeAssert.equal(reopenThread([{ ...recent, settledOverride: "settled" }], "p"), null);
  NodeAssert.equal(reopenThread(threads, "elsewhere"), null);
});
