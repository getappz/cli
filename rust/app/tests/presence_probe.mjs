import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeCrypto from "node:crypto";
import * as NodeSqlite from "node:sqlite";
import * as NodeEvents from "node:events";
import * as NodeFSP from "node:fs/promises";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeURL from "node:url";
import { buildFixtureCodex, withServer, overHttp } from "./fixtures/paired_server.mjs";
import { signIn, withParent } from "./fixtures/paired_parent.mjs";

const root = NodeURL.fileURLToPath(new URL("../../../", import.meta.url));
const [binary, output] = process.argv.slice(2);
NodeAssert.default(binary && output, "Usage: node presence_probe.mjs <Rust binary> <output.json>");
const scratch = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-presence-"));
const template = NodePath.join(scratch, "template");
await NodeFSP.mkdir(NodePath.join(template, "userdata"), { recursive: true });
await NodeFSP.writeFile(
  NodePath.join(template, "gitconfig"),
  "[user]\nname = Offline Probe\nemail = probe@example.invalid\n",
);
const report = {
  base: "0cf5fa866d59576eb5775f2330518ca7b5aaf244",
  sourceHead: NodeChildProcess.execFileSync("git", ["rev-parse", "HEAD"], {
    cwd: root,
    encoding: "utf8",
  }).trim(),
  complete: false,
  semantics:
    "Presence observations only; a listed tool or typed failure does not establish successful behavior.",
  counts: "unverified: focused six-method reconstruction, no global RPC/MCP baseline",
  evidence: {},
  limitations: [
    "Provider subscriptions use custom-path fake Codex: typed unsupported replies, not successful provider setup streams.",
    "Update uses an unknown provider and verifies routing/scopes without downloading or installing.",
    "MCP covers a threadless read credential and a launched full-access fake-Codex thread; other scopes, capabilities and exposure modes remain unverified.",
    "No global RPC enumeration, behavior parity, macOS, live accounts or network-traffic proof.",
  ],
};

async function frames(server, cookie, tag, payload) {
  const response = await fetch(server.origin + "/api/auth/websocket-ticket/rpc", {
    method: "POST",
    headers: { cookie },
    signal: AbortSignal.timeout(5000),
  });
  NodeAssert.default.equal(response.status, 200);
  const { ticket } = await response.json();
  const socket = new WebSocket(
    server.origin.replace("http:", "ws:") +
      "/ws?orchestrationProtocol=2&wsTicket=" +
      encodeURIComponent(ticket),
  );
  const signal = AbortSignal.timeout(5000);
  const observed = [];
  try {
    await NodeEvents.once(socket, "open", { signal });
    const messages = NodeEvents.on(socket, "message", { signal });
    socket.send(JSON.stringify({ _tag: "Request", id: "1", tag, payload, headers: [] }));
    for await (const [event] of messages) {
      const frame = JSON.parse(event.data);
      if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
      if (frame.requestId !== "1") continue;
      observed.push(frame);
      if (frame._tag === "Chunk") {
        socket.send(JSON.stringify({ _tag: "Ack", requestId: "1" }));
        socket.send(JSON.stringify({ _tag: "Interrupt", requestId: "1" }));
      }
      if (frame._tag === "Exit") break;
    }
  } catch (error) {
    if (error.name !== "AbortError") throw error;
    observed.push({ observation: "deadline; quiet is inconclusive" });
  } finally {
    socket.close();
    if (socket.readyState !== WebSocket.CLOSED) await NodeEvents.once(socket, "close");
  }
  return observed;
}

