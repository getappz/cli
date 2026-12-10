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
  const {
    node,
    withoutCliFixture,
    withoutMappedCases,
    anonymousHttpComparisons,
    authenticatedComparisons,
  } = inventory();
  NodeAssert.ok(!withoutCliFixture.includes("app"));
  NodeAssert.ok(withoutMappedCases.commands.includes("app"));
  NodeAssert.ok(withoutMappedCases.commands.includes("workflow store delete"));
  NodeAssert.ok(!withoutMappedCases.commands.includes("project add"));
  NodeAssert.deepEqual(withoutMappedCases.flags, node.flags);
  NodeAssert.deepEqual(
    withoutMappedCases.mcp,
    node.mcp.filter(({ value }) => !Object.hasOwn(authenticatedComparisons.mcp, value)),
  );
  NodeAssert.deepEqual(
    withoutMappedCases.rpc,
    node.rpc.filter((name) => !Object.hasOwn(authenticatedComparisons.rpc, name)),
  );
  NodeAssert.ok(!withoutMappedCases.http.some(({ value }) => value === "GET /oauth/mcp/authorize"));
  for (const declaration of Object.keys(authenticatedComparisons.http)) {
    NodeAssert.ok(
      node.http.some(({ value }) => value === declaration),
      declaration,
    );
  }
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

NodeTest.test("records reviewed gaps alongside declarations on this branch", () => {
  const {
    reviewedGaps,
    candidateTriage,
    withoutMappedCases,
    withoutRustMcpDeclaration,
    withoutRustRpcLiteral,
    authenticatedComparisons,
  } = inventory();
  const reviewed = (name) => reviewedGaps.find((entry) => entry.name === name);
  const candidate = (name) => candidateTriage.find((entry) => entry.name === name);
  NodeAssert.equal(reviewed("terminal.open").status, "absent");
  NodeAssert.match(reviewed("terminal.open").evidence, /529c6644.*14 named cases/);
  NodeAssert.equal(reviewed("orchestration.getThreadFamily").status, "partially-implemented");
  NodeAssert.equal(reviewed("orchestration.forceStopThread").status, "implemented");
  NodeAssert.ok(!withoutRustRpcLiteral.includes("orchestration.forceStopThread"));
  NodeAssert.ok(!withoutMappedCases.rpc.includes("orchestration.forceStopThread"));
  NodeAssert.equal(candidate("pullRequests.generateReviewGuide").status, "absent");
  NodeAssert.equal(candidate("t3_feedback").status, "absent");
  NodeAssert.equal(reviewed("t3_attachment_prepare_upload").status, "implemented");
  NodeAssert.ok(!withoutRustMcpDeclaration.includes("t3_attachment_prepare_upload"));
  NodeAssert.ok(!withoutRustMcpDeclaration.includes("t3_attachment_discard"));
  NodeAssert.equal(candidate("service update").status, "implemented");
  NodeAssert.equal(candidate("__ssh-helper wait-ready").review, "__ssh-helper");
  NodeAssert.equal(candidate("connect publish").status, "implemented");
  NodeAssert.equal(candidate("tool_search").status, "unverified");
  NodeAssert.equal(candidate("device.action").status, "absent");
  NodeAssert.equal(reviewed("t3_background_wait"), undefined);
  NodeAssert.equal(candidate("t3_background_wait").status, "unverified");
  NodeAssert.equal(reviewedGaps.find((entry) => entry.status === "stub").relatedNames.length, 21);
  NodeAssert.ok(withoutMappedCases.rpc.includes("terminal.open"));
  NodeAssert.ok(withoutRustRpcLiteral.includes("terminal.open"));
  NodeAssert.ok(!withoutRustRpcLiteral.includes("orchestration.getThreadFamily"));
  NodeAssert.ok(!withoutRustMcpDeclaration.includes("t3_thread_search"));
  NodeAssert.ok(!withoutRustMcpDeclaration.includes("t3_queue"));
  NodeAssert.deepEqual(authenticatedComparisons.rpc["orchestration.getThreadFamily"], [
    "family from a deleted member",
    "unknown family",
    "family active provider work",
    "family inherited history stops at the forked run",
  ]);
  NodeAssert.deepEqual(authenticatedComparisons.rpc["orchestration.forceStopThread"], [
    "force-stop rejects a superseded run",
    "force-stop settles background work after a completed run",
    "Codex force-stop preserves the sibling and queued follow-up",
  ]);
});
