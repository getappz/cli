import {
  pinOrderKeyBetween,
  sortPinnedThreadsByOrderKey,
} from "../../packages/client-runtime/src/state/threadSort.ts";
import { effectiveSnoozed } from "../../packages/client-runtime/src/state/threadSettled.ts";

export function pinnedRows(threads, now = new Date().toISOString()) {
  return sortPinnedThreadsByOrderKey(
    threads.filter(
      (t) => t.pinnedAt != null && t.settledOverride !== "settled" && !effectiveSnoozed(t, { now }),
    ),
  ).map(({ id, title, projectId }) => ({ id, title, projectId }));
}

export async function togglePin(request, requestId, canOperate, readShell, rpc) {
  if (
    !canOperate ||
    !request ||
    typeof request.pinned !== "boolean" ||
    typeof requestId !== "string" ||
    !/^[a-zA-Z0-9_-]{1,128}$/.test(requestId)
  )
    throw Error("Invalid pin change.");
  const { threads } = await readShell();
  const thread = threads.find(
    (t) => t.id === request.threadId && t.projectId === request.projectId,
  );
  if (!thread || Boolean(thread.pinnedAt) !== request.pinned) throw Error("Pin changed.");
  const cmd = {
    type: request.pinned ? "thread.unpin" : "thread.pin",
    threadId: thread.id,
    commandId: "native-pin-" + requestId,
  };
  if (!request.pinned) {
    const keys = threads
      .filter((t) => t.pinnedAt && t.pinOrderKey != null)
      .map((t) => t.pinOrderKey)
      .sort();
    const key = pinOrderKeyBetween(null, keys[0] ?? null);
    if (key != null) cmd.orderKey = key;
  }
  await rpc("orchestration.dispatchCommand", cmd);
}
