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
if (mode === "opencode") {
  // A T3-started `opencode serve`: OpenCode 1 routes only, so the client falls back to them.
  assert.equal(args.length, 3);
  assert.deepEqual(args.slice(0, 2), ["serve", "--hostname=127.0.0.1"]);
  const port = Number(args[2].replace(/^--port=/, ""));
  const password = process.env.OPENCODE_SERVER_PASSWORD;
  assert.ok(password && password.length >= 32, "a generated server password");
  const config = JSON.parse(process.env.OPENCODE_CONFIG_CONTENT);
  assert.deepEqual(config, {});
  const directory = process.cwd();
  const streams = new Set();
  const event = (type, properties) => {
    for (const stream of streams) stream.write(`data: ${JSON.stringify({ type, properties })}\n\n`);
  };
  const sessions = new Map([["fixture-session", { permission: [] }]]);
  let parentID;
  const server = require("node:http").createServer((request, reply) => {
    const expected = "Basic " + Buffer.from(`opencode:${password}`).toString("base64");
    if (request.headers.authorization !== expected) return reply.writeHead(401).end();
    const url = new URL(request.url, "http://fixture");
    let body = "";
    request.on("data", (chunk) => (body += chunk));
    request.on("end", () => {
      const json = (value, status = 200) =>
        reply.writeHead(status, { "content-type": "application/json" }).end(JSON.stringify(value));
      const input = body ? JSON.parse(body) : undefined;
      const route = `${request.method} ${url.pathname}`;
      if (route !== "GET /api/event") assert.equal(url.searchParams.get("directory"), directory);
      const id = url.pathname.split("/")[2];
      switch (route) {
        case "GET /api/event":
          return reply.writeHead(404).end();
        case "GET /event":
          reply.writeHead(200, { "content-type": "text/event-stream" });
          reply.write(": ready\n\n");
          streams.add(reply);
          // The request closes once its empty body is read; the response closes with the client.
          return reply.on("close", () => streams.delete(reply));
        case "POST /session":
          sessions.set("fixture-session", { permission: input.permission });
          return json({ id: "fixture-session", directory, permission: input.permission });
        case "GET /session/status":
          return json({});
        case `GET /session/${id}`:
          assert.ok(sessions.has(id), "known session " + id);
          return json({ id, directory });
        case `PATCH /session/${id}`:
          return json({ permission: input.permission });
        case `POST /session/${id}/prompt_async`:
          assert.deepEqual(input.parts, [{ type: "text", text: "question" }]);
          parentID = input.messageID;
          reply.writeHead(204).end();
          event("message.updated", {
            info: { sessionID: id, role: "assistant", id: "msg_answer", parentID },
          });
          return event("session.idle", { sessionID: id });
        case `GET /session/${id}/message`:
          return json([
            {
              info: { sessionID: id, role: "assistant", parentID, error: null },
              parts: [{ type: "text", id: "prt_answer", text: "answer" }],
            },
          ]);
      }
      throw new Error("unexpected fixture request: " + route);
    });
  });
  server.listen(port, "127.0.0.1", () => {
    console.log(`opencode server listening on http://127.0.0.1:${port}`);
  });
  return;
}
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
