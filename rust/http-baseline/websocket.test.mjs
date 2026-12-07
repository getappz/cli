import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeCrypto from "node:crypto";
import * as NodeEvents from "node:events";
import * as NodeFSP from "node:fs/promises";
import * as NodeHttp from "node:http";
import * as NodeNet from "node:net";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import * as NodeTimersPromises from "node:timers/promises";
import * as NodeURL from "node:url";
import { verifyBoundClient, verifyWireFrames } from "./ws-bound-client.mjs";

let invocation = process.argv.slice(2);
const serve = invocation[0] === "--serve";
const serveMode = serve ? invocation[2] : undefined;
const serveHostFlags = new Map([
  [undefined, ["--host", "127.0.0.1"]],
  ["--default-host", []],
  ["--lan", ["--lan"]],
  ["--dual-stack", ["--host", "::"]],
]);
if (serve) {
  NodeAssert.default.ok(
    invocation[1] && invocation.length <= 3 && serveHostFlags.has(serveMode),
    "pass --serve followed by the t3 executable and optionally --default-host, --lan, or --dual-stack",
  );
}

const reservation = NodeNet.createServer().listen(
  0,
  serveMode === "--dual-stack" ? "::1" : "127.0.0.1",
);
await NodeEvents.once(reservation, "listening");
const { port } = reservation.address();
reservation.close();
await NodeEvents.once(reservation, "close");

const credential = NodeCrypto.randomBytes(32).toString("hex");
const original = NodeURL.fileURLToPath(new URL("launch-original.mjs", import.meta.url));
const env = {
  ...process.env,
  ...(serve && process.env.T3_TEST_FORBID_NODE_SQLITE === "1"
    ? {
        NODE_OPTIONS: [
          process.env.NODE_OPTIONS,
          "--import=" + new URL("../app/tests/forbid-node-sqlite.mjs", import.meta.url).href,
        ]
          .filter(Boolean)
          .join(" "),
      }
    : {}),
  PORT: String(port),
  T3CODE_MIGRATION_WS_TEST_TOKEN: credential,
  T3CODE_DEV_ALLOWED_ORIGINS: " https://configured.example, ,https://second.example ",
};
let baseDir;
if (serve) {
  const root = new URL("../../.t3/migration-serve-runs/", import.meta.url);
  await NodeFSP.mkdir(root, { recursive: true });
  baseDir = await NodeFSP.mkdtemp(NodeURL.fileURLToPath(new URL("run-", root)));
  env.T3CODE_DEV_AUTH_TOKEN = credential;
  env.RUST_ANYTHING_FALLBACK_LOG = NodePath.join(baseDir, "rust-fallback.log");
  delete env.T3CODE_RUST_HTTP_FRONTEND;
  delete env.T3CODE_HOST;
  delete env.T3CODE_LAN;
  invocation = [
    NodePath.resolve(invocation[1]),
    "serve",
    ...serveHostFlags.get(serveMode),
    "--port",
    String(port),
    "--base-dir",
    baseDir,
    "--no-browser",
    "--dev-url",
    "http://127.0.0.1:1/dev?source=fixture#ignored",
  ];
}
const [command, ...args] =
  invocation.length > 0 ? invocation : [process.execPath, original, String(port)];
const child = NodeChildProcess.spawn(command, args, {
  env,
  stdio: baseDir === undefined ? "ignore" : ["ignore", "ignore", "pipe"],
  windowsHide: true,
});
let startupStderr = "";
child.stderr?.setEncoding("utf8").on("data", (chunk) => {
  startupStderr = (startupStderr + chunk).slice(-8_192);
});
const exited = NodeEvents.once(child, "exit");
void exited.catch(() => {});
const http = `http://127.0.0.1:${port}`;
const originalSession = env.RUST_ANYTHING_UNIT_ANONYMOUS_SESSION === "original";
let socket;

async function sessionFallbackCount() {
  const log = await NodeFSP.readFile(env.RUST_ANYTHING_FALLBACK_LOG, "utf8");
  return log.match(/^(?:GET|HEAD) \/api\/auth\/session$/gm)?.length ?? 0;
}

