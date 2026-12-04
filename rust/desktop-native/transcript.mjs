function row({ id, role, text, streaming }) {
  return { id, role, text, streaming };
}

export function transcriptStream(threadId, signal, publish) {
  const messages = new Map();
  let sequence = -1;
  let queued = false;
  return (item) => {
    if (signal.aborted) return;
    if (item.kind === "snapshot") {
      if (item.projection.thread.id !== threadId || item.snapshotSequence < sequence) return;
      sequence = item.snapshotSequence;
      messages.clear();
      for (const message of item.projection.messages) messages.set(message.id, row(message));
    } else {
      if (
        item.kind !== "event" ||
        item.event.threadId !== threadId ||
        item.event.type !== "message.updated" ||
        sequence < 0 ||
        item.sequence <= sequence
      )
        return;
      sequence = item.sequence;
      const message = item.event.payload;
      const prior = messages.get(message.id);
      if (
        prior &&
        prior.text === message.text &&
        prior.role === message.role &&
        prior.streaming === message.streaming
      )
        return;
      messages.set(message.id, row(message));
    }
    if (queued) return;
    queued = true;
    queueMicrotask(() => {
      queued = false;
      if (!signal.aborted) publish([...messages.values()]);
    });
  };
}
