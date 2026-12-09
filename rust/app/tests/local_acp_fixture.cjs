const assert = require("node:assert/strict");
const readline = require("node:readline");
assert.equal(process.env.PARITY_TOKEN, "fixture-token");
assert.equal(process.argv[2], "literal argument");
let stage = 0;
const send = (body) => process.stdout.write(JSON.stringify({ jsonrpc: "2.0", ...body }) + "\n");
const model = {
  id: "model",
  category: "model",
  type: "select",
  currentValue: "old",
  options: [{ value: "old" }, { value: "new" }],
};
const mode = { id: "mode", type: "select", currentValue: "normal", options: [{ value: "normal" }] };
readline.createInterface({ input: process.stdin }).on("line", (line) => {
  const { id, method, params, result } = JSON.parse(line);
  if (id === "permission") {
    assert.deepEqual(result, { outcome: { outcome: "cancelled" } });
    send({
      method: "session/update",
      params: {
        sessionId: "other",
        update: {
          sessionUpdate: "agent_message_chunk",
          content: { type: "text", text: "unowned" },
        },
      },
    });
    send({
      method: "session/update",
      params: {
        sessionId: "fixture",
        update: {
          sessionUpdate: "agent_message_chunk",
          content: { type: "text", text: "answer" },
        },
      },
    });
    send({ id: promptId, result: { stopReason: "end_turn" } });
    return;
  }
  assert.equal(
    method,
    ["initialize", "session/new", "session/set_config_option", "session/prompt"][stage++],
  );
  switch (method) {
    case "initialize":
      send({ id, result: { protocolVersion: 1, agentCapabilities: {} } });
      break;
    case "session/new":
      send({ id, result: { sessionId: "fixture", configOptions: [model, mode] } });
      break;
    case "session/set_config_option":
      assert.deepEqual(params, { sessionId: "fixture", configId: "model", value: "new" });
      send({ id, result: { configOptions: [{ ...model, currentValue: "new" }, mode] } });
      break;
    case "session/prompt":
      assert.equal(params.prompt[0].text, "question");
      promptId = id;
      send({
        id: "permission",
        method: "session/request_permission",
        params: {
          sessionId: "fixture",
          options: [{ optionId: "grant", kind: "allow_once" }],
        },
      });
      break;
  }
});
let promptId;
