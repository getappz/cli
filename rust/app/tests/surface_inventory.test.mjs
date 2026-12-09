import * as NodeAssert from "node:assert/strict";
import * as NodeTest from "node:test";
import { inventory } from "./surface_inventory.mjs";

NodeTest.test("discovers each migration surface from current source", () => {
  const { node, rust, recordedCli } = inventory();
  NodeAssert.ok(node.commands.includes("workflow store delete"));
  NodeAssert.ok(node.commands.includes("connect logout"));
  NodeAssert.ok(node.flags.some(({ value }) => value === "log-ws-events"));
  NodeAssert.ok(node.mcp.some(({ value }) => value === "tool_search"));
  NodeAssert.ok(node.rpc.includes("orchestration.launchThread"));
  NodeAssert.ok(node.http.some(({ value }) => value === "POST /api/hooks/:hookId/:token"));
  NodeAssert.ok(node.http.some(({ value }) => value === "MCP /mcp"));
  NodeAssert.ok(rust.commands.includes("workflow store delete"));
  NodeAssert.ok(rust.flags.some(({ value }) => value === "--no-browser"));
  NodeAssert.ok(rust.mcp.some(({ value }) => value === "t3_thread_launch"));
  NodeAssert.ok(rust.mcp.some(({ value }) => value === "t3_skill_list"));
  NodeAssert.ok(rust.rpc.includes("server.probe"));
  NodeAssert.ok(rust.http.some(({ value }) => value === "/api/auth/browser-session"));
  NodeAssert.ok(
    recordedCli.app.some(({ name, listedInManifest }) => name === "help-app" && !listedInManifest),
  );
  NodeAssert.ok(recordedCli["project add"].some(({ name }) => name === "project-add-with-color"));
});

NodeTest.test("tracks declarations without a mapped case and names the HTTP comparisons", () => {
  const { node, withoutCliFixture, withoutMappedCases, anonymousHttpComparisons } = inventory();
  NodeAssert.ok(!withoutCliFixture.includes("app"));
  NodeAssert.ok(withoutMappedCases.commands.includes("app"));
  NodeAssert.ok(withoutMappedCases.commands.includes("workflow store delete"));
  NodeAssert.ok(!withoutMappedCases.commands.includes("project add"));
  NodeAssert.deepEqual(withoutMappedCases.flags, node.flags);
  NodeAssert.deepEqual(withoutMappedCases.mcp, node.mcp);
  NodeAssert.deepEqual(withoutMappedCases.rpc, node.rpc);
  NodeAssert.ok(withoutMappedCases.http.some(({ value }) => value === "GET /oauth/mcp/authorize"));
  NodeAssert.deepEqual(anonymousHttpComparisons["GET /.well-known/oauth-protected-resource/mcp"], [
    "MCP protected resource metadata",
    "MCP protected resource metadata over forwarded HTTPS",
  ]);
  NodeAssert.deepEqual(anonymousHttpComparisons["GET /.well-known/oauth-authorization-server"], [
    "MCP authorization server metadata",
    "MCP authorization server metadata over forwarded HTTPS",
  ]);
  NodeAssert.ok(!withoutMappedCases.http.some(({ value }) => value === "MCP /mcp"));
  for (const declaration of Object.keys(anonymousHttpComparisons)) {
    NodeAssert.ok(
      node.http.some(({ value }) => value === declaration),
      declaration,
    );
  }
  NodeAssert.deepEqual(anonymousHttpComparisons["MCP /mcp"], [
    "MCP tool list",
    "MCP unsupported authorization scheme",
    "MCP invalid client credential",
    "MCP invalid agent credential",
    "MCP tool list over forwarded HTTPS",
  ]);
  NodeAssert.deepEqual(anonymousHttpComparisons["POST /api/auth/websocket-ticket/:use"], [
    "RPC WebSocket ticket",
    "media WebSocket ticket",
  ]);
});

NodeTest.test("keeps reviewed implementation gaps in the unresolved inventory", () => {
  const { reviewedGaps, withoutMappedCases, withoutRustMcpDeclaration, withoutRustRpcLiteral } =
    inventory();
  NodeAssert.deepEqual(
    reviewedGaps.map(({ name }) => name),
    ["terminal.open", "orchestration.getThreadFamily", "t3_thread_search", "t3_queue"],
  );
  for (const { surface, name, status } of reviewedGaps) {
    NodeAssert.equal(status, "missing-rust-handler");
    if (surface === "rpc") {
      NodeAssert.ok(withoutMappedCases.rpc.includes(name), name);
      NodeAssert.ok(withoutRustRpcLiteral.includes(name), name);
    } else {
      NodeAssert.ok(
        withoutMappedCases.mcp.some(({ value }) => value === name),
        name,
      );
      NodeAssert.ok(withoutRustMcpDeclaration.includes(name), name);
    }
  }
});