async function getAnonymousSession() {
  const deadline = Date.now() + 8_000;
  while (true) {
    const before = serve && !originalSession ? await sessionFallbackCount() : 0;
    const response = await fetch(`${http}/api/auth/session`, {
      signal: AbortSignal.timeout(5_000),
    });
    if (!serve || originalSession || (await sessionFallbackCount()) === before) return response;
    await response.body?.cancel();
    NodeAssert.default.ok(Date.now() < deadline, "the Rust frontend must serve anonymous sessions");
    await NodeTimersPromises.setTimeout(100);
  }
}

try {
  const deadline = Date.now() + 180_000;
  let ready = false;
  let runtime;
  while (!ready && Date.now() < deadline && child.exitCode === null) {
    const response = await fetch(`${http}/.well-known/t3/environment`, {
      signal: AbortSignal.timeout(1_000),
    }).catch(() => undefined);
    ready = response?.ok === true;
    await response?.body?.cancel();
    if (ready && baseDir !== undefined) {
      const state = await NodeFSP.readFile(
        NodePath.join(baseDir, "userdata", "server-runtime.json"),
        "utf8",
      ).catch((error) => {
        if (error.code !== "ENOENT") throw error;
      });
      ready = state !== undefined;
      if (ready) runtime = JSON.parse(state);
    }
    if (!ready) await NodeTimersPromises.setTimeout(100);
  }
  if (!ready) {
    if (child.exitCode !== null && child.stderr && !child.stderr.readableEnded) {
      await NodeEvents.once(child.stderr, "end", { signal: AbortSignal.timeout(1_000) }).catch(
        () => {},
      );
    }
    const diagnostic = startupStderr.trim().replaceAll(credential, "[redacted]");
    NodeAssert.default.fail(
      diagnostic ? `the test server must start\n${diagnostic}` : "the test server must start",
    );
  }
  if (baseDir !== undefined) {
    const descriptor = await (await fetch(`${http}/.well-known/t3/environment`)).json();
    const persistedId = await NodeFSP.readFile(
      NodePath.join(baseDir, "userdata", "environment-id"),
      "utf8",
    );
    NodeAssert.default.equal(descriptor.environmentId, persistedId.trim());
    const databasePath = NodePath.join(baseDir, "userdata", "statev2.sqlite");
    const db = new NodeSqlite.DatabaseSync(databasePath);
    try {
      const { head } = db
        .prepare("SELECT MAX(migration_id) AS head FROM effect_sql_migrations")
        .get();
      NodeAssert.default.equal(descriptor.databaseMigration, head);
      const insert = db.prepare(`INSERT INTO peer_environment_links
        (environment_id, secret_name, label, urls_json, access, linked_at, expires_at, fenced)
        VALUES (?, ?, ?, '[]', 'read-only', '2000-01-01T00:00:00.000Z', ?, ?)`);
      for (const [id, label, expiry, fenced] of [
        ["b", "Box", "2999-01-01T00:00:00.000Z", 1],
        ["a", "Box", "2999-01-01T00:00:00.000Z", 1],
        ["expired", "Expired", "2001-01-01T00:00:00.000Z", 1],
        ["legacy", "Legacy", "2999-01-01T00:00:00.000Z", 0],
      ])
        insert.run(id, `fixture-${id}`, label, expiry, fenced);
      NodeAssert.default.deepEqual(
        JSON.parse(
          NodeChildProcess.execFileSync(command, ["__peer-link-names", databasePath], {
            encoding: "utf8",
            env: { ...env, PATH: "" },
          }),
        ),
        [
          { environmentId: "a", label: "Box" },
          { environmentId: "b", label: "Box" },
        ],
      );
    } finally {
      db.close();
    }
    NodeAssert.default.equal(runtime.port, port);
    NodeAssert.default.equal(runtime.origin, http);
    if (serveMode === "--default-host") {
      NodeAssert.default.equal(runtime.host, undefined);
      NodeAssert.default.equal(runtime.privateNetworkOnly, undefined);
    } else if (serveMode === "--lan") {
      NodeAssert.default.equal(runtime.host, "0.0.0.0");
      NodeAssert.default.equal(runtime.privateNetworkOnly, true);
    } else if (serveMode === "--dual-stack") {
      NodeAssert.default.equal(runtime.host, "::");
      const response = await fetch(`http://[::1]:${port}/.well-known/t3/environment`, {
        signal: AbortSignal.timeout(5_000),
      });
      await response.body?.cancel();
      NodeAssert.default.equal(response.status, 200);
    }
    const fallbacks = await NodeFSP.readFile(env.RUST_ANYTHING_FALLBACK_LOG, "utf8");
    NodeAssert.default.ok(
      fallbacks.split(/\r?\n/).includes("GET /.well-known/t3/environment"),
      "the Rust frontend must proxy the readiness request",
    );
  }

  for (const [origin, expected] of [
    ["http://127.0.0.1:1", "http://127.0.0.1:1"],
    ["t3code://app", "t3code://app"],
    ["t3code-dev://app", "t3code-dev://app"],
    ["https://configured.example", "https://configured.example"],
    ["https://second.example", "https://second.example"],
    ["https://browser.example", null],
    ["", null],
    [undefined, "*"],
  ]) {
    const preflight = await fetch(`${http}/api/auth/session`, {
      method: "OPTIONS",
      headers: origin === undefined ? {} : { origin, "access-control-request-method": "GET" },
      signal: AbortSignal.timeout(5_000),
    });
    NodeAssert.default.equal(preflight.status, 204);
    NodeAssert.default.equal(
      preflight.headers.get("access-control-allow-origin"),
      expected,
      origin,
    );
    NodeAssert.default.equal(
      preflight.headers.get("access-control-allow-credentials"),
      origin === undefined ? null : "true",
      origin,
    );
    NodeAssert.default.equal(preflight.headers.get("vary"), "Origin");
    NodeAssert.default.equal(preflight.headers.get("access-control-max-age"), "600");
    NodeAssert.default.equal(
      preflight.headers.get("access-control-allow-methods"),
      "GET, POST, OPTIONS",
    );
    NodeAssert.default.equal(await preflight.text(), "");
  }

  const mcpPreflight = await fetch(`${http}/mcp?migration=1`, {
    method: "OPTIONS",
    headers: { origin: "http://127.0.0.1:1", "access-control-request-method": "POST" },
    signal: AbortSignal.timeout(5_000),
  });
  NodeAssert.default.equal(mcpPreflight.status, 403);
  NodeAssert.default.equal(mcpPreflight.headers.get("access-control-allow-origin"), null);
  NodeAssert.default.equal(await mcpPreflight.text(), "");

  const anonymous = await getAnonymousSession();
  NodeAssert.default.equal(anonymous.status, 200);
  NodeAssert.default.equal(anonymous.headers.get("access-control-allow-origin"), "*");
  const anonymousState = await anonymous.json();
  NodeAssert.default.equal(anonymousState.authenticated, false);
  const anonymousFallbacks = serve ? await sessionFallbackCount() : 0;

  const anonymousHead = await fetch(`${http}/api/auth/session`, { method: "HEAD" });
  NodeAssert.default.equal(anonymousHead.status, anonymous.status);
  NodeAssert.default.equal(
    anonymousHead.headers.get("content-length"),
    anonymous.headers.get("content-length"),
  );
  NodeAssert.default.equal(await anonymousHead.text(), "");

  for (const [origin, allowedOrigin] of [
    ["https://configured.example", "https://configured.example"],
    ["https://browser.example", null],
    ["", null],
  ]) {
    const browserSession = await fetch(`${http}/api/auth/session`, { headers: { origin } });
    NodeAssert.default.equal(browserSession.status, 200);
    NodeAssert.default.equal(
      browserSession.headers.get("access-control-allow-credentials"),
      "true",
    );
    NodeAssert.default.equal(
      browserSession.headers.get("access-control-allow-origin"),
      allowedOrigin,
    );
    NodeAssert.default.deepEqual(await browserSession.json(), anonymousState);
  }
  const credentialedFallbacks = serve ? await sessionFallbackCount() : 0;
  if (serve) {
    NodeAssert.default.equal(credentialedFallbacks - anonymousFallbacks, originalSession ? 4 : 0);
  }

  const beforeRedirects = serve
    ? await NodeFSP.readFile(env.RUST_ANYTHING_FALLBACK_LOG, "utf8")
    : "";
  for (const [path, method, origin, allowedOrigin] of [
    ["/", "GET", undefined, "*"],
    [
      "/settings/projects?project=env%3Afixture",
      "HEAD",
      "https://configured.example",
      "https://configured.example",
    ],
    ["/pair?environment=fixture", "GET", "https://browser.example", null],
    ["/@vite/client", "GET", undefined, "*"],
    ["/@react-refresh", "HEAD", undefined, "*"],
    ["/src/main.tsx?t=1700000000000", "GET", undefined, "*"],
    ["/apiary", "GET", undefined, "*"],
  ]) {
    const page = await fetch(`${http}${path}`, {
      method,
      headers: origin === undefined ? {} : { origin },
      redirect: "manual",
      signal: AbortSignal.timeout(5_000),
    });
    NodeAssert.default.equal(page.status, 302, path);
    NodeAssert.default.equal(page.headers.get("location"), `http://127.0.0.1:1${path}`, path);
    NodeAssert.default.equal(page.headers.get("vary"), "Origin", path);
    NodeAssert.default.equal(page.headers.get("access-control-allow-origin"), allowedOrigin, path);
    NodeAssert.default.equal(
      page.headers.get("access-control-allow-credentials"),
      origin === undefined ? null : "true",
      path,
    );
    NodeAssert.default.equal(await page.text(), "", path);
  }
  if (serve) {
    NodeAssert.default.equal(
      (await NodeFSP.readFile(env.RUST_ANYTHING_FALLBACK_LOG, "utf8")).slice(
        beforeRedirects.length,
      ),
      "",
      "loopback development redirects must be served by Rust",
    );
    const api = await fetch(`${http}/api/migration-route-does-not-exist`, {
      redirect: "manual",
      signal: AbortSignal.timeout(5_000),
    });
    NodeAssert.default.equal(api.status, 404);
    NodeAssert.default.equal(await api.text(), "Not Found");
    const mixedCaseApi = await fetch(`${http}/API/auth/session`, {
      redirect: "manual",
      signal: AbortSignal.timeout(5_000),
    });
    await mixedCaseApi.body?.cancel();
    const remote = NodeHttp.request(`${http}/pair`, {
      headers: { host: "migration.example" },
      signal: AbortSignal.timeout(5_000),
    });
    const pending = NodeEvents.once(remote, "response");
    remote.end();
    const [page] = await pending;
    page.resume();
    NodeAssert.default.equal(page.headers.location, undefined);
    NodeAssert.default.equal(
      (await NodeFSP.readFile(env.RUST_ANYTHING_FALLBACK_LOG, "utf8")).slice(
        beforeRedirects.length,
      ),
      "GET /api/migration-route-does-not-exist\nGET /API/auth/session\nGET /pair\n",
    );
  }

  const session = await fetch(`${http}/api/auth/browser-session`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ credential }),
    signal: AbortSignal.timeout(5_000),
  });
  NodeAssert.default.equal(session.status, 200);
  const cookie = session.headers
    .getSetCookie()
    .find((value) => value.startsWith("t3_dev_session_"));
  NodeAssert.default.ok(cookie);
  await session.body?.cancel();

  const authenticated = await fetch(`${http}/api/auth/session`, {
    headers: { cookie: cookie.split(";", 1)[0], origin: "https://configured.example" },
  });
  NodeAssert.default.equal(authenticated.status, 200);
  const authenticatedState = await authenticated.json();
  NodeAssert.default.equal(authenticatedState.authenticated, true);
  NodeAssert.default.deepEqual(authenticatedState.auth, anonymousState.auth);
  if (serve) NodeAssert.default.equal(await sessionFallbackCount(), credentialedFallbacks + 1);

  const response = await fetch(`${http}/api/auth/websocket-ticket/rpc`, {
    method: "POST",
    headers: { cookie: cookie.split(";", 1)[0] },
    signal: AbortSignal.timeout(5_000),
  });
  NodeAssert.default.equal(response.status, 200);
  const { ticket } = await response.json();
  const query = new URLSearchParams({ orchestrationProtocol: "2", wsTicket: ticket });
  socket = new WebSocket(`ws://127.0.0.1:${port}/ws?${query}`);
  await NodeEvents.once(socket, "open", { signal: AbortSignal.timeout(5_000) });
  const pong = NodeEvents.once(socket, "message", { signal: AbortSignal.timeout(5_000) });
  socket.send(JSON.stringify({ _tag: "Ping" }));
  const [message] = await pong;
  NodeAssert.default.deepEqual(JSON.parse(message.data), { _tag: "Pong" });

  const messages = NodeEvents.on(socket, "message", { signal: AbortSignal.timeout(15_000) });
  const pending = new Map([
    ["1", "server.getConfig"],
    ["2", "peerLinks.names"],
  ]);
  for (const [id, tag] of pending) {
    socket.send(JSON.stringify({ _tag: "Request", id, tag, payload: {}, headers: [] }));
  }
  for await (const [event] of messages) {
    const reply = JSON.parse(event.data);
    if (reply._tag !== "Exit") continue;
    const method = pending.get(reply.requestId);
    if (method === undefined) continue;
    NodeAssert.default.equal(reply.exit._tag, "Success", method);
    if (method === "peerLinks.names") {
      NodeAssert.default.deepEqual(reply.exit.value, {
        links:
          baseDir === undefined
            ? []
            : [
                { environmentId: "a", label: "Box" },
                { environmentId: "b", label: "Box" },
              ],
      });
    } else {
      NodeAssert.default.equal(typeof reply.exit.value, "object");
    }
    pending.delete(reply.requestId);
    if (pending.size === 0) break;
  }
  if (serve && env.RUST_ANYTHING_UNIT_PEER_LINK_NAMES !== "original") {
    // Prove the already-open socket's native dispatcher reads the current grant.
    const db = new NodeSqlite.DatabaseSync(NodePath.join(baseDir, "userdata", "statev2.sqlite"));
    const id = authenticatedState.sessionId;
    const { scopes } = db.prepare("SELECT scopes FROM auth_sessions WHERE session_id = ?").get(id);
    try {
      db.prepare("UPDATE auth_sessions SET scopes = '[]' WHERE session_id = ?").run(id);
      const reply = NodeEvents.once(socket, "message", { signal: AbortSignal.timeout(5_000) });
      socket.send(
        JSON.stringify({
          _tag: "Request",
          id: "31",
          tag: "peerLinks.names",
          payload: {},
          headers: [],
        }),
      );
      const denied = JSON.parse((await reply)[0].data);
      NodeAssert.default.equal(denied.requestId, "31");
      NodeAssert.default.equal(denied.exit._tag, "Failure");
      NodeAssert.default.match(JSON.stringify(denied.exit), /orchestration:read/);
    } finally {
      db.prepare("UPDATE auth_sessions SET scopes = ? WHERE session_id = ?").run(scopes, id);
      db.close();
    }
  }
  const post = (path, cookie, payload) =>
    fetch(http + path, {
      method: "POST",
      headers: {
        ...(cookie && { cookie }),
        ...(payload && { "content-type": "application/json" }),
      },
      body: payload && JSON.stringify(payload),
      signal: AbortSignal.timeout(5_000),
    });
  const rejectUpgrade = (ticket, dpop, scenario = "unauthorized ticket") =>
    new Promise((resolve, reject) => {
      const query = new URLSearchParams({ orchestrationProtocol: "2", wsTicket: ticket });
      if (dpop) query.set("dpop", dpop);
      const request = NodeHttp.request(
        http + "/ws?" + query,
        {
          agent: false,
          headers: {
            connection: "Upgrade",
            upgrade: "websocket",
            "sec-websocket-version": "13",
            "sec-websocket-key": NodeCrypto.randomBytes(16).toString("base64"),
          },
          signal: AbortSignal.timeout(5_000),
        },
        (response) => {
          response.resume();
          resolve(response.statusCode);
        },
      );
      request.on("upgrade", (_response, socket) => {
        socket.destroy();
        reject(new Error("Unexpected upgrade"));
      });
      request.on("error", (error) =>
        reject(new Error("Upgrade check failed for " + scenario, { cause: error })),
      );
      request.end();
    });
  const adminCookie = cookie.split(";", 1)[0];
  const pairing = await post("/api/auth/pairing-token", adminCookie, { scopes: ["access:read"] });
  NodeAssert.default.equal(pairing.status, 200);
  const paired = await post("/api/auth/browser-session", undefined, {
    credential: (await pairing.json()).credential,
  });
  NodeAssert.default.equal(paired.status, 200);
  const pairedCookie = paired.headers.getSetCookie()[0].split(";", 1)[0];
  const pairedState = await (
    await fetch(http + "/api/auth/session", { headers: { cookie: pairedCookie } })
  ).json();
  NodeAssert.default.equal(pairedState.authenticated, true);
  NodeAssert.default.ok(pairedState.sessionId);
  const denied = await post("/api/auth/pairing-token", pairedCookie, {});
  NodeAssert.default.equal(denied.status, 403);
  const issued = await post("/api/auth/websocket-ticket/rpc", pairedCookie);
  NodeAssert.default.equal(issued.status, 200);
  const scoped = (await issued.json()).ticket;
  await verifyWireFrames(
    "ws://127.0.0.1:" +
      port +
      "/ws?" +
      new URLSearchParams({ orchestrationProtocol: "2", wsTicket: scoped }),
  );
  const scopedSocket = new WebSocket(
    "ws://127.0.0.1:" +
      port +
      "/ws?" +
      new URLSearchParams({ orchestrationProtocol: "2", wsTicket: scoped }),
  );
  try {
    await NodeEvents.once(scopedSocket, "open", { signal: AbortSignal.timeout(5_000) });
    const reply = NodeEvents.once(scopedSocket, "message", { signal: AbortSignal.timeout(5_000) });
    scopedSocket.send(JSON.stringify({ _tag: "Ping" }));
    NodeAssert.default.equal(JSON.parse((await reply)[0].data)._tag, "Pong");
    const forbidden = NodeEvents.once(scopedSocket, "message", {
      signal: AbortSignal.timeout(5_000),
    });
    scopedSocket.send(
      JSON.stringify({
        _tag: "Request",
        id: "33",
        tag: "peerLinks.names",
        payload: {},
        headers: [],
      }),
    );
    const deniedRpc = JSON.parse((await forbidden)[0].data);
    NodeAssert.default.equal(deniedRpc.requestId, "33");
    NodeAssert.default.equal(deniedRpc.exit._tag, "Failure");
    NodeAssert.default.match(JSON.stringify(deniedRpc.exit), /orchestration:read/);
    const media = await post("/api/auth/websocket-ticket/media", pairedCookie);
    NodeAssert.default.equal(media.status, 200);
    NodeAssert.default.equal(await rejectUpgrade((await media.json()).ticket), 401);
    const closed = NodeEvents.once(scopedSocket, "close", { signal: AbortSignal.timeout(10_000) });
    const revoke = await post("/api/auth/clients/revoke", adminCookie, {
      sessionId: pairedState.sessionId,
    });
    NodeAssert.default.equal(revoke.status, 200);
    NodeAssert.default.equal((await revoke.json()).revoked, true);
    await closed;
  } finally {
    scopedSocket.close();
  }
  NodeAssert.default.equal(await rejectUpgrade(scoped), 401);
  await verifyBoundClient(http, adminCookie, post, rejectUpgrade);
  console.log(
    "Authenticated RPC, compressed and uncompressed fragments, control frames, scopes, audience, DPoP replay, expiry and live revocation passed",
  );
} finally {
  socket?.close();
  if (child.exitCode === null) child.kill();
  await exited;
  if (baseDir !== undefined) {
    const deadline = Date.now() + 15_000;
    let closed = false;
    while (!closed && Date.now() < deadline) {
      const connection = NodeNet.createConnection({ host: "127.0.0.1", port });
      try {
        await NodeEvents.once(connection, "connect", { signal: AbortSignal.timeout(1_000) });
      } catch (error) {
        if (error.code !== "ECONNREFUSED") throw error;
        closed = true;
      } finally {
        connection.destroy();
      }
      if (!closed) await NodeTimersPromises.setTimeout(100);
    }
    NodeAssert.default.ok(
      closed,
      "the Rust frontend must release the public port when the CLI exits",
    );
  }
}
