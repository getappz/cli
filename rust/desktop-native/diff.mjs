// Read-only checkpoint requests for one subscribeThread selection.
export function checkpointChanges(threadId, signal, rpc, emit) {
  let sequence = -1;
  let latestRead = 0;
  const checkpoints = new Map();
  let turns = [];
  function remember(checkpoint) {
    if (
      checkpoint.runId != null &&
      Number.isSafeInteger(checkpoint.appRunOrdinal) &&
      checkpoint.appRunOrdinal >= 0
    ) {
      checkpoints.set(checkpoint.id, checkpoint.appRunOrdinal);
    } else {
      checkpoints.delete(checkpoint.id);
    }
  }
  function receive(item) {
    if (signal.aborted) return;
    if (item.kind === "snapshot") {
      if (item.projection.thread.id !== threadId || item.snapshotSequence < sequence) return;
      sequence = item.snapshotSequence;
      checkpoints.clear();
      for (const checkpoint of item.projection.checkpoints ?? []) remember(checkpoint);
    } else {
      if (
        sequence < 0 ||
        item.kind !== "event" ||
        item.event.threadId !== threadId ||
        item.sequence <= sequence ||
        item.event.type !== "checkpoint.captured"
      )
        return;
      sequence = item.sequence;
      remember(item.event.payload);
    }
    turns = [...new Set(checkpoints.values())].sort((a, b) => b - a);
    // Even an equal list may reflect a refreshed checkpoint for the same ordinal.
    latestRead++;
    emit("diffTurns", turns);
  }
  async function read(requestId, value) {
    if (signal.aborted || typeof requestId !== "string" || !requestId) return;
    const revision = ++latestRead;
    const { scope, turnCount, ignoreWhitespace } = value ?? {};
    if (
      !turns.includes(turnCount) ||
      (scope !== "turn" && scope !== "thread") ||
      (scope === "thread" && turnCount !== turns[0]) ||
      typeof ignoreWhitespace !== "boolean"
    ) {
      emit("diffResult", {
        requestId,
        error: "This checkpoint is unavailable. Select an available turn.",
      });
      return;
    }
    try {
      const full = scope === "thread";
      const fromTurnCount = full ? 0 : Math.max(0, turnCount - 1);
      const result = await rpc(
        full ? "orchestration.getFullThreadDiff" : "orchestration.getTurnDiff",
        {
          threadId,
          ...(full ? {} : { fromTurnCount }),
          toTurnCount: turnCount,
          ignoreWhitespace,
        },
      );
      if (signal.aborted || revision !== latestRead) return;
      if (
        result.threadId !== threadId ||
        result.fromTurnCount !== fromTurnCount ||
        result.toTurnCount !== turnCount ||
        typeof result.diff !== "string"
      )
        throw Error();
      emit("diffResult", { requestId, diff: result.diff, repositories: result.repositories ?? [] });
    } catch {
      if (!signal.aborted && revision === latestRead)
        emit("diffResult", {
          requestId,
          error:
            "Could not read this checkpoint diff. Check the connection and repository, then retry.",
        });
    }
  }
  return { receive, read };
}
