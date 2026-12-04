function row({ id, role, text, streaming, attachments }) {
  const images = (attachments ?? [])
    .filter((attachment) => attachment.type === "image")
    .map(({ id, name, mimeType, sizeBytes }) => ({ id, name, mimeType, sizeBytes }));
  return { id, role, text, streaming, ...(images.length ? { attachments: images } : {}) };
}

export function transcriptStream(threadId, signal, publish) {
  const messages = new Map();
  let sequence = -1;
  let queued = false;
  const receive = (item) => {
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
      const message = row(item.event.payload);
      const prior = messages.get(message.id);
      if (
        prior &&
        prior.text === message.text &&
        prior.role === message.role &&
        prior.streaming === message.streaming &&
        JSON.stringify(prior.attachments) === JSON.stringify(message.attachments)
      )
        return;
      messages.set(message.id, message);
    }
    if (queued) return;
    queued = true;
    queueMicrotask(() => {
      queued = false;
      if (!signal.aborted) publish([...messages.values()]);
    });
  };
  receive.image = (messageId, attachmentId) =>
    messages.get(messageId)?.attachments?.find((attachment) => attachment.id === attachmentId);
  return receive;
}
