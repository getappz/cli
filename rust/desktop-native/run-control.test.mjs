import * as NodeAssert from "node:assert/strict";
import * as NodeTest from "node:test";
import { runControl } from "./run-control.mjs";

const row = (id, status = "running") => ({ id: "t", status, activeRunId: id, latestRunId: id });
function fixture(operate = true, modern = true) {
  const calls = [],
    rows = [],
    abort = new AbortController();
  const rpc = async (tag, payload) => {
    if (tag === "server.getConfig")
      return { environment: { capabilities: { threadStop: modern } } };
    if (tag === "orchestration.getThreadProjection")
      return { thread: { id: "t" }, runs: [{ id: "one", ordinal: 1, status: "running" }] };
    calls.push([tag, payload]);
  };
  const ctrl = runControl("t", abort.signal, operate, rpc, (value) => rows.push(value));
  return { ctrl, calls, rows, abort };
}
NodeTest.test(
  "Stop is explicit, can act only on the displayed work, and holds the queue on an older server",
  async () => {
    for (const modern of [true, false]) {
      const f = fixture(true, modern);
      f.ctrl.observe(row("before"));
      const old = f.rows.at(-1).version;
      f.ctrl.observe(row("one"));
      const current = f.rows.at(-1).version;
      await NodeAssert.rejects(f.ctrl.stop(old));
      await f.ctrl.stop(current);
      NodeAssert.equal(f.calls.length, 1);
      const { commandId, ...payload } = f.calls[0][1];
      NodeAssert.ok(commandId);
      NodeAssert.deepEqual(
        payload,
        modern
          ? { type: "thread.stop", threadId: "t" }
          : { type: "run.interrupt", threadId: "t", runId: "one", holdQueue: true },
      );
      await NodeAssert.rejects(f.ctrl.stop(current));
      f.ctrl.observe(row(null, "completed"));
      NodeAssert.equal(f.rows.at(-1).canStop, false);
    }
  },
);
NodeTest.test(
  "read-only, changed selection and run replacement during capability lookup cannot stop a run",
  async () => {
    const denied = fixture(false);
    denied.ctrl.observe(row("one"));
    await NodeAssert.rejects(denied.ctrl.stop(denied.rows.at(-1).version));
    const aborted = fixture();
    aborted.ctrl.observe(row("one"));
    aborted.abort.abort();
    await NodeAssert.rejects(aborted.ctrl.stop(aborted.rows.at(-1).version));
    const gate = Promise.withResolvers();
    let frame;
    const calls = [];
    const ctrl = runControl(
      "t",
      new AbortController().signal,
      true,
      async (tag) => {
        calls.push(tag);
        return gate.promise;
      },
      (value) => {
        frame = value;
      },
    );
    ctrl.observe(row("one"));
    const wait = ctrl.stop(frame.version);
    ctrl.observe(row("unrelated"));
    gate.resolve({ environment: { capabilities: { threadStop: true } } });
    await NodeAssert.rejects(wait);
    NodeAssert.deepEqual(calls, ["server.getConfig"]);
  },
);
