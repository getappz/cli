import * as NodeAssert from "node:assert/strict";
import * as NodeTest from "node:test";
import { approvalLocks, approvalStream, approvalWorkspace } from "./approval.mjs";

const request = {
  id: "req",
  kind: "command",
  status: "pending",
  nodeId: "node",
  responseCapability: { type: "live", providerSessionId: "session", supportsFeedback: true },
};
const detail = {
  id: "item",
  threadId: "thread",
  type: "approval_request",
  requestKind: "command",
  requestId: "req",
  prompt: "Run the test?",
  reason: "Check build",
  options: [
    { decision: "accept", label: "Run once", warning: "Starts a process" },
    { decision: "decline", label: "Skip" },
  ],
};
const snapshot = (req = request, item = detail) => ({
  kind: "snapshot",
  snapshotSequence: 2,
  projection: {
    thread: { id: "thread" },
    runtimeRequests: [req],
    turnItems: [item],
    visibleTurnItems: [],
  },
});
const update = (sequence, type, payload) => ({
  kind: "event",
  sequence,
  event: { type, payload, threadId: "thread" },
});
function setup(canOperate = true) {
  let rows = [];
  const abort = new AbortController();
  const stream = approvalStream("thread", abort.signal, canOperate, (value) => {
    rows = value;
  });
  return { ...stream, rows: () => rows, abort };
}
NodeTest.test(
  "publishes the exact offered scope and rejects stale, unsupported or duplicate answers",
  async () => {
    const s = setup();
    s.receive(snapshot());
    let [row] = s.rows();
    NodeAssert.equal(row.detail, detail.prompt);
    NodeAssert.deepEqual(row.options, detail.options);
    const value = { approvalId: request.id, decision: "accept", version: row.version };
    const calls = [];
    const ack = Promise.withResolvers();
    const send = (cmd) => {
      calls.push(cmd);
      return ack.promise;
    };
    await NodeAssert.rejects(s.respond({ ...value, decision: "acceptAlways" }, send));
    s.receive(update(3, "turn-item.updated", { ...detail, prompt: "Run a different test?" }));
    await NodeAssert.rejects(s.respond(value, send));
    row = s.rows()[0];
    const fresh = { ...value, version: row.version };
    const result = s.respond(fresh, send);
    await NodeAssert.rejects(s.respond(fresh, send));
    NodeAssert.equal(calls.length, 1);
    const { commandId, ...cmd } = calls[0];
    NodeAssert.ok(commandId);
    NodeAssert.deepEqual(cmd, {
      type: "runtime-request.respond",
      threadId: "thread",
      requestId: "req",
      decision: "accept",
    });
    ack.resolve();
    await result;
    await NodeAssert.rejects(s.respond(fresh, send));
    s.receive(update(4, "runtime-request.updated", { ...request, status: "resolved" }));
    NodeAssert.deepEqual(s.rows(), []);
  },
);
NodeTest.test(
  "scope, ownership, response capability and missing details cannot authorize an answer",
  async () => {
    for (const [operate, req, item] of [
      [false, request, detail],
      [true, { ...request, responseCapability: { type: "not_resumable" } }, detail],
      [true, request, { ...detail, threadId: "foreign" }],
      [true, request, { ...detail, options: [] }],
    ]) {
      const s = setup(operate);
      s.receive(snapshot(req, item));
      const [row] = s.rows();
      await NodeAssert.rejects(
        s.respond({ approvalId: "req", version: row?.version, decision: "accept" }, () =>
          NodeAssert.fail("dispatched"),
        ),
      );
    }
    const s = setup();
    s.receive(snapshot({ ...request, kind: "user_input" }));
    NodeAssert.deepEqual(s.rows(), []);
    s.receive(snapshot());
    s.abort.abort();
    await NodeAssert.rejects(
      s.respond({ approvalId: "req", version: s.rows()[0].version, decision: "accept" }, () =>
        NodeAssert.fail("dispatched"),
      ),
    );
  },
);

function many(ids, owner = "thread") {
  return {
    kind: "snapshot",
    snapshotSequence: 2,
    projection: {
      thread: { id: owner },
      runtimeRequests: ids.map((id) => ({ ...request, id })),
      turnItems: ids.map((id) => ({ ...detail, id: "item-" + id, threadId: owner, requestId: id })),
    },
  };
}

function workspace(dispatch = async () => {}) {
  const subs = new Map(),
    commands = [],
    abort = new AbortController();
  let rows = [];
  const rpc = async (method, payload, receive, signal) => {
    if (method === "orchestration.dispatchCommand") {
      commands.push(payload);
      return dispatch(payload);
    }
    subs.set(payload.threadId ?? "shell", { receive, signal });
  };
  const api = approvalWorkspace(
    { id: "thread", title: "Parent" },
    abort.signal,
    true,
    (value) => {
      rows = value;
    },
    rpc,
    NodeAssert.fail,
  );
  return {
    ...api,
    subs,
    abort,
    commands,
    rows: () => rows,
    choices: () =>
      rows
        .filter((r) => r.ownerThreadId === "thread")
        .map((r) => ({ approvalId: r.requestId, version: r.version })),
  };
}

