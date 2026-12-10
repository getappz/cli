import * as NodeCrypto from "node:crypto";
import * as NodeFS from "node:fs";
import * as NodeEvents from "node:events";
import * as NodePath from "node:path";
import * as NodeReadline from "node:readline";

const { responses, rootThreadId } = JSON.parse(
  NodeFS.readFileSync(
    new URL(
      "../../../../apps/server/src/provider/testFixtures/codexMultiAgentWire.json",
      import.meta.url,
    ),
  ),
);
const write = (value) => process.stdout.write(JSON.stringify(value) + "\n");
async function waitForFile(path) {
  const signal = AbortSignal.timeout(45_000);
  const watcher = NodeFS.watch(NodePath.dirname(path), { signal });
  try {
    while (!NodeFS.existsSync(path)) await NodeEvents.once(watcher, "change", { signal });
  } finally {
    watcher.close();
  }
}
let active;
let threadId = process.env.T3_CODEX_FORCE_STOP ? NodeCrypto.randomUUID() : rootThreadId;
let preview;
async function previewStatus(config) {
  if (config === undefined) return undefined;
  const response = await fetch(config.url, {
    method: "POST",
    headers: { ...config.http_headers, "Content-Type": "application/json" },
    body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "initialize" }),
  });
  await response.body?.cancel();
  return response.status;
}
for await (const line of NodeReadline.createInterface({ input: process.stdin })) {
  const { id, method, params } = JSON.parse(line);
  const reply = (result) => write({ id, result });
  const notify = (method, params) => write({ method, params: { threadId, ...params } });
  if (method === "initialize") {
    reply({
      userAgent: "codex-cli/0.159.0",
      codexHome: process.cwd(),
      platformFamily: "unix",
      platformOs: "linux",
    });
  } else if (method === "account/read") {
    reply({ account: { type: "apiKey" }, requiresOpenaiAuth: false });
  } else if (method === "thread/start" || method === "thread/resume") {
    const previousPreviewStatus = await previewStatus(preview);
    preview = params.config?.["mcp_servers.t3-preview"];
    NodeFS.appendFileSync(
      process.env.T3_CODEX_TURN_TRACE,
      JSON.stringify({
        method,
        threadId: params.threadId,
        deliveryRun: params.config?.["mcp_servers.t3_delivered_files"]?.args?.at(-1),
        previewStatus: await previewStatus(preview),
        previousPreviewStatus,
      }) + "\n",
    );
    if (method === "thread/resume") threadId = params.threadId;
    reply({
      ...responses.threadStart,
      thread: { ...responses.threadStart.thread, id: threadId, sessionId: threadId },
    });
  } else if (method === "thread/unsubscribe") {
    reply({ status: "unsubscribed" });
    notify("thread/closed", {});
  } else if (method === "turn/start") {
    const prompt = params.input
      .find((item) => item.type === "text")
      ?.text.replace(
        "[Appz Studio: this message came through Appz Studio's tools, not from the user typing in this chat.]\n\n",
        "",
      );
    NodeFS.appendFileSync(
      process.env.T3_CODEX_TURN_TRACE,
      JSON.stringify({ method, threadId: params.threadId, prompt, pid: process.pid }) + "\n",
    );
    active = {
      ...responses.turnStart.turn,
      id:
        "12345678-1234-4abc-8123-123456789ab" +
        ["parity first", "parity resumed", "parity cancel", "parity sibling"].indexOf(prompt),
    };
    reply({ ...responses.turnStart, turn: active });
    notify("turn/started", { turn: active });
    if (prompt === "parity cancel" || prompt === "parity sibling") continue;
    const item = {
      id: `reply-${active.id}`,
      type: "agentMessage",
      text: "",
      phase: "final_answer",
      memoryCitation: null,
    };
    notify("item/started", { startedAtMs: 1785898342000, turnId: active.id, item });
    notify("item/agentMessage/delta", { turnId: active.id, itemId: item.id, delta: "Codex " });
    if (prompt === "parity first") {
      await waitForFile(process.env.T3_CODEX_START_TOOL);
      const command = {
        id: "tool",
        type: "commandExecution",
        command: "echo fixture",
        cwd: process.cwd(),
        status: "inProgress",
        commandActions: [],
        aggregatedOutput: null,
        exitCode: null,
        durationMs: null,
        processId: null,
      };
      notify("item/started", { startedAtMs: 1785898342000, turnId: active.id, item: command });
      notify("item/commandExecution/outputDelta", {
        turnId: active.id,
        itemId: command.id,
        delta: "fixture\n",
      });
      await waitForFile(process.env.T3_CODEX_TURN_GATE);
      notify("item/completed", {
        completedAtMs: 1785898343000,
        turnId: active.id,
        item: { ...command, status: "completed", exitCode: 0, aggregatedOutput: "fixture\n" },
      });
    }
    notify("item/agentMessage/delta", { turnId: active.id, itemId: item.id, delta: "parity" });
    notify("item/completed", {
      completedAtMs: 1785898343000,
      turnId: active.id,
      item: { ...item, text: "Codex parity" },
    });
    notify("turn/completed", { turn: { ...active, status: "completed" } });
    notify("thread/status/changed", { status: { type: "idle" } });
  } else if (method === "turn/interrupt") {
    NodeFS.appendFileSync(
      process.env.T3_CODEX_TURN_TRACE,
      JSON.stringify({ method, ...params }) + "\n",
    );
    reply({});
    notify("turn/completed", { turn: { ...active, status: "interrupted" } });
  } else if (id !== undefined) {
    reply({ data: [] });
  }
}
