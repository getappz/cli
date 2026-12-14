// One server with one running "parent" thread, called over MCP as that thread. The provider is a
// fixture Codex that hands the test the thread's MCP server.
import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeEvents from "node:events";
import * as NodeFSP from "node:fs/promises";
import * as NodePath from "node:path";
import * as NodeReadline from "node:readline";
import * as NodeSqlite from "node:sqlite";

import { overHttp, waitFor, withServer } from "./paired_server.mjs";

async function dispatch({ origin, cookie }, tag, payload) {
  const ticketResponse = await fetch(origin + "/api/auth/websocket-ticket/rpc", {
    method: "POST",
    headers: { cookie },
  });
  NodeAssert.equal(ticketResponse.status, 200);
  const { ticket } = await ticketResponse.json();
  const socket = new WebSocket(
    origin.replace("http:", "ws:") +
      "/ws?orchestrationProtocol=2&wsTicket=" +
      encodeURIComponent(ticket),
  );
  const signal = AbortSignal.timeout(30_000);
  try {
    await NodeEvents.once(socket, "open", { signal });
    const messages = NodeEvents.on(socket, "message", { signal });
    socket.send(JSON.stringify({ _tag: "Request", id: "1", tag, headers: [], payload }));
    for await (const [event] of messages) {
      const frame = JSON.parse(event.data);
      if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
      if (frame._tag === "Exit" && frame.requestId === "1") return frame.exit;
    }
  } finally {
    socket.close();
  }
}

/** The stdio bridge Rust gives a provider. */
function overStdio({ command, args }, env, children) {
  const child = NodeChildProcess.spawn(command, args, {
    env,
    stdio: ["pipe", "pipe", "inherit"],
    windowsHide: true,
  });
  children.push(child);
  const lines = NodeReadline.createInterface({ input: child.stdout })[Symbol.asyncIterator]();
  return async (method, params) => {
    child.stdin.write(JSON.stringify({ jsonrpc: "2.0", id: 1, method, params }) + "\n");
    const { value } = await lines.next();
    NodeAssert.ok(value, "The MCP bridge closed");
    return JSON.parse(value);
  };
}

async function mcpClient(post) {
  await post("initialize", {
    protocolVersion: "2025-06-18",
    capabilities: {},
    clientInfo: { name: "paired parent", version: "1" },
  });
  return {
    tools: async () => (await post("tools/list", {})).result.tools,
    call: async (name, args) => {
      const data = await post("tools/call", { name, arguments: args });
      return data.error ? { isError: true, rpcError: data.error } : data.result;
    },
  };
}

/** Signs a browser in to `server` and returns its RPC caller. */
export async function signIn({ origin, cli }, scopes = []) {
  const credential = cli(
    "pair",
    "--scope",
    "orchestration:read",
    "--scope",
    "orchestration:operate",
    "--scope",
    "terminal:operate",
    ...scopes.flatMap((scope) => ["--scope", scope]),
  )
    .match(/^Token: (.+)$/m)[1]
    .trim();
  const browser = await fetch(origin + "/api/auth/browser-session", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ credential }),
  });
  NodeAssert.equal(browser.status, 200);
  await browser.body.cancel();
  const session = { origin, cookie: browser.headers.getSetCookie()[0].split(";", 1)[0] };
  return Object.assign((tag, payload) => dispatch(session, tag, payload), {
    cookie: session.cookie,
  });
}

/** Starts one server with one running parent thread and runs `run` as that thread. */
export async function withParent(
  native,
  { scratch, settings, runtimeMode, scopes = [], template, offline = false },
  run,
) {
  await withServer(native, { scratch, settings, template, offline }, async (server) => {
    const { state, env, mcpFile, restart, logs } = server;
    const children = [];
    try {
      using db = new NodeSqlite.DatabaseSync(NodePath.join(state, "statev2.sqlite"), {
        readOnly: true,
      });
      db.exec("PRAGMA busy_timeout=5000");
      const { project_id: projectId } = db
        .prepare("SELECT project_id FROM projection_projects")
        .get();
      const ui = await signIn(server, scopes);
      const launched = await ui("orchestration.launchThread", {
        commandId: "parent",
        threadId: "parent",
        projectId,
        title: "Parent",
        modelSelection: { instanceId: "codex", model: "gpt-5.4" },
        runtimeMode: runtimeMode ?? "auto-accept-edits",
        interactionMode: "default",
        workspaceStrategy: { type: "root" },
        initialMessage: { text: "hold", attachments: [] },
      });
      NodeAssert.equal(launched._tag, "Success", JSON.stringify(launched));
      const mcp = await waitFor(
        () => NodeFSP.readFile(mcpFile, "utf8").then(JSON.parse, () => undefined),
        () => "The provider was not opened\n" + logs(),
      );
      const post = mcp.url ? overHttp(mcp) : overStdio(mcp, env, children);
      const endTurn = () => NodeFSP.writeFile(mcpFile + ".end", "end");
      const agent = await mcpClient(post);
      const session = { origin: server.origin, cookie: ui.cookie };
      await run({ agent, db, state, ui, endTurn, restart, session, server, cookie: ui.cookie });
    } finally {
      for (const bridge of children) bridge.kill();
    }
  });
}
