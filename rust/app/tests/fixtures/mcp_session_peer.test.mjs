import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeEvents from "node:events";
import * as NodeFSP from "node:fs/promises";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeReadline from "node:readline";
import * as NodeTest from "node:test";
import * as NodeURL from "node:url";

NodeTest.test("MCP handoff waits for a turn and retains that thread's configuration", async () => {
  const scratch = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-peer-protocol-"));
  const handoff = NodePath.join(scratch, "mcp.json");
  const peer = NodeChildProcess.spawn(
    process.execPath,
    [NodeURL.fileURLToPath(new URL("./mcp_session_peer.mjs", import.meta.url))],
    {
      env: { ...process.env, T3_PEER_MCP: handoff },
      stdio: ["pipe", "pipe", "pipe"],
      windowsHide: true,
    },
  );
  const closed = NodeEvents.once(peer, "close");
  const lines = NodeReadline.createInterface({ input: peer.stdout })[Symbol.asyncIterator]();
  let id = 0;
  const request = async (method, params) => {
    peer.stdin.write(JSON.stringify({ id: ++id, method, params }) + "\n");
    const line = await lines.next();
    NodeAssert.equal(line.done, false);
    const response = JSON.parse(line.value);
    NodeAssert.equal(response.id, id);
    return response.result;
  };
  try {
    const first = { url: "http://127.0.0.1:1/first" };
    await request("thread/start", { threadId: "first", config: { "mcp_servers.t3": first } });
    await NodeAssert.rejects(NodeFSP.readFile(handoff), { code: "ENOENT" });
    await request("thread/resume", {
      threadId: "second",
      config: { "mcp_servers.t3-code": { url: "http://127.0.0.1:1/second" } },
    });
    const { turn } = await request("turn/start", { threadId: "first", input: [] });
    NodeAssert.equal(turn.threadId, "first");
    const started = JSON.parse((await lines.next()).value);
    NodeAssert.equal(started.method, "turn/started");
    NodeAssert.deepEqual(JSON.parse(await NodeFSP.readFile(handoff, "utf8")), first);
  } finally {
    peer.stdin.end();
    await closed;
    await NodeFSP.rm(scratch, { recursive: true, force: true });
  }
});
