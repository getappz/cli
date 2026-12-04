import * as NodeTest from "node:test";
import * as NodeAssert from "node:assert/strict";

import { scratchProject } from "./scratch.mjs";

NodeTest.test("a read-only or unsupported server cannot create the scratch project", async () => {
  for (const canOperate of [false, true]) {
    const called = [];
    const availability = [];
    const scratch = scratchProject(
      async (method) => {
        called.push(method);
        return {};
      },
      canOperate,
      (value) => availability.push(value),
    );
    await scratch.probe();
    NodeAssert.deepEqual(availability, [{ available: false }]);
    NodeAssert.match((await scratch.open("readonly", () => [])).error, /unavailable/i);
    NodeAssert.deepEqual(called, canOperate ? ["server.getConfig"] : []);
  }
});

NodeTest.test(
  "scratch waits for the canonical shell project and serializes explicit starts",
  async () => {
    const called = [];
    const availability = [];
    const scratch = scratchProject(
      async (method, input) => {
        called.push([method, input]);
        return method === "server.getConfig"
          ? { scratchWorkspaceRoot: "/example/scratch" }
          : { projectId: "scratch" };
      },
      true,
      (value) => availability.push(value),
    );
    await scratch.probe();
    await scratch.probe();
    NodeAssert.deepEqual(availability, [{ available: true }]);
    let projectVisible;
    const shell = new Promise((resolve) => {
      projectVisible = resolve;
    });
    const opening = scratch.open("one", () => shell);
    NodeAssert.match((await scratch.open("two", () => [])).error, /progress/i);
    projectVisible([{ id: "normal" }, { id: "scratch" }]);
    NodeAssert.deepEqual(await opening, { requestId: "one", projectId: "scratch" });
    NodeAssert.deepEqual(called, [
      ["server.getConfig", {}],
      ["projects.ensureScratch", {}],
    ]);
  },
);

NodeTest.test("an uncertain opening reports failure and can be manually retried", async () => {
  const scratch = scratchProject(
    async (method) =>
      method === "server.getConfig"
        ? { scratchWorkspaceRoot: "/example/scratch" }
        : { projectId: "scratch" },
    true,
    () => {},
  );
  await scratch.probe();
  const failure = await scratch.open("first", () => []);
  NodeAssert.equal(failure.requestId, "first");
  NodeAssert.match(failure.error, /try again/i);
  NodeAssert.deepEqual(await scratch.open("retry", () => [{ id: "scratch" }]), {
    requestId: "retry",
    projectId: "scratch",
  });
});
