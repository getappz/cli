export const anonymousHttpCases = [
  { name: "project snapshot", method: "GET", path: "/api/projects" },
  { name: "project mutation", method: "POST", path: "/api/projects/mutate", body: {} },
  { name: "orchestration shell snapshot", method: "GET", path: "/api/orchestration/shell" },
  {
    name: "RPC WebSocket ticket",
    method: "POST",
    path: "/api/auth/websocket-ticket/rpc",
    declaration: "POST /api/auth/websocket-ticket/:use",
    body: {},
  },
  {
    name: "media WebSocket ticket",
    method: "POST",
    path: "/api/auth/websocket-ticket/media",
    declaration: "POST /api/auth/websocket-ticket/:use",
    body: {},
  },
  {
    name: "MCP tool list",
    method: "POST",
    path: "/mcp",
    declaration: "MCP /mcp",
    body: { jsonrpc: "2.0", id: 1, method: "tools/list" },
  },
];
