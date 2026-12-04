import * as NodeAssert from "node:assert/strict";
import * as NodeTest from "node:test";
import { transcriptStream } from "./transcript.mjs";

const threadId = "selected";
const stamp = "2026-12-04T00:00:00.000Z";
const user = {
  id: "u",
  threadId,
  runId: null,
  nodeId: null,
  role: "user",
  text: "Hello",
  createdBy: "user",
  creationSource: "server",
  createdAt: stamp,
  updatedAt: stamp,
  attachments: [],
  streaming: false,
};
const assistant = { ...user, id: "a", role: "assistant", text: "", streaming: true };
const snapshot = (messages, snapshotSequence, id = threadId) => ({
  kind: "snapshot",
  snapshotSequence,
  projection: { thread: { id }, messages },
});
const update = (sequence, message, id = threadId) => ({
  kind: "event",
  sequence,
  event: {
    id: "event-" + sequence,
    threadId: id,
    occurredAt: stamp,
    type: "message.updated",
    payload: message,
  },
});

NodeTest.test(
  "snapshots and message.updated preserve stable IDs, order, roles and streaming state",
  async () => {
    const deliveries = [];
    const receive = transcriptStream(threadId, new AbortController().signal, (rows) =>
      deliveries.push(rows),
    );
    receive(snapshot([user], 1));
    await Promise.resolve();
    NodeAssert.deepEqual(deliveries[0], [
      { id: "u", role: "user", text: "Hello", streaming: false },
    ]);
    receive(update(2, assistant));
    receive(update(3, { ...assistant, text: "Part" }));
    await Promise.resolve();
    NodeAssert.deepEqual(deliveries[1], [
      deliveries[0][0],
      { id: "a", role: "assistant", text: "Part", streaming: true },
    ]);
    receive(update(4, { ...assistant, text: "Part two", streaming: false }));
    receive(update(3, { ...assistant, text: "Late" }));
    receive({ kind: "event", sequence: 5, event: { type: "run.updated", threadId } });
    receive(snapshot([], 2));
    await Promise.resolve();
    NodeAssert.deepEqual(deliveries[2], [
      deliveries[0][0],
      { id: "a", role: "assistant", text: "Part two", streaming: false },
    ]);
    receive(snapshot([{ ...user, id: "s", role: "system" }], 6));
    await Promise.resolve();
    NodeAssert.deepEqual(deliveries[3], [
      { id: "s", role: "system", text: "Hello", streaming: false },
    ]);
    NodeAssert.equal(deliveries.length, 4);
  },
);

NodeTest.test(
  "empty snapshots publish and stale selections cannot deliver queued or later events",
  async () => {
    const abort = new AbortController();
    const deliveries = [];
    const receive = transcriptStream(threadId, abort.signal, (rows) => deliveries.push(rows));
    receive(update(1, assistant));
    receive(snapshot([user], 4, "other"));
    await Promise.resolve();
    NodeAssert.deepEqual(deliveries, []);
    receive(snapshot([], 2));
    await Promise.resolve();
    receive(update(3, assistant, "other"));
    await Promise.resolve();
    NodeAssert.deepEqual(deliveries, [[]]);
    receive(update(3, assistant));
    abort.abort();
    receive(snapshot([user], 4));
    await Promise.resolve();
    NodeAssert.deepEqual(deliveries, [[]]);
  },
);

NodeTest.test(
  "a proposed plan appears between messages, updates in place and clears with its thread",
  async () => {
    const deliveries = [];
    const receive = transcriptStream(threadId, new AbortController().signal, (rows) =>
      deliveries.push(rows),
    );
    const after = { ...assistant, createdAt: "2026-12-04T02:00:00.000Z" };
    const plan = {
      type: "proposed_plan",
      id: "item",
      planId: "p",
      threadId,
      markdown: "# Steps",
      ordinal: 2,
      startedAt: "2026-12-04T01:00:00.000Z",
    };
    const initial = snapshot([user, after], 1);
    initial.projection.turnItems = [plan, { ...plan, id: "other", threadId: "other" }];
    initial.projection.plans = [{ id: "p", kind: "proposed_plan", status: "active", threadId }];
    receive(initial);
    await Promise.resolve();
    NodeAssert.deepEqual(
      deliveries.at(-1).map((row) => row.text),
      ["Hello", "# Steps", after.text],
    );
    receive({
      kind: "event",
      sequence: 3,
      event: { threadId, type: "turn-item.updated", payload: { ...plan, markdown: "# Revised" } },
    });
    receive({
      kind: "event",
      sequence: 4,
      event: {
        threadId,
        type: "plan.updated",
        payload: { id: "p", kind: "proposed_plan", threadId, status: "superseded" },
      },
    });
    receive({
      kind: "event",
      sequence: 2,
      event: { threadId, type: "turn-item.updated", payload: plan },
    });
    await Promise.resolve();
    NodeAssert.deepEqual(deliveries.at(-1)[1], {
      id: "item",
      role: "plan",
      text: "# Revised",
      planTitle: "Revised",
      planFilename: "revised.md",
      planBody: "",
      planPreview: null,
      streaming: false,
      planStatus: "superseded",
    });
    receive(snapshot([user], 5));
    await Promise.resolve();
    NodeAssert.deepEqual(
      deliveries.at(-1).map((row) => row.id),
      ["u"],
    );
  },
);
