// Paired Node/Rust cases for `tool_search`, `tool_call`, `tools.list` and command output.
// Usage: node rust/app/tests/tool_search_parity.mjs <Rust binary> [node|rust]
import * as NodeAssert from "node:assert/strict";
import * as NodeFSP from "node:fs/promises";
import * as NodePath from "node:path";
import { open, outcome, paired, seededAt, seedProject, seedThread } from "./mcp_parity.mjs";

function seedCommand(state, threadId, itemId, status, output, ordinal = 1) {
  using db = open(state);
  const item = {
    id: itemId,
    threadId,
    runId: null,
    nodeId: null,
    providerThreadId: null,
    providerTurnId: null,
    nativeItemRef: null,
    parentItemId: null,
    ordinal,
    status,
    title: null,
    startedAt: seededAt,
    completedAt: seededAt,
    updatedAt: seededAt,
    type: "command_execution",
    input: "echo done",
    output,
  };
  db.prepare(
    `INSERT INTO orchestration_v2_projection_turn_items
       (turn_item_id,thread_id,run_id,node_id,ordinal,type,status,updated_at,payload_json)
       VALUES (?,?,NULL,NULL,?,'command_execution',?,?,?)`,
  ).run(itemId, threadId, ordinal, status, seededAt, JSON.stringify(item));
}

// Rust does not serve `orchestrator_capabilities` yet.
const listedNames = async (client) =>
  (await client.tools())
    .map((tool) => tool.name)
    .filter((name) => name !== "orchestrator_capabilities")
    .toSorted();

paired("saving MCP servers, their secrets and project overrides", async (context, seen) => {
  seedProject(context.state, context.home);
  const update = async (label, patch) => {
    const exit = await context.rpc("server.updateSettings", { patch });
    const secretsDir = NodePath.join(context.state, "secrets");
    const names = (await NodeFSP.readdir(secretsDir)).filter((name) =>
      /^mcp-(env|project)-/.test(name),
    );
    const file = await NodeFSP.readFile(NodePath.join(context.state, "settings.json"), "utf8");
    const onDisk = JSON.parse(file);
    seen[label] = {
      result:
        exit._tag === "Success"
          ? {
              servers: exit.value.mcpServers,
              projects: exit.value.projectSettingsOverrides,
            }
          : "Failure",
      file: { servers: onDisk.mcpServers, projects: onDisk.projectSettingsOverrides },
      secrets: Object.fromEntries(
        await Promise.all(
          names
            .toSorted()
            .map(async (name) => [
              name,
              await NodeFSP.readFile(NodePath.join(secretsDir, name), "utf8"),
            ]),
        ),
      ),
    };
  };
  const variable = (name, rest) => ({ name, value: "", sensitive: true, ...rest });
  const stdio = (env) => ({ transport: { type: "stdio", command: "db-mcp", env } });
  const web = (clientSecret) => ({
    enabled: false,
    transport: {
      type: "http",
      url: "https://example.test/mcp",
      headers: [{ name: "X-Plain", value: "shown" }],
      oauth: { clientId: "client", clientSecret },
    },
  });
  await update("added", {
    mcpServers: {
      db: stdio([variable("TOKEN", { value: "first" }), { name: "PLAIN", value: "shown" }]),
      web: web({ value: "oauth", sensitive: true }),
    },
  });
  await update("echoed", {
    mcpServers: {
      db: stdio([variable("TOKEN", { valueRedacted: true })]),
      web: web({ value: "", sensitive: true, valueRedacted: true }),
    },
  });
  await update("renamed", {
    mcpServers: {
      db: null,
      database: stdio([
        variable("API_TOKEN", {
          valueRedacted: true,
          storedAs: { server: "db", variable: "TOKEN" },
        }),
      ]),
    },
  });
  await update("project", {
    projectSettingsOverrides: {
      "parity-project": {
        mcpServers: {
          web: { enabled: true },
          local: stdio([variable("KEY", { value: "project-key" })]),
        },
      },
    },
  });
  await update("removed", {
    mcpServers: { database: null, web: null },
    projectSettingsOverrides: { "parity-project": null },
  });
  await update("reserved", { mcpServers: { "t3-code": stdio([]) } });
});

