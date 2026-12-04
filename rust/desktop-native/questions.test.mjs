import * as NodeAssert from "node:assert/strict";
import * as NodeTest from "node:test";
import { normalizeAnswers, questionWorkspace } from "./questions.mjs";

const request = (type = "live", status = "pending") => ({
  id: "request",
  kind: "user_input",
  status,
  nodeId: "node",
  responseCapability: { type, providerSessionId: "live-session" },
});
const question = (overrides = {}) => ({
  id: "choice",
  header: "Choice",
  question: "Which?",
  required: true,
  options: [{ label: "One", value: " one " }, { label: "Two" }],
  allowCustomAnswer: false,
  ...overrides,
});
const snapshot = (thread, req = request(), questions = [question()], sequence = 1) => ({
  kind: "snapshot",
  snapshotSequence: sequence,
  projection: {
    thread: { id: thread },
    runtimeRequests: [req],
    turnItems: questions
      ? [{ id: "item", type: "user_input_request", threadId: thread, requestId: req.id, questions }]
      : [],
  },
});

const { test } = NodeTest;

function setup(canOperate = true) {
  const controller = new AbortController();
  const calls = [];
  let rows = [];
  const workspace = questionWorkspace(
    "main",
    controller.signal,
    canOperate,
    (value) => {
      rows = value;
    },
    async (command) => {
      calls.push(command);
    },
  );
  return { workspace, controller, calls, rows: () => rows };
}

test("normalizes real option values, required minimums and explicitly optional fields", () => {
  const multi = question({ multiSelect: true, minSelections: 2, allowCustomAnswer: true });
  for (const bad of [[" One ", "Two"], [" one ", " one "], [" one "], "custom"])
    NodeAssert.equal(normalizeAnswers([multi], { choice: bad }, false), null);
  NodeAssert.deepEqual(normalizeAnswers([multi], { choice: ["Two", " one "] }, false), {
    choice: ["Two", " one "],
  });
  const optional = question({ id: "optional", required: false });
  NodeAssert.deepEqual(normalizeAnswers([optional], {}, false), {});
  NodeAssert.equal(normalizeAnswers([optional], { foreign: "Two" }, false), null);
});

test("supports custom answers and message-mode dismiss while refusing a blank message", async () => {
  const freeform = question({ options: [], allowCustomAnswer: true });
  NodeAssert.deepEqual(normalizeAnswers([freeform], { choice: "  answer " }, false), {
    choice: "answer",
  });
  NodeAssert.deepEqual(
    normalizeAnswers([question({ ...freeform, initialAnswer: " " })], { choice: " " }, false),
    { choice: " " },
  );
  NodeAssert.equal(normalizeAnswers([freeform], { choice: " " }, true), null);
  const { workspace, controller, rows, calls } = setup();
  workspace.attach("main", "Main", controller.signal)(snapshot("main", request("message")));
  const row = rows()[0];
  NodeAssert.equal(row.dismissible, true);
  await workspace.respond(
    { ownerThreadId: "main", questionRequestId: row.requestId, version: row.version },
    true,
  );
  NodeAssert.equal(calls[0].type, "thread.user-input.dismiss");
  NodeAssert.equal(Object.hasOwn(calls[0], "answers"), false);
});

test("dispatches a current owned question once, then removes it only on server resolution", async () => {
  const { workspace, controller, rows, calls } = setup();
  const receive = workspace.attach("main", "Main", controller.signal);
  const child = new AbortController();
  workspace.attach("child", "Child", child.signal)(snapshot("child"));
  receive(snapshot("foreign"));
  NodeAssert.equal(rows().length, 1);
  const [row] = rows();
  const reply = {
    ownerThreadId: "child",
    questionRequestId: row.requestId,
    version: row.version,
    answers: { choice: " one " },
  };
  await NodeAssert.rejects(workspace.respond({ ...reply, ownerThreadId: "foreign" }, false));
  await NodeAssert.rejects(workspace.respond({ ...reply, version: "stale" }, false));
  await NodeAssert.rejects(workspace.respond(reply, true));
  await workspace.respond(reply, false);
  NodeAssert.equal(rows()[0].state, "sending");
  await NodeAssert.rejects(workspace.respond(reply, false));
  NodeAssert.equal(calls.length, 1);
  NodeAssert.equal(calls[0].threadId, "child");
  NodeAssert.deepEqual(calls[0].answers, { choice: " one " });
  child.abort();
  NodeAssert.equal(rows().length, 0);
  receive(snapshot("main"));
  NodeAssert.throws(() => workspace.guardSend());
  receive(snapshot("main", request("live", "resolved"), [question()], 2));
  NodeAssert.doesNotThrow(() => workspace.guardSend());
  NodeAssert.equal(rows().length, 0);
});

test("distinguishes absent details, unsupported kinds, disconnected providers and read-only sessions", async () => {
  const { workspace, controller, rows, calls } = setup(false);
  const receive = workspace.attach("main", "Main", controller.signal);
  receive(snapshot("main", request(), null, 1));
  NodeAssert.equal(rows()[0].state, "details-unavailable");
  receive(snapshot("main", request("future"), [question()], 2));
  NodeAssert.equal(rows()[0].state, "unsupported");
  receive(snapshot("main", request("not_resumable"), [question()], 3));
  NodeAssert.equal(rows()[0].state, "not-resumable");
  receive(snapshot("main", request(), [question()], 4));
  const [row] = rows();
  NodeAssert.equal(row.state, "read-only");
  await NodeAssert.rejects(
    workspace.respond(
      {
        ownerThreadId: "main",
        questionRequestId: row.requestId,
        version: row.version,
        answers: { choice: "Two" },
      },
      false,
    ),
  );
  NodeAssert.equal(calls.length, 0);
});
