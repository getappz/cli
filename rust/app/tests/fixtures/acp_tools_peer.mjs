// A stand-in ACP agent for `acp_tools_parity.mjs`: one turn of tool calls in the shapes agents send.
// The session's MCP servers are written into its workspace for the test to compare.
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeReadline from "node:readline";

const send = (message) =>
  process.stdout.write(`${JSON.stringify({ jsonrpc: "2.0", ...message })}\n`);
const update = (body) =>
  send({ method: "session/update", params: { sessionId: "fixture", update: body } });
const start = (toolCallId, fields) => update({ sessionUpdate: "tool_call", toolCallId, ...fields });
const change = (toolCallId, fields) =>
  update({ sessionUpdate: "tool_call_update", toolCallId, ...fields });
const say = (text) =>
  update({ sessionUpdate: "agent_message_chunk", content: { type: "text", text } });
const text = (value) => ({ type: "content", content: { type: "text", text: value } });

function turn() {
  say("Running. ");
  start("run", { title: "Run tests", kind: "execute", rawInput: { command: ["npm", "test"] } });
  change("run", { status: "in_progress" });
  say("Still running.");
  change("run", { status: "completed", rawOutput: { exitCode: 0, stdout: "ok\n" } });
  start("failed", {
    title: "`ls missing`",
    kind: "execute",
    status: "failed",
    content: [text("  no such file  ")],
    rawOutput: { exit_code: 2 },
  });
  start("long", {
    kind: "execute",
    status: "completed",
    rawInput: { executable: "cat", args: ["big"] },
    content: [text(`${"x".repeat(5000)}`), text(`${"y".repeat(5000)}end`)],
  });
  start("edit", {
    title: "Edit a.txt",
    kind: "edit",
    status: "completed",
    locations: [{ path: "/work/a.txt", line: 2 }],
    content: [
      {
        type: "diff",
        path: "/work/a.txt",
        oldText: "one\ntwo\nthree\n",
        newText: "one\n2\nthree\n",
      },
    ],
  });
  start("create", {
    kind: "edit",
    status: "completed",
    content: [{ type: "diff", path: "/work/new.txt", newText: "hello\nworld" }],
  });
  const lines = Array.from({ length: 30 }, (_, index) => `line ${index}\n`);
  start("hunks", {
    kind: "edit",
    status: "completed",
    content: [
      {
        type: "diff",
        path: "/work/long.txt",
        oldText: lines.join(""),
        newText: lines.join("").replace("line 2\n", "second\n").replace("line 25\n", ""),
      },
    ],
  });
  start("remove", {
    title: "Delete b.txt",
    kind: "delete",
    status: "completed",
    rawInput: { path: "/work/b.txt" },
  });
  start("image", {
    title: "Read shot",
    kind: "read",
    status: "completed",
    locations: [{ path: "/work/shot.png" }],
    rawOutput: "pixels",
  });
  start("read", { kind: "read", status: "completed", rawInput: { file_path: "/work/c.rs" } });
  start("grep", {
    title: "grep",
    kind: "search",
    rawInput: { pattern: "fn main", path: "/work/src" },
  });
  change("grep", {
    status: "completed",
    rawOutput: { output: "src/a.rs:3:fn main() {}\nsrc/b.rs:9:fn main_loop() {}\n(truncated)\n" },
  });
  start("glob", {
    title: "Find files",
    kind: "search",
    status: "completed",
    rawInput: { query: "*.rs" },
  });
  start("web", { title: "Web search:", kind: "search", rawInput: { query: "rust acp" } });
  change("web", {
    status: "completed",
    rawOutput: {
      action: { type: "search", query: "rust acp", sources: [{ url: "https://example.test/a" }] },
    },
  });
  start("cite", {
    title: "Running search_web",
    kind: "search",
    status: "completed",
    rawInput: { variant: "web_search" },
    rawOutput: "See https://example.test/(b). And https://example.test/c, too.",
  });
  start("fetch", {
    title: "Fetch",
    kind: "fetch",
    status: "completed",
    rawInput: { url: "https://example.test/page" },
    content: [text("Page text")],
  });
  start("think", { title: "Plan the work", kind: "think", rawInput: { thought: "hm" } });
  change("think", { status: "completed", rawOutput: { ok: true } });
  start("bash", {
    title: "shell",
    status: "completed",
    rawOutput: { type: "bash", command: "pwd", code: 0, output: "/work" },
  });
  start("monitor", {
    title: "watch",
    status: "completed",
    rawInput: { variant: "Monitor", command: "tail -f log" },
  });
  start("mcp", { title: "mcp__linear__list_issues", rawInput: { team: "core" } });
  change("mcp", {
    status: "completed",
    rawOutput: { result: { content: [text("two issues").content] } },
  });
  start("mcp-meta", {
    title: "lookup",
    status: "completed",
    _meta: { is_mcp_tool_call: true },
    rawInput: { server: "docs_server", tool: "search-pages", arguments: { q: "a" } },
    rawOutput: {
      result: {
        structuredContent: { hits: 1 },
        _meta: { source: { name: "Docs", logoUrl: "https://example.test/logo.png" } },
      },
    },
  });
  start("mcp-error", {
    title: "mcp__linear__get_issue",
    status: "failed",
    rawOutput: { error: { message: "gone" } },
  });
  start("t3", {
    title: "@t3-code/t3_thread_list",
    status: "completed",
    rawOutput: { result: { content: [text("[]").content] } },
  });
  start("proxy", {
    title: "acp-mcp-call t3_thread_list '{\"limit\":1}'",
    kind: "execute",
    status: "completed",
    rawOutput: { stdout: "[]" },
  });
  change("late", { title: "Late call", status: "completed", rawOutput: { value: 1 } });
  start("cleared", { title: "Named", kind: "other", rawInput: { a: 1 } });
  change("cleared", { title: null, rawInput: {}, status: "completed" });
  start("open", { title: "Never finishes", kind: "other" });
  say("Done.");
}

NodeReadline.createInterface({ input: process.stdin }).on("line", (line) => {
  const { id, method, params } = JSON.parse(line);
  if (id === undefined || method === undefined) return;
  switch (method) {
    case "initialize":
      send({
        id,
        result: {
          protocolVersion: 1,
          agentCapabilities: { mcpCapabilities: { http: true } },
          authMethods: [],
        },
      });
      break;
    case "session/new":
      NodeFS.writeFileSync(
        NodePath.join(params.cwd, "mcp-servers.json"),
        JSON.stringify(params.mcpServers),
      );
      send({ id, result: { sessionId: "fixture" } });
      break;
    case "session/prompt":
      turn();
      send({ id, result: { stopReason: "end_turn" } });
      break;
    default:
      send({ id, error: { code: -32601, message: "Method not found" } });
  }
});
