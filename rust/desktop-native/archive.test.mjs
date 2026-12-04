import * as NodeAssert from "node:assert/strict";
import * as NodeTest from "node:test";
import { archiveEligible, archiveService } from "./archive.mjs";

const assert = NodeAssert;
const { test } = NodeTest;

const active = {
  id: "t",
  projectId: "p",
  title: "Draft",
  latestRunId: "run",
  activeRunId: null,
  status: "idle",
  archivedAt: null,
};
const archived = { ...active, archivedAt: "2026-01-01" };
const project = { id: "p", title: "Project" };
test("archive uses the desktop runtime summary, including queued work and delegated waits", () => {
  for (const status of ["preparing", "starting", "running"])
    assert.equal(archiveEligible({ ...active, status }), false);
  assert.equal(archiveEligible({ ...active, status: "queued", activeRunId: "r" }), false);
  assert.equal(archiveEligible({ ...active, status: "queued" }), true);
  assert.equal(archiveEligible({ ...active, status: "waiting" }), true);
  assert.equal(archiveEligible({ ...active, status: "idle", activityRunStatus: "running" }), false);
  assert.equal(
    archiveEligible({
      ...active,
      status: "running",
      pendingBackgroundTasks: [{ kind: "subagent" }],
    }),
    true,
  );
});

test("archive and restore each revalidate the submitted scope and operation", async () => {
  const commands = [];
  const rpc = async (type, value) => {
    if (type === "orchestration.getArchivedShellSnapshot")
      return { projects: [project], threads: [archived] };
    assert.equal(type, "orchestration.dispatchCommand");
    commands.push(value);
  };
  const shell = async () => ({ projects: [project], threads: [active] });
  const service = archiveService(true, shell, rpc);
  const scope = { threadId: "t", projectId: "p", title: "Draft" };
  for (const bad of [
    { ...scope, projectId: "z" },
    { ...scope, title: "Changed" },
  ])
    await assert.rejects(service.change("archiveThread", bad));
  await assert.rejects(archiveService(false, shell, rpc).change("archiveThread", scope));
  await assert.rejects(service.change("restoreThread", { ...scope, archivedAt: "old" }));
  await service.change("archiveThread", scope);
  await service.change("restoreThread", { ...scope, archivedAt: archived.archivedAt });
  assert.deepEqual(
    commands.map(({ type, threadId }) => [type, threadId]),
    [
      ["thread.archive", "t"],
      ["thread.unarchive", "t"],
    ],
  );
  assert.notEqual(commands[0].commandId, commands[1].commandId);
});

test("an action already in flight cannot mutate the target a second time", async () => {
  let finish,
    dispatched = 0;
  const rpc = () => {
    dispatched++;
    return new Promise((resolve) => {
      finish = resolve;
    });
  };
  const service = archiveService(
    true,
    async () => ({ projects: [project], threads: [active] }),
    rpc,
  );
  const scope = { threadId: "t", projectId: "p", title: "Draft" };
  const first = service.change("archiveThread", scope);
  await assert.rejects(service.change("archiveThread", scope));
  assert.equal(dispatched, 1);
  finish();
  await first;
});
