import {
  buildProposedPlanMarkdownFilename,
  collapsedPlanMarkdown,
  proposedPlanTitle,
  normalizePlanMarkdownForExport,
  stripDisplayedPlanMarkdown,
} from "../../packages/shared/src/proposedPlanText.ts";

function row({ id, role, text, streaming, attachments }) {
  const images = (attachments ?? [])
    .filter((attachment) => attachment.type === "image")
    .map(({ id, name, mimeType, sizeBytes }) => ({ id, name, mimeType, sizeBytes }));
  return { id, role, text, streaming, ...(images.length ? { attachments: images } : {}) };
}

export function transcriptStream(threadId, signal, publish) {
  const messages = new Map();
  const times = new Map();
  const ordinals = new Map();
  const plans = new Map();
  const planStatus = new Map();
  function updateItem(item) {
    if (item.threadId !== threadId) return false;
    if (item.messageId) ordinals.set(item.messageId, item.ordinal);
    if (item.type !== "proposed_plan") return false;
    times.set(item.id, Date.parse(item.startedAt ?? item.updatedAt));
    ordinals.set(item.id, item.ordinal);
    const text = item.markdown;
    plans.set(item.id, {
      id: item.id,
      planId: item.planId,
      text,
      filename: buildProposedPlanMarkdownFilename(text),
      title: proposedPlanTitle(text) ?? "Proposed plan",
      body: stripDisplayedPlanMarkdown(text),
      preview:
        text.length > 900 || text.split("\n").length > 20
          ? (collapsedPlanMarkdown(text, 10) ?? "Plan preview unavailable.")
          : null,
    });
    return true;
  }
  function rows() {
    const result = [...messages.values()];
    if (!plans.size) return result;
    for (const item of plans.values()) {
      result.push({
        id: item.id,
        role: "plan",
        text: item.text,
        planTitle: item.title,
        planFilename: item.filename,
        planBody: item.body,
        planPreview: item.preview,
        streaming: false,
        planStatus: planStatus.get(item.planId) ?? "active",
      });
    }
    return result.sort((left, right) => {
      const a = ordinals.get(left.id);
      const b = ordinals.get(right.id);
      const byTime = times.get(left.id) - times.get(right.id);
      return byTime || (a !== undefined && b !== undefined ? a - b : 0);
    });
  }
  let sequence = -1;
  let queued = false;
  const receive = (item) => {
    if (signal.aborted) return;
    if (item.kind === "snapshot") {
      if (item.projection.thread.id !== threadId || item.snapshotSequence < sequence) return;
      sequence = item.snapshotSequence;
      messages.clear();
      times.clear();
      ordinals.clear();
      plans.clear();
      planStatus.clear();
      for (const message of item.projection.messages) {
        messages.set(message.id, row(message));
        times.set(message.id, Date.parse(message.createdAt));
      }
      for (const plan of item.projection.plans ?? []) {
        if (plan.threadId === threadId && plan.kind === "proposed_plan")
          planStatus.set(plan.id, plan.status);
      }
      for (const turnItem of item.projection.turnItems ?? []) updateItem(turnItem);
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
      if (type === "turn-item.updated") {
        if (!updateItem(payload)) return;
      } else if (
        type === "plan.updated" &&
        payload.kind === "proposed_plan" &&
        payload.threadId === threadId
      ) {
        planStatus.set(payload.id, payload.status);
      } else if (type === "message.updated") {
        times.set(payload.id, Date.parse(payload.createdAt));
        const message = row(payload);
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
      } else {
        return;
      }
    }
    if (queued) return;
    queued = true;
    queueMicrotask(() => {
      queued = false;
      if (!signal.aborted) publish(rows());
    });
  };
  receive.planContents = (id) =>
    plans.has(id) ? normalizePlanMarkdownForExport(plans.get(id).text) : undefined;
  receive.image = (messageId, attachmentId) =>
    messages.get(messageId)?.attachments?.find((attachment) => attachment.id === attachmentId);
  return receive;
}
