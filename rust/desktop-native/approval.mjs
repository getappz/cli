import * as NodeCrypto from "node:crypto";

const kinds = new Set(["command", "file-read", "file-change", "mcp-elicitation", "permission"]);
const defaults = [
  { decision: "cancel", label: "Cancel" },
  { decision: "decline", label: "Decline" },
  { decision: "acceptForSession", label: "Always allow this session" },
  { decision: "accept", label: "Approve" },
];
const decisions = new Set([...defaults.map((o) => o.decision), "acceptAlways"]);

export function approvalLocks() {
  return { owners: new Map(), change: new EventTarget() };
}

export function approvalStream(threadId, signal, canOperate, publish, locks = approvalLocks()) {
  const locked = () => locks.owners.get(threadId);
  locks.change.addEventListener(threadId, () => publish(rows()), { signal });
  function unlock(id) {
    const group = locked();
    if (group?.delete(id) && !group.size) locks.owners.delete(threadId);
  }
  const requests = new Map(),
    items = new Map();
  let records = new Map(),
    sequence = -1;
  function rows() {
    return [...records.values()].map(({ row }) => ({
      ...row,
      canRespond: row.canRespond && !locked()?.has(row.requestId),
    }));
  }
  function rebuild() {
    const next = new Map();
    for (const req of requests.values()) {
      const item = items.get(req.id);
      const cap = req.responseCapability;
      const options = (item?.options ?? defaults).filter((o) => decisions.has(o.decision));
      const row = {
        requestId: req.id,
        requestKind: req.kind,
        detail: item?.prompt,
        reason: item?.reason,
        appName: item?.appName,
        fullAccessOverride: item?.fullAccessOverride,
        pushHooks: item?.pushHooks,
        options,
        responseCapability: cap.type === "live" ? "live" : "not_resumable",
        supportsFeedback: cap.type === "live" && cap.supportsFeedback === true,
        canRespond:
          canOperate && cap.type === "live" && options.length > 0 && item?.requestKind === req.kind,
      };
      const key = JSON.stringify([row, req.nodeId, req.nativeRequestRef, cap, item?.id]);
      const prev = records.get(req.id);
      next.set(
        req.id,
        prev?.key === key ? prev : { key, row: { ...row, version: NodeCrypto.randomUUID() } },
      );
    }
    const changed =
      records.size !== next.size || [...next].some(([id, entry]) => records.get(id) !== entry);
    records = next;
    return changed;
  }
  function rememberRequest(r) {
    if (r.status === "pending" && kinds.has(r.kind)) requests.set(r.id, r);
    else {
      requests.delete(r.id);
      unlock(r.id);
    }
  }
  function rememberItem(item) {
    if (item.type === "approval_request" && item.threadId === threadId)
      items.set(item.requestId, item);
  }
  function receive(item) {
    if (signal.aborted) return;
    if (item.kind === "snapshot") {
      if (item.projection.thread.id !== threadId || item.snapshotSequence < sequence) return;
      sequence = item.snapshotSequence;
      requests.clear();
      items.clear();
      item.projection.runtimeRequests.forEach(rememberRequest);
      for (const id of locked()?.keys() ?? []) if (!requests.has(id)) unlock(id);
      item.projection.turnItems.forEach(rememberItem);
    } else {
      if (
        item.kind !== "event" ||
        item.event.threadId !== threadId ||
        sequence < 0 ||
        item.sequence <= sequence
      )
        return;
      sequence = item.sequence;
      const { type, payload } = item.event;
      if (type === "runtime-request.updated") rememberRequest(payload);
      else if (type === "turn-item.updated" && payload.type === "approval_request")
        rememberItem(payload);
      else return;
    }
    if (rebuild() || item.kind === "snapshot") publish(rows());
  }
  async function respond(value, dispatch) {
    const rec = records.get(value?.approvalId);
    if (
      signal.aborted ||
      !rec ||
      rec.row.version !== value.version ||
      !rec.row.canRespond ||
      locked()?.has(value.approvalId)
    )
      throw Error("This approval is no longer available to answer.");
    const { decision, feedback } = value;
    if (!rec.row.options.some((o) => o.decision === decision))
      throw Error("This decision was not offered.");
    if (
      feedback !== undefined &&
      (decision !== "decline" ||
        !rec.row.supportsFeedback ||
        typeof feedback !== "string" ||
        !feedback.trim())
    )
      throw Error("This approval does not accept that feedback.");
    const lock = Symbol();
    if (!locked()) locks.owners.set(threadId, new Map());
    locked().set(value.approvalId, lock);
    locks.change.dispatchEvent(new Event(threadId));
    try {
      await dispatch({
        type: "runtime-request.respond",
        commandId: NodeCrypto.randomUUID(),
        threadId,
        requestId: value.approvalId,
        decision,
        ...(feedback === undefined ? {} : { feedback: feedback.trim() }),
      });
    } catch (error) {
      if (locked()?.get(value.approvalId) === lock) {
        unlock(value.approvalId);
        locks.change.dispatchEvent(new Event(threadId));
      }
      throw error;
    }
  }
  return { receive, respond, rows, ready: () => sequence >= 0 };
}

