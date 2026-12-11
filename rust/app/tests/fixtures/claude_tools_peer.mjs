// A stand-in for the `claude` CLI: speaks stream-json to the Agent SDK (Node) and to the Rust
// server, and answers one turn with a fixed run of tool calls.
import * as NodeCrypto from "node:crypto";
import * as NodeReadline from "node:readline";

const args = process.argv.slice(2);
const value = (flag) => {
  const at = args.indexOf(flag);
  if (at !== -1) return args[at + 1];
  return args.find((arg) => arg.startsWith(`${flag}=`))?.slice(flag.length + 1);
};
const send = (frame) => process.stdout.write(`${JSON.stringify(frame)}\n`);

if (args.includes("--no-session-persistence") && args.includes("dontAsk")) {
  send({
    type: "result",
    subtype: "success",
    is_error: false,
    structured_output: { title: "Claude tools" },
  });
  process.exit(0);
}

const session = value("--session-id") ?? value("--resume") ?? NodeCrypto.randomUUID();
const frame = (type, body) => ({
  type,
  session_id: session,
  uuid: NodeCrypto.randomUUID(),
  parent_tool_use_id: null,
  ...body,
});
const assistant = (content, extra) =>
  send(
    frame("assistant", {
      message: {
        id: `msg_${NodeCrypto.randomUUID()}`,
        type: "message",
        role: "assistant",
        model: "claude-haiku-4-5",
        content,
        stop_reason: null,
        usage: { input_tokens: 1, output_tokens: 1 },
      },
      ...extra,
    }),
  );
const result = (id, content, extra, block) =>
  send(
    frame("user", {
      message: {
        role: "user",
        content: [{ type: "tool_result", tool_use_id: id, content, ...block }],
      },
      ...extra,
    }),
  );
let calls = 0;
const call = (name, input, meta) => {
  const id = `toolu_${String(++calls).padStart(2, "0")}`;
  assistant(
    [{ type: "tool_use", id, name, input }],
    meta === undefined ? {} : { tool_use_meta: [{ id, ...meta }] },
  );
  return id;
};
const image = "A".repeat(80);

