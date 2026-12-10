const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const readline = require("node:readline");

const send = (frame) => process.stdout.write(JSON.stringify(frame) + "\n");
assert.equal(path.basename(process.argv[1]), "__cursor-sdk-worker");
assert.equal(process.env.CURSOR_API_KEY, undefined);
const agentId = "fixture-sdk-agent";

readline.createInterface({ input: process.stdin }).on("line", (line) => {
  const req = JSON.parse(line);
  const reply = (result) => send({ type: "response", id: req.id, ok: true, result });
  switch (req.type) {
    case "open":
      assert.equal(req.options.apiKey, "fixture-cursor-key");
      assert.equal(req.options.local.autoReview, true);
      assert.notEqual(process.cwd(), req.options.local.cwd);
      assert.equal(req.options.local.sandboxOptions.enabled, os.platform() !== "win32");
      assert.equal(req.options.local.settingSources.includes("project"), false);
      assert.equal(req.options.model.id, "default");
      assert.equal(req.storeCwd, req.options.local.cwd);
      assert.equal(req.agentId, req.operation === "resume" ? agentId : undefined);
      fs.appendFileSync(
        path.join(req.options.local.cwd, "cursor-sdk-operations"),
        req.operation + "\n",
      );
      reply({ agentId });
      break;
    case "send":
      assert.equal(req.sessionId, 1);
      if (req.message === "worker error") {
        send({
          type: "response",
          id: req.id,
          ok: false,
          error: { cause: { message: "fixture-cursor-key" } },
        });
        break;
      }
      send({ type: "delta", sendId: req.id, update: { type: "text-delta", text: "early-" } });
      reply({ agentId, runId: "fixture-sdk-run" });
      send({ type: "delta", sendId: req.id, update: { type: "text-delta", text: "late" } });
      send({
        type: "runDone",
        sendId: req.id,
        ok: true,
        result: {
          id: "fixture-sdk-run",
          status: "finished",
          result: "early-late",
        },
      });
      break;
    case "close":
      reply(null);
      process.exit(0);
      break;
    default:
      assert.fail("Unexpected worker method");
  }
});
