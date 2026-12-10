const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const readline = require("node:readline");

const mode = process.env.T3_PARITY_PROVIDER;
const args = process.argv.slice(2);
const send = (value) => process.stdout.write(JSON.stringify(value) + "\n");
const response = (request, result) => send({ jsonrpc: "2.0", id: request.id, result });
const notify = (method, params) => send({ jsonrpc: "2.0", method, params });
const sessionFile = path.resolve("fixture-pi.jsonl");
const modeArgs =
  mode === "pi" ? ["--mode", "rpc"] : mode === "muse" ? ["serve", "--trust-workspace"] : ["acp"];
assert.deepEqual(args.slice(0, modeArgs.length), modeArgs);
const extension = args.indexOf("--extension");
const probe =
  extension === -1
    ? undefined
    : fs
        .readFileSync(args[extension + 1], "utf8")
        .match(/const probe = "(t3-approval-[a-z0-9-]+)";/)[1];
if (mode === "pi") {
  assert.deepEqual(args.slice(2, 5), ["--skill", "fixture skill", "--offline"]);
  const sessionArgs = args.slice(probe ? 8 : 5);
  if (probe) assert.equal(args[5], "--no-extensions");
  if (sessionArgs.length) assert.deepEqual(sessionArgs, ["--session", sessionFile]);
}
let sessionId;
let turnId;
let permissionRequest;

const reader = readline.createInterface({ input: process.stdin });
reader.on("line", (line) => {
  const request = JSON.parse(line);
  const params = request.params;
  if (mode === "pi") {
    const reply = (data) =>
      send({ type: "response", id: request.id, command: request.type, success: true, data });
    switch (request.type) {
      case "set_model":
        assert.equal(request.provider, "provider");
        assert.equal(request.modelId, "model");
        return reply({});
      case "get_state":
        fs.writeFileSync(sessionFile, "");
        return reply({ sessionFile });
      case "get_commands":
        assert.ok(probe);
        return reply({
          commands: process.env.T3_PARITY_NO_EXTENSION
            ? []
            : [{ name: probe, source: "extension" }],
        });
      case "prompt":
        assert.equal(request.message, "question");
        reply({});
        if (process.env.T3_PARITY_CANCEL === "yes") {
          fs.writeFileSync("ready", "");
          return;
        }
        if (probe)
          return send({
            type: "extension_ui_request",
            id: "approve-tool",
            method: "confirm",
            title: probe + ": Allow bash?",
            message: "echo fixture",
          });
      // Full access reaches the assistant response directly.
      case "extension_ui_response":
        if (probe) {
          assert.equal(request.id, "approve-tool");
          assert.equal(request.confirmed, false);
        }
        send({ type: "message_start", message: { role: "assistant" } });
        send({
          type: "message_update",
          assistantMessageEvent: { type: "text_delta", delta: "answer" },
        });
        return send({ type: "agent_end" });
      case "abort":
        fs.writeFileSync("aborted", "");
        return reply({});
    }
  } else if (mode === "muse") {
    switch (request.method) {
      case "initialize":
        return response(request, { schema: { version: 1 } });
      case "initialized":
        return;
      case "session/start":
        assert.equal(params.approvalMode, "denyUnmatched");
        assert.equal(params.permissionProfile, ":ask-me");
        assert.match(params.sessionId, /^.{14}7/);
      // Session setup echoes the requested ID on both paths.
      case "session/resume":
        sessionId = params.sessionId;
        return response(request, { session: { sessionId } });
      case "session/setApprovalMode":
        assert.equal(params.mode, "denyUnmatched");
        return response(request, {});
      case "turn/start": {
        turnId = params.commandId;
        assert.deepEqual(params.input, [{ type: "text", text: "question" }]);
        const item = {
          kind: "agentMessage",
          itemId: "m",
          revision: 1,
          status: "inProgress",
          turnId,
        };
        response(request, { turnId });
        notify("item/started", { sessionId, item });
        notify("item/delta", {
          sessionId: "foreign",
          itemId: "m",
          field: "text",
          delta: "ignored",
        });
        notify("item/delta", { sessionId, itemId: "m", field: "text", delta: "answer" });
        return notify("approval/requested", {
          sessionId,
          turnId,
          approvalId: "approval",
          currentRequirementId: "requirement",
          subject: { kind: "shell", command: "echo fixture" },
          availableChoices: [
            { decision: "approved", scope: "once", choiceId: "approve", label: "Allow once" },
            { decision: "abort", scope: "once", choiceId: "abort", label: "Abort" },
          ],
        });
      }
      case "approval/decide":
        assert.deepEqual(params, {
          approvalId: "approval",
          requirementId: "requirement",
          choiceId: "abort",
        });
        response(request, {});
        return notify("turn/completed", { sessionId, turnId, terminal: "completed" });
    }
  } else {
    switch (request.method) {
      case "initialize":
        return response(request, { protocolVersion: 1, agentCapabilities: { loadSession: true } });
      case "session/load":
        assert.equal(params.sessionId, "fixture-session");
        return response(request, {});
      case "session/new":
        return response(request, { sessionId: "fixture-session" });
      case "session/prompt":
        permissionRequest = request;
        return send({
          jsonrpc: "2.0",
          method: "session/request_permission",
          id: "permission",
          params: { sessionId: params.sessionId },
        });
      case undefined:
        assert.equal(request.id, "permission");
        assert.equal(request.result.outcome.outcome, "cancelled");
        for (const id of ["other", permissionRequest.params.sessionId]) {
          notify("session/update", {
            sessionId: id,
            update: {
              sessionUpdate: "agent_message_chunk",
              content: { type: "text", text: id === "other" ? "ignored" : "answer" },
            },
          });
        }
        return response(permissionRequest, { stopReason: "end_turn" });
    }
  }
  throw new Error("unexpected fixture request: " + line);
});