paired("tool search, tool call, tool listing and command output", async (context, seen) => {
  seedProject(context.state, context.home);
  seedThread(context.state, "search-thread");

  const outside = await context.client("full-access");
  const plain = await listedNames(outside);
  seen.outsideListsSearch = plain.filter((name) => name === "tool_search" || name === "tool_call");
  seen.outsideCall = outcome(await outside.call("tool_call", { name: "t3_project_list" }));

  const server = { enabled: true, transport: { type: "http", url: "https://example.test/mcp" } };
  const saved = await context.rpc("server.updateSettings", {
    patch: { mcpServers: { docs: server } },
  });
  NodeAssert.equal(saved._tag, "Success");
  const list = async (payload) => {
    const exit = await context.rpc("tools.list", payload);
    // Skills come from the providers' scans of this machine.
    return exit._tag === "Success" ? exit.value.mcpServers : exit.cause[0].error?._tag;
  };
  seen.threadTools = await list({ threadId: "search-thread" });
  seen.projectTools = await list({ projectId: "parity-project" });
  seen.missingThreadTools = await list({ threadId: "no-such-thread" });

  seedCommand(context.state, "search-thread", "command-1", "completed", "done\n");
  const stream = async (itemId) => {
    const exit = await context.rpc("orchestration.subscribeCommandOutput", {
      threadId: "search-thread",
      itemId,
    });
    return exit._tag === "Success"
      ? exit.chunks
      : { error: exit.cause[0].error?._tag, message: exit.cause[0].error?.message };
  };
  seen.settledOutput = await stream("command-1");
  seen.missingOutput = await stream("command-none");
  const long = Array.from({ length: 40_000 }, (_, line) => `line ${line}\n`).join("");
  seedCommand(context.state, "search-thread", "command-2", "completed", long, 2);
  const [frame] = await stream("command-2");
  seen.longOutput = {
    truncated: frame.truncated,
    length: frame.text.length,
    first: frame.text.slice(0, 12),
    last: frame.text.slice(-12),
  };

  // Node keeps thread credentials in memory, so only Rust can be handed one. These assert what
  // Node's `McpToolExposure` and `McpHttpServer` do.
  if (!context.native) return;
  const agent = await context.client("full-access", "search-thread");
  NodeAssert.deepEqual(
    (await listedNames(agent)).filter((name) => name === "tool_search" || name === "tool_call"),
    [],
  );
  for (const args of [{}, { name: "tool_search" }, { name: "t3_nothing" }]) {
    NodeAssert.deepEqual(outcome(await agent.call("tool_call", args)), { rpcError: -32602 });
  }
  const called = await agent.call("tool_call", { name: "t3_project_list", arguments: {} });
  NodeAssert.deepEqual(
    called.structuredContent.projects.map((project) => project.id),
    ["parity-project"],
  );

  const proxy = await context.client("full-access", "search-thread", {
    "t3-tool-exposure": "deferred-proxy",
  });
  NodeAssert.deepEqual(await listedNames(proxy), [
    "delegate_task",
    "task_status",
    "tool_call",
    "tool_search",
  ]);
  const found = (await proxy.call("tool_search", { query: "t3_thread_send" })).structuredContent;
  NodeAssert.equal(found.tools[0].name, "t3_thread_send");
  NodeAssert.ok(found.tools[0].inputSchema);

  const deferred = await context.client("full-access", "search-thread", {
    "t3-tool-exposure": "deferred",
  });
  NodeAssert.deepEqual(await listedNames(deferred), [
    "delegate_task",
    "task_status",
    "tool_search",
  ]);
  const loaded = (await deferred.call("tool_search", { query: "t3_queue" })).structuredContent;
  NodeAssert.equal(loaded.tools[0].name, "t3_queue");
  NodeAssert.equal(loaded.tools[0].inputSchema, undefined);
  NodeAssert.ok((await listedNames(deferred)).includes("t3_queue"));
  NodeAssert.deepEqual(deferred.notified, ["notifications/tools/list_changed"]);
  NodeAssert.deepEqual(proxy.notified, []);
});
