// Paired Node/Rust cases for `orchestrator_capabilities` (as a thread and without one) and for
// the provider RPCs Node answers through a live session, asked where no session is open. The only
// runnable provider is a fixture Codex. Needs rustc.
//
//   node rust/app/tests/provider_capabilities_parity.mjs <Rust binary> [node|rust]
import * as NodeAssert from "node:assert/strict";
import * as NodeCrypto from "node:crypto";
import * as NodeEvents from "node:events";
import * as NodeFSP from "node:fs/promises";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import * as NodeTest from "node:test";
import * as NodeUtil from "node:util";

import { withParent } from "./fixtures/paired_parent.mjs";
import { buildFixtureCodex } from "./fixtures/paired_server.mjs";

const [binary, selected] = process.argv.slice(2);
NodeAssert.ok(binary, "Usage: node provider_capabilities_parity.mjs <Rust binary> [node|rust]");
const scratch = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-capabilities-"));
const codex = await buildFixtureCodex(scratch);
const notExecutable = NodePath.join(scratch, "not-executable.txt");
await NodeFSP.writeFile(notExecutable, "not a program");
const scratchJson = JSON.stringify(scratch).slice(1, -1);
const outcomes = new Map();
NodeTest.after(() =>
  NodeFSP.rm(scratch, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 }),
);

const settings = (home) => ({
  providerInstances: {
    codex: { driver: "codex", enabled: true, config: { binaryPath: codex } },
    "codex-work": {
      driver: "codex",
      displayName: "Work: Codex (beta)",
      enabled: true,
      config: { binaryPath: codex },
    },
    off: { driver: "codex", enabled: false, config: { binaryPath: codex } },
    broken: { driver: "codex", enabled: true, config: { binaryPath: notExecutable } },
    ...Object.fromEntries(
      ["pi", "opencode", "claudeAgent"].map((driver) => [
        "no-" + driver.toLowerCase(),
        { driver, enabled: true, config: { binaryPath: NodePath.join(home, "no-" + driver) } },
      ]),
    ),
  },
  favorites: [{ provider: "codex", model: "gpt-5.4-mini" }],
  providerModelPreferences: { "codex-work": { hiddenModels: ["gpt-5.4"], modelOrder: [] } },
});

/**
 * The first value a stream sends, its exit, or "open" when it stays quiet. With `interrupt`, the
 * stream is interrupted after its first value and the causes of its closing exit are added.
 */
async function firstValue({ origin, cookie }, tag, payload, { interrupt = false } = {}) {
  const ticket = await fetch(origin + "/api/auth/websocket-ticket/rpc", {
    method: "POST",
    headers: { cookie },
  }).then((response) => response.json());
  const socket = new WebSocket(
    origin.replace("http:", "ws:") +
      "/ws?orchestrationProtocol=2&wsTicket=" +
      encodeURIComponent(ticket.ticket),
  );
  const signal = AbortSignal.timeout(3_000);
  let first;
  try {
    await NodeEvents.once(socket, "open");
    const messages = NodeEvents.on(socket, "message", { signal });
    socket.send(JSON.stringify({ _tag: "Request", id: "1", tag, headers: [], payload }));
    for await (const [event] of messages) {
      const frame = JSON.parse(event.data);
      if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
      if (frame._tag === "Chunk" && frame.requestId === "1") {
        first = { chunk: frame.values };
        if (!interrupt) return first;
        socket.send(JSON.stringify({ _tag: "Interrupt", requestId: "1" }));
      }
      if (frame._tag === "Exit" && frame.requestId === "1") {
        if (!first) return exitOutcome(frame.exit);
        return { ...first, closed: frame.exit.cause?.map((cause) => cause._tag) };
      }
    }
  } catch (error) {
    if (error.name === "AbortError") return first ? { ...first, closed: "never" } : "open";
    throw error;
  } finally {
    socket.close();
  }
}

function exitOutcome(exit) {
  if (exit._tag === "Success") return { value: exit.value };
  const error = exit.cause?.[0]?.error;
  return error ? { error } : { defect: true };
}

/** A bearer credential bound to no thread. */
async function threadless(state, access) {
  const sid = NodeCrypto.randomUUID();
  const scopes = ["orchestration:read", "orchestration:operate"];
  if (access === "full-access") scopes.push("settings:write", "source-control:write");
  const iat = Date.now();
  const exp = iat + 600_000;
  {
    using db = new NodeSqlite.DatabaseSync(NodePath.join(state, "statev2.sqlite"));
    db.exec("PRAGMA busy_timeout=3000");
    db.prepare(
      `INSERT INTO auth_sessions
        (session_id,subject,scopes,method,client_label,client_device_type,issued_at,expires_at)
        VALUES (?,'mcp-client',?,'bearer-access-token','Parity fixture','bot',?,?)`,
    ).run(sid, JSON.stringify(scopes), new Date(iat).toISOString(), new Date(exp).toISOString());
  }
  const key = await NodeFSP.readFile(NodePath.join(state, "secrets/server-signing-key.bin"));
  const claims = { v: 1, kind: "session", sid, sub: "mcp-client", scopes };
  Object.assign(claims, { method: "bearer-access-token", rtc: access, iat, exp });
  if (access === "approval-required") claims.mcp = 1;
  const payload = Buffer.from(JSON.stringify(claims)).toString("base64url");
  return payload + "." + NodeCrypto.createHmac("sha256", key).update(payload).digest("base64url");
}