try {
  const codex = await buildFixtureCodex(scratch);
  const settings = () => ({
    providerInstances: { codex: { driver: "codex", enabled: true, config: { binaryPath: codex } } },
  });
  for (const [label, native] of [
    ["node", null],
    ["rust", NodePath.resolve(binary)],
  ]) {
    report.evidence[label] = {};
    await withServer(native, { scratch, template, offline: true, settings }, async (server) => {
      NodeChildProcess.execFileSync("git", ["init", server.workspace], { windowsHide: true });
      const full = await signIn(server, [
        "providers:manage",
        "settings:write",
        "source-control:write",
      ]);
      const read = await signIn(server);
      const cases = [
        ["provider.auth.subscribe", { instanceId: "codex" }],
        ["provider.install.subscribe", { instanceId: "codex" }],
        ["server.updateProvider", { provider: "audit-unknown", instanceId: "audit-unknown" }],
        [
          "subscribeHtmlPreviewTheme",
          { threadId: "audit", theme: { appearance: "dark", colors: {} } },
        ],
        ["subscribeVcsBranch", { cwd: server.workspace }],
        ["subscribeVcsStatus", { cwd: server.workspace, includeRemote: false }],
        ["audit.unknown.control", {}],
      ];
      for (const [tag, payload] of cases) {
        report.evidence[label][tag] = {
          full: await frames(server, full.cookie, tag, payload),
          read: await frames(server, read.cookie, tag, payload),
        };
      }
      try {
        const scopes = ["orchestration:read"];
        const sid = NodeCrypto.randomUUID();
        const iat = Date.now();
        const exp = iat + 600_000;
        {
          using db = new NodeSqlite.DatabaseSync(NodePath.join(server.state, "statev2.sqlite"));
          db.exec("PRAGMA busy_timeout=3000");
          db.prepare(`INSERT INTO auth_sessions
            (session_id,subject,scopes,method,client_label,client_device_type,issued_at,expires_at)
            VALUES (?,'mcp-client',?,'bearer-access-token','Offline fixture','bot',?,?)`).run(
            sid,
            JSON.stringify(scopes),
            new Date(iat).toISOString(),
            new Date(exp).toISOString(),
          );
        }
        const key = await NodeFSP.readFile(
          NodePath.join(server.state, "secrets/server-signing-key.bin"),
        );
        const payload = Buffer.from(
          JSON.stringify({
            v: 1,
            kind: "session",
            sid,
            sub: "mcp-client",
            scopes,
            method: "bearer-access-token",
            iat,
            exp,
          }),
        ).toString("base64url");
        const credential =
          payload + "." + NodeCrypto.createHmac("sha256", key).update(payload).digest("base64url");
        const mcp = overHttp({
          url: server.origin + "/mcp",
          http_headers: { authorization: "Bearer " + credential },
        });
        await mcp("initialize", {
          protocolVersion: "2025-06-18",
          capabilities: {},
          clientInfo: { name: "offline-presence", version: "1" },
        });
        const listed = await mcp("tools/list", {});
        report.evidence[label].threadlessTools =
          listed.result?.tools?.map((tool) => tool.name).sort() ?? listed;
      } catch (error) {
        report.evidence[label].mcpError = error.message;
      }
      for (const tag of ["subscribeHtmlPreviewTheme", "subscribeVcsBranch", "subscribeVcsStatus"]) {
        for (const scope of ["full", "read"]) {
          const observed = report.evidence[label][tag][scope];
          NodeAssert.ok(
            observed.some((frame) => frame._tag === "Chunk"),
            `${label} ${tag} ${scope}: missing chunk`,
          );
          NodeAssert.ok(
            observed.some((frame) =>
              frame.exit?.cause?.some((cause) => cause._tag === "Interrupt"),
            ),
            `${label} ${tag} ${scope}: missing interrupt exit`,
          );
        }
      }
      for (const [tag, expected] of [
        ["provider.auth.subscribe", "ProviderSetupError"],
        ["provider.install.subscribe", "ProviderSetupError"],
        ["server.updateProvider", "ServerProviderUpdateError"],
      ]) {
        NodeAssert.ok(
          report.evidence[label][tag].full.some((frame) =>
            frame.exit?.cause?.some((cause) => cause.error?._tag === expected),
          ),
          `${label} ${tag}: missing typed reply`,
        );
      }
      for (const tag of ["provider.auth.subscribe", "server.updateProvider"]) {
        NodeAssert.ok(
          report.evidence[label][tag].read.some((frame) =>
            frame.exit?.cause?.some(
              (cause) => cause.error?._tag === "EnvironmentAuthorizationError",
            ),
          ),
          `${label} ${tag}: missing scope denial`,
        );
      }
      NodeAssert.ok(
        report.evidence[label]["audit.unknown.control"].full.some((frame) =>
          frame.exit?.cause?.some((cause) => cause._tag === "Die"),
        ),
        `${label}: unknown control did not fail`,
      );
      report.evidence[label].mcpCompleteness =
        "incomplete: threadless read scope only; no launched-thread/device/preview/delegation visibility proof";
    });
    await withParent(
      native,
      { scratch, template, offline: true, settings, runtimeMode: "full-access" },
      async ({ agent }) => {
        const tools = await agent.tools();
        NodeAssert.ok(
          Array.isArray(tools) && tools.length > 0,
          `${label}: missing launched-thread tool list`,
        );
        report.evidence[label].launchedThreadTools = tools.map((tool) => tool.name).sort();
        for (const name of ["delegate_task", "task_status", "task_cancel"]) {
          NodeAssert.ok(
            report.evidence[label].launchedThreadTools.includes(name),
            `${label}: missing ${name}`,
          );
        }
        report.evidence[label].mcpCompleteness =
          "incomplete: threadless read and launched full-access thread listed; device/preview capability visibility and global RPC baseline remain unverified";
      },
    );
  }
  const difference = (left, right) => left.filter((name) => !right.includes(name));
  report.scopedMcpPresence = Object.fromEntries(
    ["threadlessTools", "launchedThreadTools"].map((scope) => {
      const node = report.evidence.node[scope];
      const rust = report.evidence.rust[scope];
      NodeAssert.ok(Array.isArray(node) && Array.isArray(rust), `${scope}: missing listing`);
      return [
        scope,
        {
          node: node.length,
          rust: rust.length,
          nodeOnly: difference(node, rust),
          rustOnly: difference(rust, node),
        },
      ];
    }),
  );
} catch (error) {
  report.error = error.stack;
  process.exitCode = 1;
} finally {
  await NodeFSP.writeFile(
    NodePath.resolve(output),
    JSON.stringify(report, null, 2).replaceAll(scratch.replaceAll("\\", "\\\\"), "<scratch>") +
      "\n",
  );
  await NodeFSP.rm(scratch, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 });
}
