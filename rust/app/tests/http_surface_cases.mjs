const mcpToolList = {
  method: "POST",
  path: "/mcp",
  declaration: "MCP /mcp",
  body: { jsonrpc: "2.0", id: 1, method: "tools/list" },
};

const protectedResource = {
  name: "MCP protected resource metadata",
  method: "GET",
  path: "/.well-known/oauth-protected-resource/mcp",
  metadataUrls: { resource: "/mcp", authorization_servers: [""] },
};

const authorizationServer = {
  name: "MCP authorization server metadata",
  method: "GET",
  path: "/.well-known/oauth-authorization-server",
  metadataUrls: {
    issuer: "",
    authorization_endpoint: "/oauth/mcp/authorize",
    token_endpoint: "/oauth/mcp/token",
    registration_endpoint: "/oauth/mcp/register",
    revocation_endpoint: "/oauth/mcp/revoke",
  },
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
  {
    ...mcpToolList,
    name: "MCP tool list over forwarded HTTPS",
    headers: { "X-Forwarded-Proto": "https" },
  },
  protectedResource,
  {
    ...protectedResource,
    name: "OAuth protected resource alias",
    path: "/.well-known/oauth-protected-resource",
  },
  authorizationServer,
  ...[protectedResource, authorizationServer].map((entry) => ({
    ...entry,
    name: entry.name + " over forwarded HTTPS",
    headers: { "X-Forwarded-Proto": "https" },
  })),
];