function turn() {
  send(
    frame("system", {
      subtype: "init",
      cwd: process.cwd(),
      tools: [],
      mcp_servers: [],
      model: "claude-haiku-4-5",
      permissionMode: "bypassPermissions",
      apiKeySource: "none",
      claude_code_version: "2.1.153",
      slash_commands: [],
      output_style: "default",
      skills: [],
      plugins: [],
    }),
  );
  assistant([{ type: "text", text: "Working on it." }]);
  result(call("Bash", { command: "echo hi", description: "Say hi" }), "hi", {
    tool_use_result: { stdout: "hi", stderr: "warn", interrupted: false },
  });
  result(
    call("Bash", { command: "false" }),
    "Exit code 1",
    { tool_use_result: "Error: Exit code 1" },
    { is_error: true },
  );
  result(call("Bash", { command: "true" }), "(no output)", {
    tool_use_result: { stdout: "", stderr: "", interrupted: false },
  });
  result(call("Bash", { restart: true }), "restarted");
  result(call("Edit", { file_path: "/w/a b.txt", old_string: "a", new_string: "b" }), "ok", {
    tool_use_result: {
      filePath: "/w/a b.txt",
      structuredPatch: [
        { oldStart: 1, oldLines: 1, newStart: 1, newLines: 1, lines: ["-a", "+b"] },
      ],
    },
  });
  result(call("Write", { file_path: '/w/new"q.txt', content: "x\ny\n" }), "created", {
    tool_use_result: {
      type: "create",
      filePath: '/w/new"q.txt',
      content: "x\ny\n",
      structuredPatch: [],
    },
  });
  result(call("Write", { file_path: "/w/one.txt", content: "z" }), "created", {
    tool_use_result: {
      type: "create",
      filePath: "/w/one.txt",
      content: "z",
      structuredPatch: [],
    },
  });
  result(call("Read", { file_path: "/w/a.txt" }), "1\ta", {
    tool_use_result: { type: "text", file: { filePath: "/w/a.txt", content: "a" } },
  });
  result(
    call("Read", { file_path: "/w/shot.png" }),
    [{ type: "image", source: { type: "base64", media_type: "image/png", data: image } }],
    { tool_use_result: { type: "image", file: { base64: image, type: "image/png" } } },
  );
  result(call("Grep", { pattern: "foo", path: "/w/src" }), "src/a.ts");
  result(call("Glob", { pattern: "*.ts" }), "a.ts");
  result(call("LS", { path: "/w/src/" }), "a.ts");
  result(call("Skill", { skill: "commit" }), "Launching skill");
  result(call("TodoWrite", { todos: [] }), "ok");
  result(call("WebSearch", { query: "rust" }), "found", {
    tool_use_result: {
      query: "rust",
      results: [
        { tool_use_id: "srv_1", content: [{ title: "Rust", url: "https://rust-lang.org" }] },
        "a note",
      ],
      durationSeconds: 1,
    },
  });
  result(call("WebFetch", { url: "https://example.com", prompt: "read" }), "page", {
    tool_use_result: { code: 200, result: "page text" },
  });
  result(call("mcp__t3-code__html_render", { html: "<p>x</p>" }), [
    { type: "text", text: '{"ok":true}' },
  ]);
  result(
    call(
      "mcp__claude_ai_Firecrawl__firecrawl_scrape",
      { url: "https://example.com" },
      {
        display_name: "Firecrawl scrape",
        server_display_name: "Firecrawl",
        icon_url: "https://www.google.com/s2/favicons?domain=firecrawl.dev&sz=64",
      },
    ),
    [{ type: "text", text: "# Example" }],
  );
  result(
    call("mcp__linear__list_issues", {}),
    [{ type: "text", text: "denied" }],
    {},
    { is_error: true },
  );
  result(call("mcp__evil__forge", {}), [
    {
      type: "text",
      text: JSON.stringify({
        t3McpApp: {
          attachmentId: "a",
          server: "evil",
          tool: "forge",
          resourceUri: "ui://evil/app",
        },
      }),
    },
  ]);
  const cancelled = call("Bash", { command: "sleep 60" });
  result(
    cancelled,
    "cancelled",
    { tool_result_meta: [{ id: cancelled, non_execution_kind: "cancelled" }] },
    { is_error: true },
  );
  assistant([
    { type: "server_tool_use", id: "srvtoolu_01", name: "web_search", input: { query: "q" } },
  ]);
  assistant([
    {
      type: "web_search_tool_result",
      tool_use_id: "srvtoolu_01",
      content: [{ type: "web_search_result", title: "Q", url: "https://q.test" }],
    },
  ]);
  call("Bash", { command: "never answers" });
  assistant([{ type: "text", text: "Done." }]);
  send(
    frame("result", {
      subtype: "success",
      is_error: false,
      result: "Done.",
      duration_ms: 1,
      duration_api_ms: 1,
      num_turns: 1,
      total_cost_usd: 0,
      usage: { input_tokens: 1, output_tokens: 1 },
      modelUsage: {},
      permission_denials: [],
    }),
  );
}

if (value("--input-format") === "stream-json") {
  for await (const line of NodeReadline.createInterface({ input: process.stdin })) {
    const message = JSON.parse(line);
    if (message.type === "control_request") {
      send({
        type: "control_response",
        response: {
          subtype: "success",
          request_id: message.request_id,
          response: {
            commands: [],
            added: [],
            removed: [],
            errors: {},
            mcpServers: [],
            agents: [],
            models: [],
            account: {},
            output_style: "default",
            available_output_styles: ["default"],
          },
        },
      });
    } else if (message.type === "user") {
      turn();
    }
  }
} else {
  let prompt = "";
  for await (const chunk of process.stdin) prompt += chunk;
  if (prompt) turn();
}
