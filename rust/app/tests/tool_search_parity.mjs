// Paired Node/Rust cases for `tool_search`, `tool_call`, `tools.list` and command output.
// Usage: node rust/app/tests/tool_search_parity.mjs <Rust binary> [node|rust]
import { open, outcome, paired, seededAt, seedProject, seedThread } from "./mcp_parity.mjs";

function seedCommand(state, threadId, itemId, status, output) {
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
    ordinal: 1,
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
       VALUES (?,?,NULL,NULL,1,'command_execution',?,?,?)`,
  ).run(itemId, threadId, status, seededAt, JSON.stringify(item));
}

// Rust does not serve `orchestrator_capabilities` yet.
const listedNames = async (client) =>
  (await client.tools())
    .map((tool) => tool.name)
    .filter((name) => name !== "orchestrator_capabilities")
    .toSorted();

paired("tool search, tool call, tool listing and command output", async (context, seen) => {
  seedProject(context.state, context.home);
  seedThread(context.state, "search-thread");

  const outside = await context.client("full-access");
  const plain = await listedNames(outside);
  seen.outsideListsSearch = plain.filter((name) => name === "tool_search" || name === "tool_call");
  seen.outsideCall = outcome(await outside.call("tool_call", { name: "t3_project_list" }));

  const agent = await context.client("full-access", "search-thread");
  seen.plainListsSearch = (await listedNames(agent)).filter(
    (name) => name === "tool_search" || name === "tool_call",
  );
  seen.noName = outcome(await agent.call("tool_call", {}));
  seen.nested = outcome(await agent.call("tool_call", { name: "tool_search" }));
  seen.unknown = outcome(await agent.call("tool_call", { name: "t3_nothing" }));
  seen.called = (
    await agent.call("tool_call", { name: "t3_project_list", arguments: {} })
  ).structuredContent.projects.map((project) => project.id);

  const proxy = await context.client("full-access", "search-thread", {
    "t3-tool-exposure": "deferred-proxy",
  });
  seen.proxyListed = await listedNames(proxy);
  const found = (await proxy.call("tool_search", { query: "t3_thread_send" })).structuredContent;
  seen.proxyFirst = found.tools[0].name;
  seen.proxyHasSchema = found.tools[0].inputSchema !== undefined;

  const deferred = await context.client("full-access", "search-thread", {
    "t3-tool-exposure": "deferred",
  });
  const before = await listedNames(deferred);
  seen.deferredBefore = before;
  const loaded = (await deferred.call("tool_search", { query: "t3_queue" })).structuredContent;
  seen.deferredFirst = loaded.tools[0];
  seen.deferredAdds = (await listedNames(deferred)).includes("t3_queue");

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
});
