// A Codex app-server that hands the thread's T3 MCP server to the test, whose turns stay open so
// the test can call MCP tools as that thread.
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
const threads = new Map();
let testThread;
let ending;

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
    const thread = params.threadId ?? NodeCrypto.randomUUID();
    const mcp = params.config?.["mcp_servers.t3"] ?? params.config?.["mcp_servers.t3-code"];
    threads.set(thread, mcp);
    reply({
      ...responses.threadStart,
      thread: { ...responses.threadStart.thread, id: thread, sessionId: thread },
    });
  } else if (method === "turn/start") {
    // Publishing on thread/start lets the probe observe tools before a turn ever reaches us.
    const mcp = threads.get(params.threadId);
    if (mcp) {
      try {
        NodeFS.writeFileSync(process.env.T3_PEER_MCP, JSON.stringify(mcp), { flag: "wx" });
        testThread = params.threadId;
      } catch (error) {
        if (error.code !== "EEXIST") throw error;
      }
    }
    const turn = {
      ...responses.turnStart.turn,
      threadId: params.threadId,
      id: NodeCrypto.randomUUID(),
    };
    reply({ ...responses.turnStart, turn });
    write({ method: "turn/started", params: { threadId: params.threadId, turn } });
    // The test ends its own thread's open turn by creating this file, which may already be there:
    // in a Git workspace the turn can reach the provider after the test has acted.
    if (params.threadId === testThread) {
      const end = process.env.T3_PEER_MCP + ".end";
      clearInterval(ending);
      ending = setInterval(() => {
        if (!NodeFS.statSync(end, { throwIfNoEntry: false })?.size) return;
        clearInterval(ending);
        NodeFS.rmSync(end);
        write({
          method: "turn/completed",
          params: { threadId: params.threadId, turn: { ...turn, status: "completed" } },
        });
      }, 50);
      // Not persistent: the provider still exits when the server closes its input.
      ending.unref();
    }
    // A turn whose prompt says `[answer]` reports and ends at once; every other turn stays open.
    const prompt = params.input.find(({ type }) => type === "text")?.text ?? "";
    if (prompt.includes("[answer]")) {
      const item = {
        type: "agentMessage",
        id: NodeCrypto.randomUUID(),
        text: "the report",
        phase: "final_answer",
        memoryCitation: null,
      };
      const at = { threadId: params.threadId, turnId: turn.id };
      write({
        method: "item/started",
        params: { ...at, startedAtMs: 1785898342000, item: { ...item, text: "" } },
      });
      write({ method: "item/completed", params: { ...at, completedAtMs: 1785898343000, item } });
      write({
        method: "turn/completed",
        params: { threadId: params.threadId, turn: { ...turn, status: "completed" } },
      });
    }
  } else if (method === "turn/steer") {
    reply({ turnId: params.expectedTurnId });
  } else if (method === "turn/interrupt") {
    reply({});
    write({
      method: "turn/completed",
      params: {
        threadId: params.threadId,
        turn: { ...responses.turnStart.turn, id: params.turnId, status: "interrupted" },
      },
    });
  } else {
    reply({ data: [] });
  }
}
