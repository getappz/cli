import {
  type EnvironmentId,
  OrchestrationV2ThreadShellJson,
  type OrchestrationProjectShell,
} from "@t3tools/contracts";
import * as Schema from "effect/Schema";
import { threadKey } from "./entities.ts";
import { presentThreadShell } from "./models.ts";
import {
  deriveLogicalProjectKeyFromSettings,
  deriveProjectGroupLabel,
  selectGroupDefaultProject,
} from "./projectGrouping.ts";
import {
  createInboxReturnTracker,
  sortInboxThreadsByReturn,
  sortWorkingThreadsBySend,
} from "./threadInbox.ts";
import { effectiveSnoozed } from "./threadSettled.ts";
import {
  isShownUnderParent,
  movedThreadCopyKeys,
  pendingSubagentRequestsByThread,
} from "./threadShell.ts";
import {
  sortActiveThreadsByOrderKey,
  sortPinnedThreadsByOrderKey,
  sortSettledThreads,
} from "./threadSort.ts";

const decode = Schema.decodeUnknownSync(OrchestrationV2ThreadShellJson);
// A live shell delta replaces one row. Reuse validated rows across projections.
const decoded = new WeakMap<object, OrchestrationV2ThreadShellJson>();
function decodeRow(row: unknown): OrchestrationV2ThreadShellJson {
  if (typeof row !== "object" || row === null) return decode(row);
  const prior = decoded.get(row);
  if (prior) return prior;
  const result = decode(row);
  decoded.set(row, result);
  return result;
}
export function sidebarProjection(
  environmentId: EnvironmentId,
  projects: readonly OrchestrationProjectShell[],
  encoded: readonly unknown[],
  tracker: ReturnType<typeof createInboxReturnTracker>,
  now: string,
) {
  const raw = encoded.map(decodeRow).filter((t) => !t.archivedAt && !t.deletedAt);
  const requests = pendingSubagentRequestsByThread(raw);
  const scoped = raw.map((t) => {
    const request = requests.get(t.id);
    return presentThreadShell(
      environmentId,
      t,
      request === "user_only_input" ? "user_input" : request,
    );
  });
  const ids = new Set(scoped.map((t) => t.id));
  const key = (t: (typeof scoped)[number]) => threadKey({ environmentId, threadId: t.id });
  const delegated = new Set(
    scoped
      .filter(
        (t) =>
          t.delegatedFrom?.environmentId === environmentId && ids.has(t.delegatedFrom.threadId),
      )
      .map(key),
  );
  const listed = scoped.filter(
    (t) => !isShownUnderParent({ environmentId, threadId: t.id }, t.lineage, delegated),
  );
  const moved = movedThreadCopyKeys(listed);
  const observed = tracker.observe(scoped);
  const active: typeof scoped = [],
    working: typeof scoped = [],
    pinned: typeof scoped = [],
    settled: typeof scoped = [],
    snoozed: typeof scoped = [];
  for (const t of listed) {
    if (moved.has(key(t))) continue;
    if (effectiveSnoozed(t, { now })) snoozed.push(t);
    else if (t.settledOverride === "settled") settled.push(t);
    else if (t.pinnedAt) pinned.push(t);
    else if (observed.isWorking(t)) working.push(t);
    else active.push(t);
  }
  const groups = new Map<string, OrchestrationProjectShell[]>();
  for (const project of projects) {
    const group = deriveLogicalProjectKeyFromSettings(
      { ...project, environmentId },
      { sidebarProjectGroupingMode: "repository", sidebarProjectGroupingOverrides: {} },
      { groupScratchProjects: true },
    );
    const members = groups.get(group);
    if (members) members.push(project);
    else groups.set(group, [project]);
  }
  const rowIds = (rows: typeof scoped) => rows.map((t) => t.id);
  snoozed.sort((a, b) => Date.parse(a.snoozedUntil!) - Date.parse(b.snoozedUntil!));
  return {
    groups: [...groups].map(([groupKey, members]) => {
      const project = selectGroupDefaultProject(members)!;
      return {
        id: project.id,
        title: deriveProjectGroupLabel({ groupKey, representative: project, members }),
        members: members.map((p) => p.id),
      };
    }),
    active: rowIds(sortInboxThreadsByReturn(active, observed.returnedAt)),
    combined: rowIds(sortActiveThreadsByOrderKey([...active, ...working])),
    working: rowIds(sortWorkingThreadsBySend(working)),
    pinned: rowIds(sortPinnedThreadsByOrderKey(pinned)),
    settled: rowIds(sortSettledThreads(settled)),
    snoozed: rowIds(snoozed),
    wakeAt: snoozed[0]?.snoozedUntil ?? null,
  };
}
export { createInboxReturnTracker };
