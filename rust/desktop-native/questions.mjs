import * as NodeCrypto from "node:crypto";

const optionValue = (option) => option.value ?? option.label.trim();
const selectionsRequired = (q) =>
  q.multiSelect && q.required === true && q.minSelections !== undefined;

function answerValue(q, answer) {
  if (Array.isArray(answer)) {
    if (
      !q.multiSelect ||
      new Set(answer).size !== answer.length ||
      answer.some((value) => !q.options.some((option) => optionValue(option) === value))
    )
      return;
    if (answer.length === 0) {
      if (q.required !== true) return answer;
    } else if (answer.length >= (q.minSelections ?? 1)) return answer;
    return;
  }
  if (typeof answer !== "string") return;
  if (!q.multiSelect && q.options.some((option) => optionValue(option) === answer)) return answer;
  if (q.required === false && q.options.length === 0 && answer === "") return answer;
  if (q.allowCustomAnswer === false || selectionsRequired(q)) return;
  return q.initialAnswer === undefined ? answer.trim() || undefined : answer;
}

export function normalizeAnswers(questions, answers, messageMode) {
  if (answers === null || typeof answers !== "object" || Array.isArray(answers)) return null;
  const keys = new Set(questions.map(({ id }) => id));
  if (Object.keys(answers).some((key) => !keys.has(key))) return null;
  const entries = [];
  for (const q of questions) {
    if (!Object.hasOwn(answers, q.id)) {
      if (q.required === false) continue;
      return null;
    }
    const value = answerValue(q, answers[q.id]);
    if (value === undefined) return null;
    if (messageMode && typeof value === "string" && !value.trim() && q.required !== false)
      return null;
    entries.push([q.id, value]);
  }
  if (messageMode && !entries.some(([, answer]) => Array.isArray(answer) || answer.trim()))
    return null;
  return Object.fromEntries(entries);
}

function supported(questions) {
  return (
    Array.isArray(questions) &&
    questions.length > 0 &&
    new Set(questions.map((q) => q.id)).size === questions.length &&
    questions.every(
      (q) =>
        Array.isArray(q.options) &&
        (selectionsRequired(q)
          ? q.options.length >= q.minSelections
          : q.required === false || q.options.length > 0 || q.allowCustomAnswer !== false),
    )
  );
}

export function questionLocks() {
  return { answering: new Map(), changed: new EventTarget() };
}

