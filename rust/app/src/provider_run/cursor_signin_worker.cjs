// Fake Cursor SDK worker for Grok Build sign-in tests: the key name picks the outcome.
const readline = require("node:readline");

const send = (frame) => process.stdout.write(JSON.stringify(frame) + "\n");
readline.createInterface({ input: process.stdin }).on("line", (line) => {
  const req = JSON.parse(line);
  if (req.type !== "login") return;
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