NodeTest.test(
  "subscribes to owned pending descendants and cannot route an answer to an unrelated or removed thread",
  async () => {
    const w = workspace();
    const make = (id, parentThreadId, rest = {}) => ({
      id,
      title: id,
      status: "waiting",
      lineage: { relationshipToParent: "subagent", parentThreadId },
      pendingRuntimeRequest: { kind: "command" },
      ...rest,
    });
    const threads = [
      make("sub", "thread"),
      make("side", "sub", {
        status: "completed",
        lineage: { sideChat: true, parentThreadId: "sub" },
      }),
      make("fork", "thread", {
        lineage: { parentThreadId: "thread", relationshipToParent: "fork" },
      }),
      make("foreign", "elsewhere"),
      make("inactive", "thread", { activityRunStatus: null }),
      make("native", "thread", { creationSource: "provider" }),
    ];
    const shell = w.subs.get("shell").receive;
    shell({ kind: "snapshot", snapshot: { threads } });
    NodeAssert.deepEqual([...w.subs.keys()], ["shell", "sub", "side"]);
    w.receive(many(["req"]));
    w.subs.get("sub").receive(many(["req"], "sub"));
    const child = w.rows().find((row) => row.ownerThreadId === "sub");
    shell({
      kind: "snapshot",
      snapshot: { threads: [], archivedThreads: [], projects: [] },
      resolvedRepositoryIdentityRoots: ["project"],
    });
    NodeAssert.equal(w.subs.get("sub").signal.aborted, false);
    NodeAssert.equal(w.rows().find((row) => row.ownerThreadId === "sub").version, child.version);
    const action = {
      approvalId: child.requestId,
      version: child.version,
      decision: "decline",
      feedback: " use a fixture ",
      ownerThreadId: "sub",
    };
    await NodeAssert.rejects(async () => w.respond({ ...action, ownerThreadId: "foreign" }));
    await NodeAssert.rejects(w.respond({ ...action, ownerThreadId: "thread" }));
    await w.respond(action);
    NodeAssert.deepEqual(
      w.commands.map(({ threadId, feedback }) => ({ threadId, feedback })),
      [{ threadId: "sub", feedback: "use a fixture" }],
    );
    shell({ kind: "thread.removed", threadId: "sub", location: "active" });
    NodeAssert.ok(w.subs.get("sub").signal.aborted);
    NodeAssert.ok(w.subs.get("side").signal.aborted);
    await NodeAssert.rejects(async () => w.respond(action));
    NodeAssert.equal(w.rows().length, 1);
  },
);

NodeTest.test(
  "bulk decline stops on the first failed operation and preserves the unsubmitted redirect",
  async () => {
    const w = workspace(async (cmd) => {
      if (cmd.requestId === "two") throw Error("denied");
    });
    NodeAssert.throws(() => w.guardSend());
    w.receive(many(["one", "two", "three"]));
    NodeAssert.throws(() => w.guardSend());
    const choices = w.choices();
    await NodeAssert.rejects(w.declineAll("bulk", [choices[0]]));
    NodeAssert.equal(w.commands.length, 0);
    await NodeAssert.rejects(w.declineAll("bulk", choices));
    NodeAssert.deepEqual(
      w.commands.map((c) => c.requestId),
      ["one", "two"],
    );
    NodeAssert.equal(w.rows()[0].canRespond, false);
    NodeAssert.equal(w.rows()[1].canRespond, true);
    NodeAssert.throws(() => w.guardSend("bulk"));
  },
);

NodeTest.test(
  "redirect guard is single-use and rechecks approvals arriving before the follow-up send",
  async () => {
    for (const changed of [false, true]) {
      const w = workspace();
      w.receive(many(["one", "two"]));
      await w.declineAll("bulk", w.choices());
      // Image upload validates before transfer, then consumes the redirect only at dispatch.
      w.guardSend("bulk", false);
      if (changed) {
        w.receive(update(3, "runtime-request.updated", { ...request, id: "new" }));
        NodeAssert.throws(() => w.guardSend("bulk"));
      } else w.guardSend("bulk");
      NodeAssert.throws(() => w.guardSend("bulk"));
    }
  },
);

NodeTest.test(
  "a response remains locked through scope edits and selection changes, and a failed response releases the current view",
  async () => {
    const locks = approvalLocks(),
      abort = new AbortController(),
      nextAbort = new AbortController();
    const first = approvalStream("thread", abort.signal, true, () => {}, locks);
    first.receive(snapshot());
    const [row] = first.rows(),
      ack = Promise.withResolvers();
    const pending = first.respond(
      { approvalId: "req", version: row.version, decision: "accept" },
      () => ack.promise,
    );
    first.receive(update(3, "turn-item.updated", { ...detail, reason: "new reason" }));
    NodeAssert.equal(first.rows()[0].canRespond, false);
    abort.abort();
    let last;
    const next = approvalStream(
      "thread",
      nextAbort.signal,
      true,
      (rows) => {
        last = rows;
      },
      locks,
    );
    next.receive(snapshot());
    NodeAssert.equal(last[0].canRespond, false);
    ack.reject(Error("denied"));
    await NodeAssert.rejects(pending);
    NodeAssert.equal(last[0].canRespond, true);
    next.receive(update(3, "runtime-request.updated", { ...request, status: "resolved" }));
    NodeAssert.deepEqual(last, []);
  },
);
