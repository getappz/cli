import * as NodeAssert from "node:assert/strict";
import * as NodeTest from "node:test";
import { checkpointChanges } from "./diff.mjs";

const assert = NodeAssert;
const { test } = NodeTest;

const cp = (id, appRunOrdinal) => ({ id, appRunOrdinal, runId: "run-" + id });
const snapshot = (sequence, checkpoints) => ({
  kind: "snapshot",
  snapshotSequence: sequence,
  projection: { thread: { id: "t" }, checkpoints },
});
const command = (scope, turnCount) => ({ scope, turnCount, ignoreWhitespace: false });

test("checkpoint events project actual app run ordinals, suppress old updates and reset on snapshot", () => {
  const abort = new AbortController();
  const events = [];
  const changes = checkpointChanges("t", abort.signal, null, (...args) => events.push(args));
  changes.receive(snapshot(5, [cp("base", null), cp("2", 7), cp("3", 4), cp("4", 7)]));
  changes.receive({
    kind: "event",
    sequence: 4,
    event: { threadId: "t", type: "checkpoint.captured", payload: cp("1", 3) },
  });
  changes.receive({
    kind: "event",
    sequence: 6,
    event: { threadId: "t", type: "checkpoint.captured", payload: cp("5", 11) },
  });
  changes.receive(snapshot(4, []));
  changes.receive(snapshot(7, []));
  abort.abort();
  changes.receive(snapshot(8, [cp("hidden", 2)]));
  assert.deepEqual(events, [
    ["diffTurns", [7, 4]],
    ["diffTurns", [11, 7, 4]],
    ["diffTurns", []],
  ]);
});

test("only selected checkpoint turn and full-thread read RPCs can run", async () => {
  const calls = [],
    events = [];
  const rpc = async (method, input) => {
    calls.push([method, input]);
    return {
      threadId: "t",
      fromTurnCount: input.fromTurnCount ?? 0,
      toTurnCount: 8,
      diff: "a",
      repositories: [{ name: "repo", repositoryPath: "/repo", relativePath: "r", diff: "b" }],
    };
  };
  const changes = checkpointChanges("t", new AbortController().signal, rpc, (...args) =>
    events.push(args),
  );
  changes.receive(snapshot(1, [cp("e", 8), cp("b", 2)]));
  await changes.read("one", command("turn", 8));
  await changes.read("two", command("thread", 8));
  for (const [scope, turn] of [
    ["turn", 4],
    ["branch", 8],
    ["thread", 2],
  ])
    await changes.read("bad", command(scope, turn));
  assert.deepEqual(calls, [
    [
      "orchestration.getTurnDiff",
      { threadId: "t", fromTurnCount: 7, toTurnCount: 8, ignoreWhitespace: false },
    ],
    ["orchestration.getFullThreadDiff", { threadId: "t", toTurnCount: 8, ignoreWhitespace: false }],
  ]);
  assert.equal(events[1][1].repositories[0].diff, "b");
  assert.equal(events[2][1].requestId, "two");
  assert.ok(events.slice(3).every(([, v]) => v.requestId === "bad" && v.error));
});

test("late reads, including failures after switching thread, cannot replace a newer patch", async () => {
  const abort = new AbortController(),
    events = [],
    pending = [];
  const changes = checkpointChanges(
    "t",
    abort.signal,
    () => new Promise((resolve, reject) => pending.push({ resolve, reject })),
    (...args) => events.push(args),
  );
  changes.receive(snapshot(1, [cp("e", 1)]));
  const a = changes.read("a", command("turn", 1)),
    b = changes.read("b", command("thread", 1));
  pending[1].resolve({
    threadId: "wrong",
    fromTurnCount: 0,
    toTurnCount: 1,
    diff: "foreign content",
  });
  pending[0].reject(Error("private details"));
  await Promise.all([a, b]);
  assert.equal(events.length, 2);
  assert.equal(events[1][1].requestId, "b");
  assert.ok(events[1][1].error);
  assert.equal(events[1][1].diff, undefined);
  const c = changes.read("c", command("turn", 1));
  abort.abort();
  pending[2].reject(Error("private details"));
  await c;
  assert.equal(events.length, 2);
});
