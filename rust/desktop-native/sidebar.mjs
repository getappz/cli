import {
  createInboxReturnTracker,
  sidebarProjection,
} from "../../packages/client-runtime/src/state/sidebarProjection.ts";

import { mergeShellSnapshotProjects } from "../../packages/client-runtime/src/state/shellReducer.ts";

// The HTTP snapshot includes ISO dates; the JSON RPC stream uses the same encoding.
export function watchSidebar({ rpc, initial, update, unavailable }) {
  const abort = new AbortController();
  const tracker = createInboxReturnTracker();
  let projects = new Map(initial.projects.map((p) => [p.id, p]));
  let threads = new Map(initial.threads.map((t) => [t.id, t]));
  let snapshotSequence = initial.snapshotSequence ?? 0;
  let environmentId = "local";
  let timer, wake;
  let previous;
  function render() {
    clearTimeout(timer);
    clearTimeout(wake);
    timer = undefined;
    if (abort.signal.aborted) return;
    const active = [...projects.values()].filter((p) => !p.archivedAt);
    const projectIds = new Set(active.map((p) => p.id));
    const rows = [...threads.values()].filter(
      (t) => !t.deletedAt && !t.archivedAt && projectIds.has(t.projectId),
    );
    try {
      const result = sidebarProjection(
        environmentId,
        active,
        rows,
        tracker,
        new Date().toISOString(),
      );
      if (result.wakeAt)
        wake = setTimeout(
          render,
          Math.min(2147483647, Math.max(1, Date.parse(result.wakeAt) - Date.now())),
        );
      const value = {
        ...result,
        rows: rows.map(({ id, projectId, title, pinnedAt }) => ({
          id,
          projectId,
          title,
          pinned: !!pinnedAt,
        })),
      };
      const serialized = JSON.stringify(value);
      if (serialized !== previous) {
        previous = serialized;
        update(value, { projects: active, threads: rows, snapshotSequence });
      }
    } catch {
      previous = undefined;
      unavailable();
    }
  }
  function schedule() {
    if (!abort.signal.aborted && timer === undefined) timer = setTimeout(render, 25);
  }
  function receive(item) {
    if (item.sequence !== undefined) {
      if (item.sequence <= snapshotSequence) return;
      snapshotSequence = item.sequence;
    }
    switch (item.kind) {
      case "snapshot":
        {
          const enrichment = item.resolvedRepositoryIdentityRoots;
          if (enrichment === undefined && item.snapshot.snapshotSequence < snapshotSequence) return;
          const next = mergeShellSnapshotProjects(
            {
              projects: [...projects.values()],
              threads: [...threads.values()],
              archivedThreads: [],
              snapshotSequence,
            },
            item.snapshot,
            enrichment === undefined ? undefined : { resolvedRepositoryIdentityRoots: enrichment },
          );
          projects = new Map(next.projects.map((p) => [p.id, p]));
          if (enrichment === undefined) {
            threads = new Map(next.threads.map((t) => [t.id, t]));
            snapshotSequence = next.snapshotSequence;
          }
        }
        break;
      case "project.updated":
        {
          const prior = projects.get(item.project.id);
          const project = item.project;
          projects.set(
            project.id,
            project.repositoryIdentity == null &&
              prior?.repositoryIdentity != null &&
              prior.workspaceRoot === project.workspaceRoot
              ? { ...project, repositoryIdentity: prior.repositoryIdentity }
              : project,
          );
        }
        break;
      case "project.removed":
        projects.delete(item.projectId);
        break;
      case "thread.updated":
        if (item.location === "active") threads.set(item.thread.id, item.thread);
        else threads.delete(item.thread.id);
        break;
      case "thread.removed":
        threads.delete(item.threadId);
        break;
      default:
        return;
    }
    schedule();
  }
  const unsubscribe = tracker.subscribe(schedule);
  render();
  void rpc("server.getConfig", {}, undefined, abort.signal)
    .then((config) => {
      if (config?.environment?.environmentId) {
        environmentId = config.environment.environmentId;
        schedule();
      }
    })
    .catch(() => {});
  void rpc(
    "orchestration.subscribeShell",
    { afterSequence: initial.snapshotSequence },
    receive,
    abort.signal,
  ).catch(() => {
    if (!abort.signal.aborted) {
      clearTimeout(timer);
      clearTimeout(wake);
      abort.abort();
      unavailable();
    }
  });
  return () => {
    abort.abort();
    unsubscribe();
    tracker.observe(null);
    clearTimeout(timer);
    clearTimeout(wake);
  };
}
