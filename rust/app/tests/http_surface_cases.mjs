const mcpToolList = {
  method: "POST",
  path: "/mcp",
  declaration: "MCP /mcp",
  body: { jsonrpc: "2.0", id: 1, method: "tools/list" },
};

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
  { ...mcpToolList, name: "MCP tool list" },
  {
    ...mcpToolList,
    name: "MCP unsupported authorization scheme",
    headers: { Authorization: "Basic dGVzdA==" },
  },
  {
    ...mcpToolList,
    name: "MCP invalid client credential",
    headers: { Authorization: "bearer invalid.client" },
  },
  {
    ...mcpToolList,
    name: "MCP invalid agent credential",
    headers: { Authorization: "Bearer invalid-agent" },
  },
];