async function threadlessCall(origin, token, args) {
  const post = async (method, params, session) => {
    const response = await fetch(origin + "/mcp", {
      method: "POST",
      headers: {
        authorization: "Bearer " + token,
        accept: "application/json, text/event-stream",
        "content-type": "application/json",
        "mcp-protocol-version": "2025-06-18",
        ...(session ? { "mcp-session-id": session } : {}),
      },
      body: JSON.stringify({ jsonrpc: "2.0", id: 1, method, params }),
    });
    const text = await response.text();
    NodeAssert.equal(response.status, 200, text);
    const line = text.split("\n").find((entry) => entry.startsWith("data: "));
    return {
      session: response.headers.get("mcp-session-id"),
      data: JSON.parse(line?.slice(6) ?? text),
    };
  };
  const { session } = await post("initialize", {
    protocolVersion: "2025-06-18",
    capabilities: {},
    clientInfo: { name: "capabilities parity", version: "1" },
  });
  const { data } = await post(
    "tools/call",
    { name: "orchestrator_capabilities", arguments: args },
    session,
  );
  return data.error ? { isError: true, rpcError: data.error } : data.result;
}

function capabilities(result) {
  if (result.rpcError || (result.isError && !result.structuredContent?.code)) return "rejected";
  if (result.isError) {
    return { code: result.structuredContent.code, message: result.structuredContent.message };
  }
  const answer = JSON.parse(
    JSON.stringify(result.structuredContent).replaceAll(scratchJson, "<scratch>"),
  );
  // Only a Node server run from source seeds the replay agent.
  answer.providers = answer.providers.filter(
    (provider) => provider.providerInstanceId !== "devReplay",
  );
  return answer;
}

const searches = {
  none: {},
  provider: { search: "codex" },
  "provider part": { search: "work" },
  "punctuated provider": { search: "(beta)" },
  "punctuated name": { search: "work: codex" },
  "provider and model": { search: "codex mini" },
  model: { search: "MINI" },
  "no match": { search: "zzz" },
  padded: { search: "  mini  " },
  blank: { search: "   " },
  long: { search: "x".repeat(201) },
};

async function cases({ agent, db, state, ui, endTurn }, server) {
  const seen = {};
  for (const [label, args] of Object.entries(searches)) {
    seen["thread " + label] = capabilities(await agent.call("orchestrator_capabilities", args));
  }
  const { project_id: projectId } = db.prepare("SELECT project_id FROM projection_projects").get();
  const updated = await ui("server.updateSettings", {
    patch: {
      projectSettingsOverrides: {
        [projectId]: { providerInstances: { codex: { enabled: false } } },
      },
    },
  });
  seen["project disable saved"] = updated._tag;
  const afterDisable = capabilities(await agent.call("orchestrator_capabilities", {}));
  seen["thread project disabled"] = afterDisable.providers?.find(
    (provider) => provider.providerInstanceId === "codex",
  );
  for (const access of ["full-access", "approval-required"]) {
    const token = await threadless(state, access);
    seen["threadless " + access] = capabilities(await threadlessCall(server.origin, token, {}));
  }

  // Targets the shared provider snapshot decides: a built-in Claude both servers find
  // unauthenticated, a default instance, and the parent's model and options inherited.
  for (const [label, target] of Object.entries({
    "built-in Claude": { providerInstanceId: "claudeAgent" },
    "default Grok Build": { providerInstanceId: "cursor" },
    "inherited options": { driverKind: "codex" },
  })) {
    const result = await agent.call("create_threads", { threads: [{ title: label, target }] });
    if (result.isError) {
      const { code, message } = JSON.parse(result.content[0].text);
      seen["target " + label] = { code, message };
    } else {
      seen["target " + label] = result.structuredContent.threads.map(
        ({ threadId: _threadId, link: _link, ...thread }) => thread,
      );
    }
  }

  const created = await agent.call("create_threads", { threads: [{ title: "Idle" }] });
  const idle = created.structuredContent.threads[0].threadId;
  const rpc = (tag, payload, options) => firstValue(server, tag, payload, options);
  for (const [label, thread] of [
    ["missing", "missing-thread"],
    ["idle", idle],
  ]) {
    const signIn = { threadId: thread, providerThreadId: "provider-thread", server: "linear" };
    seen[label + " sign-in start"] = await rpc("provider.mcpSignIn.start", signIn);
    seen[label + " sign-in complete"] = await rpc("provider.mcpSignIn.complete", {
      ...signIn,
      callbackUrl: "http://localhost:1/callback?code=x",
    });
    seen[label + " feedback"] = JSON.parse(
      JSON.stringify(await rpc("provider.uploadFeedback", { threadId: thread })).replaceAll(
        idle,
        "<idle>",
      ),
    );
    seen[label + " prompt suggestion"] = await rpc(
      "orchestration.subscribePromptSuggestion",
      { threadId: thread },
      { interrupt: true },
    );
  }
  await endTurn();
  return seen;
}

for (const [name, native] of [
  ["node", undefined],
  ["rust", NodePath.resolve(binary)],
]) {
  if (selected && selected !== name) continue;
  NodeTest.test(name + " capabilities and provider sessions", { timeout: 600_000 }, () =>
    withParent(native, { scratch, settings, scopes: ["providers:manage"] }, async (parent) => {
      const seen = await cases(parent, parent.session);
      outcomes.set(name, seen);
      if (selected || process.env.DUMP) console.log("SEEN " + JSON.stringify(seen));
    }),
  );
}

NodeTest.test("Node and Rust answered alike", { skip: selected !== undefined }, () => {
  const node = outcomes.get("node");
  const rust = outcomes.get("rust");
  NodeAssert.ok(node && rust, "both servers must have run");
  const differences = Object.keys(node)
    .filter((label) => !NodeUtil.isDeepStrictEqual(node[label], rust[label]))
    .map((label) => ({ label, node: node[label], rust: rust[label] }));
  NodeAssert.deepEqual(differences, []);
});
