import * as NodeCrypto from "node:crypto";
import * as NodeChildProcess from "node:child_process";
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
if (["pi-title", "pi-probe"].includes(process.argv.at(-1))) {
  const model = { provider: "fixture", id: "title", name: "Fixture" };
  for await (const line of NodeReadline.createInterface({ input: process.stdin })) {
    const { id, type, message } = JSON.parse(line);
    if (
      type === "prompt" &&
      (process.argv.at(-1) !== "pi-title" || !message.includes("parity title"))
    ) {
      throw Error("Pi title prompt requires a tool-disabled ephemeral launch");
    }
    const data =
      {
        get_state: { model, thinkingLevel: "off" },
        get_available_models: { models: [model] },
        get_commands: { commands: [] },
        get_last_assistant_text: { text: '{"title":"Pi fixture title"}' },
      }[type] ?? {};
    write({ id, type: "response", command: type, success: true, data });
    if (type === "prompt") write({ type: "agent_settled" });
  }
  process.exit(0);
}
if (process.argv.at(-1) === "acp") {
  const sessionId = NodeCrypto.randomUUID();
  process.on("uncaughtExceptionMonitor", (error) => {
    NodeFS.appendFileSync(
      process.env.T3_CODEX_TURN_TRACE,
      JSON.stringify({ method: "fixture-acp-error", message: error.message }) + "\n",
    );
  });
  for await (const line of NodeReadline.createInterface({ input: process.stdin })) {
    const { id, method, params } = JSON.parse(line);
    let result = { configOptions: [] };
    if (method === "initialize") {
      result = { agentInfo: { name: "agy", version: "1.5.9" }, protocolVersion: 1 };
    } else if (method === "session/new") {
      const claimed = NodeFS.statSync(params.cwd, { bigint: true });
      const actual = NodeFS.statSync(process.cwd(), { bigint: true });
      if (
        claimed.dev !== actual.dev ||
        claimed.ino !== actual.ino ||
        params.mcpServers.length !== 0
      ) {
        throw Error("Invalid title workspace");
      }
      result = {
        sessionId,
        modes: { currentModeId: "default", availableModes: [] },
        configOptions: [],
      };
    } else if (method === "session/prompt") {
      if (!params.prompt[0].text.includes("parity title")) throw Error("Invalid title prompt");
      write({
        jsonrpc: "2.0",
        method: "session/update",
        params: {
          sessionId,
          update: {
            sessionUpdate: "agent_message_chunk",
            content: {
              type: "text",
              text: JSON.stringify({ title: "Antigravity fixture title" }),
            },
          },
        },
      });
      result = { stopReason: "end_turn" };
    }
    if (id !== undefined) write({ jsonrpc: "2.0", id, result });
  }
  process.exit(0);
}
async function waitForFile(path) {
  const signal = AbortSignal.timeout(45_000);
  const watcher = NodeFS.watch(NodePath.dirname(path), { signal });
  try {
    while (!NodeFS.existsSync(path)) await NodeEvents.once(watcher, "change", { signal });
  } finally {
    watcher.close();
  }
}
const testPrompts = [
  "parity first",
  "parity resumed",
  "parity cancel",
  "parity replacement",
  "parity accept",
  "parity decline",
  "parity input yes",
  "parity input null",
  "parity steer target",
  "parity title",
  "parity title held",
  "parity input stop",
  "parity permission",
  "parity legacy",
  "parity elicitation form",
  "parity steer rejected",
  "parity steer followup",
  "parity input attachment",
  "parity patch",
  "parity legacy session",
  "parity legacy reused",
  "parity elicitation url",
  "parity steer queue before",
  "parity steer queue after",
  "parity steer stop",
  "parity elicitation invalid",
  "parity elicitation t3",
  "parity output caller",
  "parity structured output",
];
let active;
let preview;
const mcpByThread = new Map();
let unreadSteer;
async function callMcp(mcp, name, args) {
  const input = { jsonrpc: "2.0", id: 1, method: "tools/call", params: { name, arguments: args } };
  if (mcp.command) {
    const response = NodeChildProcess.execFileSync(mcp.command, mcp.args, {
      input: JSON.stringify(input) + "\n",
      encoding: "utf8",
      timeout: 15_000,
    });
    return JSON.parse(response).result;
  }
  const headers = {
    ...mcp.http_headers,
    "Content-Type": "application/json",
    Accept: "application/json, text/event-stream",
  };
  const post = (body) =>
    fetch(mcp.url, {
      method: "POST",
      headers,
      body: JSON.stringify(body),
      signal: AbortSignal.timeout(15_000),
    });
  const initialized = await post({
    jsonrpc: "2.0",
    id: 0,
    method: "initialize",
    params: {
      protocolVersion: "2025-06-18",
      capabilities: {},
      clientInfo: { name: "fixture", version: "1" },
    },
  });
  const session = initialized.headers.get("mcp-session-id");
  await initialized.text();
  if (session) headers["mcp-session-id"] = session;
  try {
    await (await post({ jsonrpc: "2.0", method: "notifications/initialized" })).body?.cancel();
    const response = await post(input);
    const body = await response.text();
    const data = body.startsWith("{") ? body : body.match(/^data: (.+)$/m)?.[1];
    if (!data) throw Error(`MCP ${name} returned HTTP ${response.status}`);
    const decoded = JSON.parse(data);
    if (!decoded.result) throw Error(`MCP ${name} returned ${JSON.stringify(decoded.error)}`);
    return decoded.result;
  } finally {
    if (session) {
      const response = await fetch(mcp.url, {
        method: "DELETE",
        headers,
        signal: AbortSignal.timeout(5000),
      });
      await response.body?.cancel();
    }
  }
}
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
  const { id, method, params, result, error } = JSON.parse(line);
  const nativeThread = params?.threadId ?? active?.threadId;
  const reply = (result) => write({ id, result });
  const notify = (method, params) =>
    write({ method, params: { threadId: nativeThread, ...params } });
  if (typeof id === "string" && id.startsWith("fixture-request:")) {
    NodeFS.appendFileSync(
      process.env.T3_CODEX_TURN_TRACE,
      JSON.stringify({ method: "request-reply", ...result, error }) + "\n",
    );
    notify("turn/completed", { turn: { ...active, status: "completed" } });
  } else if (method === "initialize") {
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
    // Node multiplexes independent threads over one connection.
    let sessionId = params.threadId;
    if (!sessionId) {
      const first = process.env.T3_CODEX_TURN_TRACE + ".opened";
      if (NodeFS.existsSync(first)) sessionId = NodeCrypto.randomUUID();
      else {
        NodeFS.writeFileSync(first, "");
        sessionId = rootThreadId;
      }
    }
    mcpByThread.set(
      sessionId,
      params.config?.["mcp_servers.t3"] ?? params.config?.["mcp_servers.t3-code"],
    );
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
    reply({ ...responses.threadStart, thread: { ...responses.threadStart.thread, id: sessionId } });
  } else if (method === "thread/unsubscribe") {
    reply({ status: "unsubscribed" });
    notify("thread/closed", {});
  } else if (method === "turn/start") {
    const prompt = params.input
      .find((item) => item.type === "text")
      ?.text.replace(/^\[T3 Code: [^\n]+\]\n\n/, "");
    const request = prompt?.split("\n\nA program reads the result of this turn")[0];
    const previous = NodeFS.readFileSync(process.env.T3_CODEX_TURN_TRACE, "utf8")
      .trim()
      .split("\n")
      .map(JSON.parse);
    const repeated = previous.some(
      (call) => call.method === method && call.threadId === nativeThread && call.prompt === prompt,
    );
    NodeFS.appendFileSync(
      process.env.T3_CODEX_TURN_TRACE,
      JSON.stringify({ method, threadId: params.threadId, prompt, pid: process.pid }) + "\n",
    );
    active = {
      ...responses.turnStart.turn,
      threadId: nativeThread,
      id: repeated
        ? NodeCrypto.randomUUID()
        : `12345678-1234-4abc-8123-123456789a${(0xb0 + testPrompts.indexOf(request)).toString(16)}`,
    };
    reply({ ...responses.turnStart, turn: active });
    notify("turn/started", { turn: active });
    if (["parity cancel", "parity steer target", "parity title held"].includes(prompt)) continue;
    if (prompt === "parity steer rejected" || prompt === "parity steer stop") continue;
    if (request === "parity output caller") {
      await waitForFile(process.env.T3_CODEX_TURN_OUTPUT_THREAD);
      const threadId = NodeFS.readFileSync(process.env.T3_CODEX_TURN_OUTPUT_THREAD, "utf8");
      const mcp = mcpByThread.get(nativeThread);
      const sent = await callMcp(mcp, "t3_thread_send", {
        threadId,
        message: "parity structured output",
        mode: "steer",
        freshContext: true,
        outputSchema: {
          type: "object",
          required: ["count"],
          properties: { count: { type: "integer" } },
        },
      });
      NodeFS.appendFileSync(
        process.env.T3_CODEX_TURN_TRACE,
        JSON.stringify({ method: "output-send", sent }) + "\n",
      );
    }
    if (request === "parity structured output") {
      const mcp = mcpByThread.get(nativeThread);
      if (!prompt.includes("t3_submit_output"))
        throw Error("Structured output instructions missing");
      const rejected = await callMcp(mcp, "t3_submit_output", { json: '{"count":"wrong"}' });
      const accepted = await callMcp(mcp, "t3_submit_output", { json: '{"count":2}' });
      const threadId = NodeFS.readFileSync(process.env.T3_CODEX_TURN_OUTPUT_THREAD, "utf8");
      const waited =
        accepted.structuredContent &&
        (await callMcp(mcp, "t3_thread_wait", {
          threadId,
          runId: accepted.structuredContent.runId,
          untilOutput: true,
          timeoutMs: 100,
        }));
      NodeFS.appendFileSync(
        process.env.T3_CODEX_TURN_TRACE,
        JSON.stringify({
          method: "output-submit",
          rejected,
          accepted,
          waited,
        }) + "\n",
      );
    }
    if (
      prompt.startsWith("parity legacy") ||
      prompt === "parity patch" ||
      prompt.startsWith("parity elicitation")
    ) {
      const legacy = prompt.startsWith("parity legacy");
      const patch = prompt === "parity patch";
      const url = prompt === "parity elicitation url";
      write({
        id: `fixture-request:${active.id}`,
        method: legacy
          ? "execCommandApproval"
          : patch
            ? "applyPatchApproval"
            : "mcpServer/elicitation/request",
        params:
          legacy || patch
            ? {
                conversationId: nativeThread,
                callId: "legacy",
                cwd: process.cwd(),
                ...(legacy
                  ? { command: ["echo", "fixture"], parsedCmd: [] }
                  : { fileChanges: { "fixture.txt": { type: "delete", content: "fixture" } } }),
              }
            : {
                threadId: nativeThread,
                serverName: prompt === "parity elicitation t3" ? "t3-code-direct" : "fixture",
                message: "Allow access?",
                ...(url
                  ? {
                      mode: "url",
                      url: "https://example.invalid/confirm",
                      elicitationId: "fixture-url",
                    }
                  : {
                      mode: "form",
                      requestedSchema: {
                        type: "object",
                        properties: {
                          persist: { type: "string", enum: ["once", "always"] },
                          answer: { type: "string" },
                        },
                        required: [prompt === "parity elicitation invalid" ? "answer" : "persist"],
                      },
                    }),
              },
      });
      continue;
    }
    const question = prompt.startsWith("parity input");
    const permission = prompt === "parity permission";
    if (question || permission || prompt === "parity accept" || prompt === "parity decline") {
      write({
        id: `fixture-request:${active.id}`,
        method: question
          ? "item/tool/requestUserInput"
          : permission
            ? "item/permissions/requestApproval"
            : "item/fileChange/requestApproval",
        params: {
          threadId: nativeThread,
          turnId: active.id,
          itemId: "fixture-item",
          ...(question
            ? {
                isBlocking: true,
                questions: [
                  {
                    id: "choice",
                    header: "Choice",
                    question: "Continue?",
                    isOther: false,
                    isSecret: false,
                    options: [{ label: "yes", description: "Continue" }],
                  },
                ],
              }
            : permission
              ? {
                  cwd: process.cwd(),
                  startedAtMs: 1785898342000,
                  permissions: { network: { enabled: true } },
                }
              : { reason: "Allow fixture edit?", grantRoot: null, startedAtMs: 1785898342000 }),
        },
      });
      continue;
    }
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
  } else if (method === "turn/steer") {
    NodeFS.appendFileSync(
      process.env.T3_CODEX_TURN_TRACE,
      JSON.stringify({ method, ...params }) + "\n",
    );
    if (params.input[0]?.text === "parity steer unread") {
      unreadSteer = id;
      // Stop can race a provider ending the turn before it reads the pending steer.
      const interrupted = { ...active, status: "interrupted" };
      void waitForFile(process.env.T3_CODEX_STOP_GATE).then(() => {
        if (unreadSteer !== id) return;
        unreadSteer = undefined;
        write({ id, error: { code: -32600, message: "No active turn to steer" } });
        notify("turn/completed", { turn: interrupted });
        notify("thread/status/changed", { status: { type: "idle" } });
      });
      continue;
    }
    if (params.input[0]?.text === "parity steer followup") {
      await waitForFile(process.env.T3_CODEX_STEER_GATE);
      write({ id, error: { code: -32600, message: "No active turn to steer" } });
      notify("turn/completed", { turn: { ...active, status: "completed" } });
      continue;
    }
    if (params.expectedTurnId !== active.id || params.input[0]?.text !== "parity steering input") {
      write({ id, error: { code: -32602, message: "Wrong steering target or input" } });
      continue;
    }
    reply({ turnId: active.id });
    notify("turn/completed", { turn: { ...active, status: "completed" } });
  } else if (method === "turn/interrupt") {
    NodeFS.appendFileSync(
      process.env.T3_CODEX_TURN_TRACE,
      JSON.stringify({ method, ...params }) + "\n",
    );
    reply({});
    if (unreadSteer !== undefined) {
      write({ id: unreadSteer, error: { code: -32600, message: "No active turn to steer" } });
      unreadSteer = undefined;
    }
    notify("turn/completed", { turn: { ...active, status: "interrupted" } });
  } else if (id !== undefined) {
    reply({ data: [] });
  }
}