export function questionWorkspace(
  threadId,
  signal,
  canOperate,
  publish,
  dispatch,
  locks = questionLocks(),
) {
  const owners = new Map();
  const output = () => {
    if (signal.aborted) return;
    publish(
      [...owners.values()].flatMap(({ records }) =>
        [...records.values()].map(({ row, key }) =>
          locks.answering.has(key) ? { ...row, state: "sending" } : row,
        ),
      ),
    );
  };
  locks.changed.addEventListener("questions", output, { signal });

  function attach(ownerId, ownerTitle, ownerSignal) {
    const owner = { records: new Map(), ownerSignal };
    owners.set(ownerId, owner);
    ownerSignal.addEventListener(
      "abort",
      () => {
        if (owners.get(ownerId) === owner) {
          owners.delete(ownerId);
          output();
        }
      },
      { once: true },
    );
    const requests = new Map();
    const items = new Map();
    let sequence = -1;
    const forget = (id) => locks.answering.delete(JSON.stringify([ownerId, id]));
    const remember = (request) => {
      if (request.kind === "user_input" && request.status === "pending")
        requests.set(request.id, request);
      else {
        requests.delete(request.id);
        forget(request.id);
      }
    };
    function rebuild() {
      const next = new Map();
      for (const request of requests.values()) {
        const item = items.get(request.id);
        const capability = request.responseCapability?.type;
        const message = capability === "message";
        const questions = item?.questions ?? [];
        let state = "ready";
        if (!item) state = "details-unavailable";
        else if (capability === "not_resumable") state = "not-resumable";
        else if (
          !(capability === "live" || message) ||
          (item.responseMode === "message" && !message) ||
          !supported(questions)
        )
          state = "unsupported";
        else if (!canOperate) state = "read-only";
        const row = {
          requestId: request.id,
          ownerThreadId: ownerId,
          ownerTitle,
          questions,
          responseCapability: capability ?? "unknown",
          dismissible: message && state === "ready",
          state,
        };
        const signature = JSON.stringify([
          row,
          request.nodeId,
          request.nativeRequestRef,
          request.responseCapability,
          item?.id,
        ]);
        const previous = owner.records.get(request.id);
        next.set(
          request.id,
          previous?.signature === signature
            ? previous
            : {
                signature,
                key: JSON.stringify([ownerId, request.id]),
                row: { ...row, version: NodeCrypto.randomUUID() },
              },
        );
      }
      const changed =
        next.size !== owner.records.size ||
        [...next].some(([id, record]) => owner.records.get(id) !== record);
      owner.records = next;
      return changed;
    }
    function receive(item) {
      if (ownerSignal.aborted) return;
      if (item.kind === "snapshot") {
        if (item.projection.thread.id !== ownerId || item.snapshotSequence < sequence) return;
        sequence = item.snapshotSequence;
        requests.clear();
        items.clear();
        item.projection.runtimeRequests.forEach(remember);
        for (const [key, [previousOwner, id]] of locks.answering) {
          if (previousOwner === ownerId && !requests.has(id)) locks.answering.delete(key);
        }
        for (const turnItem of item.projection.turnItems) {
          if (turnItem.type === "user_input_request" && turnItem.threadId === ownerId)
            items.set(turnItem.requestId, turnItem);
        }
      } else {
        if (
          item.kind !== "event" ||
          sequence < 0 ||
          item.event.threadId !== ownerId ||
          item.sequence <= sequence
        )
          return;
        sequence = item.sequence;
        const { type, payload } = item.event;
        if (type === "runtime-request.updated") remember(payload);
        else if (
          type === "turn-item.updated" &&
          payload.type === "user_input_request" &&
          payload.threadId === ownerId
        )
          items.set(payload.requestId, payload);
        else return;
      }
      if (rebuild() || item.kind === "snapshot") output();
    }
    return receive;
  }

  async function respond(value, dismiss) {
    const owner = owners.get(value?.ownerThreadId);
    const record = owner?.records.get(value?.questionRequestId);
    if (
      !record ||
      signal.aborted ||
      owner.ownerSignal.aborted ||
      record.row.version !== value.version ||
      record.row.state !== "ready" ||
      locks.answering.has(record.key)
    )
      throw Error("This question cannot be answered from the current view.");
    const { row, key } = record;
    if (dismiss && !row.dismissible) throw Error("This question needs an answer.");
    const answers = dismiss
      ? null
      : normalizeAnswers(row.questions, value.answers, row.dismissible);
    if (!dismiss && answers === null) throw Error("Use the question’s offered answers.");
    locks.answering.set(key, [row.ownerThreadId, row.requestId]);
    locks.changed.dispatchEvent(new Event("questions"));
    try {
      await dispatch({
        type: dismiss ? "thread.user-input.dismiss" : "runtime-request.respond",
        commandId: NodeCrypto.randomUUID(),
        threadId: row.ownerThreadId,
        requestId: row.requestId,
        ...(dismiss ? {} : { answers }),
      });
    } catch (error) {
      locks.answering.delete(key);
      locks.changed.dispatchEvent(new Event("questions"));
      throw error;
    }
  }

  function guardSend() {
    const records = owners.get(threadId)?.records ?? [];
    for (const [, { row }] of records) {
      if (row.responseCapability === "live" || row.responseCapability === "message")
        throw Error("Answer the pending question before sending another message.");
    }
  }

  return { attach, respond, guardSend };
}
