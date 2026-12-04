import * as NodeCrypto from "node:crypto";

const { randomUUID } = NodeCrypto;

// Matches shellRuntime and threadRuntimeCanArchive in client-runtime/state/models.ts.
export function archiveEligible(thread) {
  if (thread.latestRunId === null) return true;
  const held = thread.pendingBackgroundTasks?.some(
    (task) => task.awaited === true || task.kind === "subagent" || task.kind === "background_task",
  );
  const status =
    held && thread.status !== "failed" ? "idle" : (thread.activityRunStatus ?? thread.status);
  if (status === "queued") return thread.activeRunId === null;
  return !["preparing", "starting", "running"].includes(status);
}

export function archiveService(canOperate, readShell, rpc) {
  const pending = new Set();
  async function list() {
    const { projects, threads } = await rpc("orchestration.getArchivedShellSnapshot", {});
    const names = new Map(projects.map((project) => [project.id, project.title]));
    return threads
      .filter((thread) => thread.archivedAt && !thread.deletedAt && names.has(thread.projectId))
      .map(({ id: threadId, projectId, title, archivedAt }) => ({
        threadId,
        projectId,
        title,
        archivedAt,
        projectTitle: names.get(projectId),
      }))
      .sort(
        (a, b) =>
          a.projectTitle.localeCompare(b.projectTitle) ||
          a.projectId.localeCompare(b.projectId) ||
          b.archivedAt.localeCompare(a.archivedAt) ||
          b.threadId.localeCompare(a.threadId),
      );
  }
  async function change(type, target) {
    if (
      !canOperate ||
      !target ||
      typeof target.threadId !== "string" ||
      !target.threadId ||
      pending.has(target.threadId)
    )
      throw Error("The thread action is unavailable.");
    const { threadId, projectId, title } = target;
    pending.add(threadId);
    try {
      if (type === "archiveThread") {
        const { threads } = await readShell();
        const thread = threads.find((t) => t.id === threadId);
        if (
          !thread ||
          thread.archivedAt ||
          thread.projectId !== projectId ||
          thread.title !== title ||
          !archiveEligible(thread)
        )
          throw Error("This thread changed or is running.");
      } else if (type === "restoreThread") {
        const row = (await list()).find((t) => t.threadId === threadId);
        if (
          !row ||
          row.projectId !== projectId ||
          row.title !== title ||
          row.archivedAt !== target.archivedAt
        )
          throw Error("This archive entry changed.");
      } else throw Error("Unrecognized archive operation.");
      await rpc("orchestration.dispatchCommand", {
        type: type === "archiveThread" ? "thread.archive" : "thread.unarchive",
        commandId: randomUUID(),
        threadId,
      });
    } finally {
      pending.delete(threadId);
    }
  }
  return { list, change };
}
