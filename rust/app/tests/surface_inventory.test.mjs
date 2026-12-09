import assert from "node:assert/strict";
import test from "node:test";
import { inventory } from "./surface_inventory.mjs";

test("discovers each migration surface from current source", () => {
  const { node, rust, recordedCli } = inventory();
  assert.ok(node.commands.includes("workflow store delete"));
  assert.ok(node.commands.includes("connect logout"));
  assert.ok(node.flags.some(({ value }) => value === "log-ws-events"));
  assert.ok(node.mcp.some(({ value }) => value === "tool_search"));
  assert.ok(node.rpc.includes("orchestration.launchThread"));
  assert.ok(node.http.some(({ value }) => value === "POST /api/hooks/:hookId/:token"));
  assert.ok(node.http.some(({ value }) => value === "MCP /mcp"));
  assert.ok(rust.commands.includes("workflow store delete"));
  assert.ok(rust.flags.some(({ value }) => value === "--no-browser"));
  assert.ok(rust.mcp.some(({ value }) => value === "t3_thread_launch"));
  assert.ok(rust.mcp.some(({ value }) => value === "t3_skill_list"));
  assert.ok(rust.rpc.includes("server.probe"));
  assert.ok(rust.http.some(({ value }) => value === "/api/auth/browser-session"));
  assert.ok(
    recordedCli.app.some(({ name, listedInManifest }) => name === "help-app" && !listedInManifest),
  );
  assert.ok(recordedCli["project add"].some(({ name }) => name === "project-add-with-color"));
});
