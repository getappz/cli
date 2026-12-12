// A Codex app-server that hands the thread's T3 MCP server to the test, and whose turns never
// end, so the test can call MCP tools as that thread.
import * as NodeCrypto from "node:crypto";
import * as NodeFS from "node:fs";
import * as NodeReadline from "node:readline";

const { responses } = JSON.parse(
  NodeFS.readFileSync(
    new URL(
      "../../../../apps/server/src/provider/testFixtures/codexMultiAgentWire.json",
      import.meta.url,
    ),
    "utf8",
  ),
);
const write = (message) => process.stdout.write(JSON.stringify(message) + "\n");
let thread;

for await (const line of NodeReadline.createInterface({ input: process.stdin })) {
  const { id, method, params } = JSON.parse(line);
  if (id === undefined || method === undefined) continue;
  const reply = (result) => write({ id, result });
  if (method === "initialize") {
    reply({
      userAgent: "codex-cli/0.159.0",
      codexHome: process.cwd(),
      platformFamily: "unix",
      platformOs: "linux",
    });
  } else if (method === "account/read") {
    reply({ account: { type: "apiKey" }, requiresOpenaiAuth: false });
  } else if (method === "thread/start" || method === "thread/resume") {
    thread = params.threadId ?? NodeCrypto.randomUUID();
    const mcp = params.config?.["mcp_servers.t3"] ?? params.config?.["mcp_servers.t3-code"];
    try {
      // Only the first thread's: the test's own.
      NodeFS.writeFileSync(process.env.T3_PEER_MCP, JSON.stringify(mcp), { flag: "wx" });
    } catch (error) {
      if (error.code !== "EEXIST") throw error;
    }
    reply({
      ...responses.threadStart,
      thread: { ...responses.threadStart.thread, id: thread, sessionId: thread },
    });
  } else if (method === "turn/start") {
    const turn = { ...responses.turnStart.turn, threadId: thread, id: NodeCrypto.randomUUID() };
    reply({ ...responses.turnStart, turn });
    write({ method: "turn/started", params: { threadId: params.threadId, turn } });
  } else {
    reply({ data: [] });
  }
}
