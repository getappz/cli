// `t3_preview_list` and `t3_preview_close`. A thread-bound MCP credential can only be seeded for
// Rust, so Node is compared on what an outside client gets.
//
//   node rust/app/tests/preview_tabs_mcp_parity.mjs <Rust binary> [node|rust]
import * as NodeAssert from "node:assert/strict";
import * as NodeFSP from "node:fs/promises";
import * as NodePath from "node:path";
import { open, outcome, paired, seedProject, seedThread } from "./mcp_parity.mjs";

const tools = ["t3_preview_list", "t3_preview_close"];

paired("preview panel tab tools", async ({ native, home, state, client, rpc }, seen) => {
  seedProject(state, home);
  seedThread(state, "main");
  seedThread(state, "other");

  const outside = await client("full-access");
  seen.listed = (await outside.tools()).map((t) => t.name).filter((n) => tools.includes(n));
  seen.list = outcome(await outside.call("t3_preview_list", {}));
  seen.close = outcome(await outside.call("t3_preview_close", { tabId: "tab_1" }));
  if (!native) return;

  const openTab = async (threadId) => {
    const exit = await rpc("preview.open", { threadId, url: "localhost:5173" });
    NodeAssert.equal(exit._tag, "Success", JSON.stringify(exit));
    return exit.value.tabId;
  };
  const first = await openTab("main");
  const second = await openTab("main");
  const foreign = await openTab("other");

  const agent = await client("full-access", "main");
  NodeAssert.deepEqual(
    (await agent.tools()).map((t) => t.name).filter((n) => tools.includes(n)),
    tools,
  );
  const call = async (name, args) => outcome(await agent.call(name, args));
  const ids = (page) => page.sessions.map((s) => s.tabId);
  const page = await call("t3_preview_list", { limit: 1 });
  NodeAssert.deepEqual([ids(page), page.nextCursor], [[first], 1]);
  const rest = await call("t3_preview_list", { cursor: 1 });
  NodeAssert.deepEqual([ids(rest), rest.nextCursor], [[second], null]);

  // Another thread's tab stays open.
  NodeAssert.deepEqual(await call("t3_preview_close", { tabId: foreign }), {});
  NodeAssert.deepEqual(await call("t3_preview_close", { tabId: first }), {});
  NodeAssert.deepEqual(ids(await call("t3_preview_list", {})), [second]);
  const others = await rpc("preview.list", { threadId: "other" });
  NodeAssert.deepEqual(ids(others.value), [foreign]);

  // A run's mode must match its credential, and the harness seeds runs as full-access.
  {
    using db = open(state);
    db.prepare(
      `INSERT INTO native_provider_jobs (run_id,thread_id,project_id,selection,mode,prompt,state)
        VALUES ('other','other','parity-project','{}','read-only','','running')`,
    ).run();
  }
  const reader = await client("read-only", "other");
  const refused = outcome(await reader.call("t3_preview_close", { tabId: foreign }));
  NodeAssert.match(refused.text, /read-only access/);
  NodeAssert.deepEqual(ids(outcome(await reader.call("t3_preview_list", {}))), [foreign]);

  await NodeFSP.writeFile(
    NodePath.join(state, "settings.json"),
    JSON.stringify({
      projectSettingsOverrides: { "parity-project": { enableAgentBrowserAccess: false } },
    }),
  );
  const off = await call("t3_preview_list", {});
  NodeAssert.match(off.text, /browser preview tools are off for this thread/);
});
