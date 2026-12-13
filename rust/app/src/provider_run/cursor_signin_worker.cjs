// Fake Cursor SDK worker for Grok Build tests. A sign-in's key name picks its outcome; session
// requests are appended to `requests.ndjson` in the folder the session opened.
const fs = require("node:fs");
const path = require("node:path");
const readline = require("node:readline");

const send = (frame) => process.stdout.write(JSON.stringify(frame) + "\n");
let folder;
const session = (req) => {
  if (req.type === "open") folder = req.storeCwd;
  fs.appendFileSync(path.join(folder, "requests.ndjson"), JSON.stringify(req) + "\n");
  const reply = (result) => send({ type: "response", id: req.id, ok: true, result });
  if (req.type !== "send") return reply(req.type === "open" ? { agentId: "agent-1" } : null);
  reply({ agentId: "agent-1", runId: "run-1" });
  const toolCall = { type: "createPlan", args: { plan: "# Plan" } };
  for (const type of ["tool-call-started", "tool-call-completed"]) {
    send({ type: "delta", sendId: req.id, update: { type, callId: "call-1", toolCall } });
  }
  send({ type: "runDone", sendId: req.id, ok: true, result: { id: "run-1", status: "finished" } });
};
readline.createInterface({ input: process.stdin }).on("line", (line) => {
  const req = JSON.parse(line);
  if (req.type !== "login") return session(req);
  send({ type: "loginUrl", loginId: req.id, url: "https://example.invalid/login" });
  if (req.apiKeyName.endsWith("hang")) return;
  if (req.apiKeyName.endsWith("fail")) {
    const message = req.apiKeyName.endsWith("leak fail")
      ? "token sk-secret rejected"
      : "Grok Build sign-in failed or timed out. Check that this machine can reach Grok Build, then start sign-in again.";
    send({
      type: "response",
      id: req.id,
      ok: false,
      error: { method: "login", cause: { message } },
    });
    return;
  }
  send({
    type: "response",
    id: req.id,
    ok: true,
    result: {
      version: 1,
      backendUrl: "https://example.invalid",
      apiKey: "fixture-key",
      createdAtMs: 1,
      email: "person@example.invalid",
    },
  });
});