function requestingChildren(threads, parentId, includeQuestions) {
  const children = new Map();
  for (const t of threads) {
    if (
      t.archivedAt ||
      !t.lineage?.parentThreadId ||
      !(t.lineage.sideChat || t.lineage.relationshipToParent === "subagent")
    )
      continue;
    const parent = t.lineage.parentThreadId;
    if (!children.has(parent)) children.set(parent, []);
    children.get(parent).push(t);
  }
  const seen = new Set([parentId]),
    result = new Map();
  for (const parent of seen) {
    for (const t of children.get(parent) ?? []) {
      if (seen.has(t.id)) continue;
      seen.add(t.id);
      const live =
        t.activityRunStatus !== undefined
          ? t.activityRunStatus !== null
          : ["preparing", "starting", "running", "waiting"].includes(t.status);
      if (
        (kinds.has(t.pendingRuntimeRequest?.kind) ||
          (includeQuestions && t.pendingRuntimeRequest?.kind === "user_input")) &&
        (t.lineage.sideChat || (live && t.creationSource !== "provider"))
      )
        result.set(t.id, t.title);
    }
  }
  return result;
}

export function approvalWorkspace(
  thread,
  signal,
  canOperate,
  publish,
  rpc,
  report,
  locks = approvalLocks(),
  observeThread,
  observeSelectedShell,
) {
  const children = new Map();
  const shells = new Map();
  let redirect;
  const output = () => {
    if (signal.aborted) return;
    const own = selected
      .rows()
      .map((r) => ({ ...r, ownerThreadId: thread.id, ownerTitle: thread.title }));
    for (const [id, child] of children)
      for (const r of child.stream.rows())
        own.push({ ...r, ownerThreadId: id, ownerTitle: child.title });
    publish(own);
  };
  const selected = approvalStream(thread.id, signal, canOperate, output, locks);
  function observe(id, title, signal, stream) {
    const other = observeThread?.(id, title, signal);
    return other
      ? (item) => {
          stream.receive(item);
          other(item);
        }
      : stream.receive;
  }
  const receive = observe(thread.id, thread.title, signal, selected);
  function release() {
    for (const child of children.values()) child.abort.abort();
    children.clear();
  }
  signal.addEventListener("abort", release, { once: true });
  function syncChildren(item) {
    if (signal.aborted) return;
    if (item.kind === "snapshot") {
      // Repository enrichment contains only project metadata and an empty thread list.
      if (item.resolvedRepositoryIdentityRoots !== undefined) return;
      shells.clear();
      for (const t of item.snapshot.threads) shells.set(t.id, t);
      observeSelectedShell?.(shells.get(thread.id) ?? null);
    } else if (item.kind === "thread.updated") {
      const t = item.thread;
      const old = shells.get(t.id);
      if (t.id === thread.id) observeSelectedShell?.(item.location === "active" ? t : null);
      if (item.location === "active") shells.set(t.id, t);
      else shells.delete(t.id);
      if (!old?.lineage?.parentThreadId && !t.lineage?.parentThreadId) return;
      if (
        item.location === "active" &&
        old &&
        old.title === t.title &&
        old.pendingRuntimeRequest?.kind === t.pendingRuntimeRequest?.kind &&
        old.lineage?.parentThreadId === t.lineage?.parentThreadId &&
        old.lineage?.sideChat === t.lineage?.sideChat &&
        old.lineage?.relationshipToParent === t.lineage?.relationshipToParent &&
        old.creationSource === t.creationSource &&
        old.status === t.status &&
        old.activityRunStatus === t.activityRunStatus
      )
        return;
    } else if (item.kind === "thread.removed") {
      shells.delete(item.threadId);
      if (item.threadId === thread.id) observeSelectedShell?.(null);
    } else return;
    const wanted = requestingChildren(shells.values(), thread.id, Boolean(observeThread));
    let changed = false;
    for (const [id, child] of children)
      if (!wanted.has(id)) {
        child.abort.abort();
        children.delete(id);
        changed = true;
      }
    for (const [id, title] of wanted) {
      const old = children.get(id);
      if (old) {
        if (old.title !== title) {
          old.title = title;
          changed = true;
        }
        continue;
      }
      const abort = new AbortController();
      const stream = approvalStream(id, abort.signal, canOperate, output, locks);
      children.set(id, { abort, stream, title });
      const receiveChild = observe(id, title, abort.signal, stream);
      rpc("orchestration.subscribeThread", { threadId: id }, receiveChild, abort.signal).catch(
        (err) => {
          if (!abort.signal.aborted) {
            abort.abort();
            children.delete(id);
            output();
            report(err);
          }
        },
      );
    }
    if (changed) output();
  }
  rpc("orchestration.subscribeShell", {}, syncChildren, signal).catch((err) => {
    if (!signal.aborted) {
      release();
      observeSelectedShell?.(null);
      output();
      report(err);
    }
  });
  const dispatch = (cmd) => rpc("orchestration.dispatchCommand", cmd);
  function respond(value) {
    const owner = value?.ownerThreadId ?? thread.id;
    const stream = owner === thread.id ? selected : children.get(owner)?.stream;
    if (!stream) throw Error("The owner of this approval is no longer in view.");
    return stream.respond(value, dispatch);
  }
  const live = () => selected.rows().filter((r) => r.responseCapability === "live");
  const unchanged = (expected) => live().every((r) => expected.get(r.requestId) === r.version);
  async function declineAll(id, choices) {
    if (
      signal.aborted ||
      !Array.isArray(choices) ||
      !choices.length ||
      typeof id !== "string" ||
      !id
    )
      throw Error("Review the current approvals.");
    const expected = new Map(choices.map((r) => [r.approvalId, r.version]));
    if (
      expected.size !== choices.length ||
      live().length !== expected.size ||
      !unchanged(expected) ||
      live().some((r) => !r.canRespond || !r.options.some((o) => o.decision === "decline"))
    )
      throw Error("The pending approvals changed.");
    redirect = undefined;
    for (const choice of choices) {
      if (signal.aborted || !unchanged(expected)) throw Error("The pending approvals changed.");
      await selected.respond({ ...choice, decision: "decline" }, dispatch);
    }
    if (signal.aborted || !unchanged(expected)) throw Error("The pending approvals changed.");
    redirect = { id, expected };
  }
  function checkRedirect(id, consume) {
    const held = redirect;
    if (consume) redirect = undefined;
    if (signal.aborted || !held || held.id !== id || !unchanged(held.expected))
      throw Error("Review the current approvals.");
  }
  function guardSend(afterDeclines, consume = true) {
    if (afterDeclines !== undefined) return checkRedirect(afterDeclines, consume);
    if (!selected.ready() || live().length) throw Error("Review this thread's pending approvals.");
  }
  return { receive, respond, declineAll, guardSend };
}
