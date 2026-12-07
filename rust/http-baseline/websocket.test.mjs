import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { on, once } from "node:events";
import { mkdir, mkdtemp, readFile } from "node:fs/promises";
import { request as sendRequest } from "node:http";
import { createConnection, createServer } from "node:net";
import { join, resolve } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { setTimeout as sleep } from "node:timers/promises";
import { fileURLToPath } from "node:url";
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
  assert.ok(
    invocation[1] && invocation.length <= 3 && serveHostFlags.has(serveMode),
    "pass --serve followed by the t3 executable and optionally --default-host, --lan, or --dual-stack",
  );
}

const reservation = createServer().listen(0, serveMode === "--dual-stack" ? "::1" : "127.0.0.1");
await once(reservation, "listening");
const { port } = reservation.address();
reservation.close();
await once(reservation, "close");

const credential = randomBytes(32).toString("hex");
const original = fileURLToPath(new URL("launch-original.mjs", import.meta.url));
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
  await mkdir(root, { recursive: true });
  baseDir = await mkdtemp(fileURLToPath(new URL("run-", root)));
  env.T3CODE_DEV_AUTH_TOKEN = credential;
  env.RUST_ANYTHING_FALLBACK_LOG = join(baseDir, "rust-fallback.log");
  delete env.T3CODE_RUST_HTTP_FRONTEND;
  delete env.T3CODE_HOST;
  delete env.T3CODE_LAN;
  invocation = [
    resolve(invocation[1]),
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
const child = spawn(command, args, {
  env,
  stdio: baseDir === undefined ? "ignore" : ["ignore", "ignore", "pipe"],
  windowsHide: true,
});
let startupStderr = "";
child.stderr?.setEncoding("utf8").on("data", (chunk) => {
  startupStderr = (startupStderr + chunk).slice(-8_192);
});
const exited = once(child, "exit");
void exited.catch(() => {});
const http = `http://127.0.0.1:${port}`;
const originalSession = env.RUST_ANYTHING_UNIT_ANONYMOUS_SESSION === "original";
let socket;

async function sessionFallbackCount() {
  const log = await readFile(env.RUST_ANYTHING_FALLBACK_LOG, "utf8");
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
    assert.ok(Date.now() < deadline, "the Rust frontend must serve anonymous sessions");
    await sleep(100);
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
      const state = await readFile(join(baseDir, "userdata", "server-runtime.json"), "utf8").catch(
        (error) => {
          if (error.code !== "ENOENT") throw error;
        },
      );
      ready = state !== undefined;
      if (ready) runtime = JSON.parse(state);
    }
    if (!ready) await sleep(100);
  }
  if (!ready) {
    if (child.exitCode !== null && child.stderr && !child.stderr.readableEnded) {
      await once(child.stderr, "end", { signal: AbortSignal.timeout(1_000) }).catch(() => {});
    }
    const diagnostic = startupStderr.trim().replaceAll(credential, "[redacted]");
    assert.fail(
      diagnostic ? `the test server must start\n${diagnostic}` : "the test server must start",
    );
  }
  if (baseDir !== undefined) {
    const descriptor = await (await fetch(`${http}/.well-known/t3/environment`)).json();
    const persistedId = await readFile(join(baseDir, "userdata", "environment-id"), "utf8");
    assert.equal(descriptor.environmentId, persistedId.trim());
    const databasePath = join(baseDir, "userdata", "statev2.sqlite");
    const db = new DatabaseSync(databasePath);
    try {
      const { head } = db
        .prepare("SELECT MAX(migration_id) AS head FROM effect_sql_migrations")
        .get();
      assert.equal(descriptor.databaseMigration, head);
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
      assert.deepEqual(
        JSON.parse(
          execFileSync(command, ["__peer-link-names", databasePath], {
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
    assert.equal(runtime.port, port);
    assert.equal(runtime.origin, http);
    if (serveMode === "--default-host") {
      assert.equal(runtime.host, undefined);
      assert.equal(runtime.privateNetworkOnly, undefined);
    } else if (serveMode === "--lan") {
      assert.equal(runtime.host, "0.0.0.0");
      assert.equal(runtime.privateNetworkOnly, true);
    } else if (serveMode === "--dual-stack") {
      assert.equal(runtime.host, "::");
      const response = await fetch(`http://[::1]:${port}/.well-known/t3/environment`, {
        signal: AbortSignal.timeout(5_000),
      });
      await response.body?.cancel();
      assert.equal(response.status, 200);
    }
    const fallbacks = await readFile(env.RUST_ANYTHING_FALLBACK_LOG, "utf8");
    assert.ok(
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
    assert.equal(preflight.status, 204);
    assert.equal(preflight.headers.get("access-control-allow-origin"), expected, origin);
    assert.equal(
      preflight.headers.get("access-control-allow-credentials"),
      origin === undefined ? null : "true",
      origin,
    );
    assert.equal(preflight.headers.get("vary"), "Origin");
    assert.equal(preflight.headers.get("access-control-max-age"), "600");
    assert.equal(preflight.headers.get("access-control-allow-methods"), "GET, POST, OPTIONS");
    assert.equal(await preflight.text(), "");
  }

  const mcpPreflight = await fetch(`${http}/mcp?migration=1`, {
    method: "OPTIONS",
    headers: { origin: "http://127.0.0.1:1", "access-control-request-method": "POST" },
    signal: AbortSignal.timeout(5_000),
  });
  assert.equal(mcpPreflight.status, 403);
  assert.equal(mcpPreflight.headers.get("access-control-allow-origin"), null);
  assert.equal(await mcpPreflight.text(), "");

  const anonymous = await getAnonymousSession();
  assert.equal(anonymous.status, 200);
  assert.equal(anonymous.headers.get("access-control-allow-origin"), "*");
  const anonymousState = await anonymous.json();
  assert.equal(anonymousState.authenticated, false);
  const anonymousFallbacks = serve ? await sessionFallbackCount() : 0;

  const anonymousHead = await fetch(`${http}/api/auth/session`, { method: "HEAD" });
  assert.equal(anonymousHead.status, anonymous.status);
  assert.equal(
    anonymousHead.headers.get("content-length"),
    anonymous.headers.get("content-length"),
  );
  assert.equal(await anonymousHead.text(), "");

  for (const [origin, allowedOrigin] of [
    ["https://configured.example", "https://configured.example"],
    ["https://browser.example", null],
    ["", null],
  ]) {
    const browserSession = await fetch(`${http}/api/auth/session`, { headers: { origin } });
    assert.equal(browserSession.status, 200);
    assert.equal(browserSession.headers.get("access-control-allow-credentials"), "true");
    assert.equal(browserSession.headers.get("access-control-allow-origin"), allowedOrigin);
    assert.deepEqual(await browserSession.json(), anonymousState);
  }
  const credentialedFallbacks = serve ? await sessionFallbackCount() : 0;
  if (serve) {
    assert.equal(credentialedFallbacks - anonymousFallbacks, originalSession ? 4 : 0);
  }

  const beforeRedirects = serve ? await readFile(env.RUST_ANYTHING_FALLBACK_LOG, "utf8") : "";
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
    assert.equal(page.status, 302, path);
    assert.equal(page.headers.get("location"), `http://127.0.0.1:1${path}`, path);
    assert.equal(page.headers.get("vary"), "Origin", path);
    assert.equal(page.headers.get("access-control-allow-origin"), allowedOrigin, path);
    assert.equal(
      page.headers.get("access-control-allow-credentials"),
      origin === undefined ? null : "true",
      path,
    );
    assert.equal(await page.text(), "", path);
  }
  if (serve) {
    assert.equal(
      (await readFile(env.RUST_ANYTHING_FALLBACK_LOG, "utf8")).slice(beforeRedirects.length),
      "",
      "loopback development redirects must be served by Rust",
    );
    const api = await fetch(`${http}/api/migration-route-does-not-exist`, {
      redirect: "manual",
      signal: AbortSignal.timeout(5_000),
    });
    assert.equal(api.status, 404);
    assert.equal(await api.text(), "Not Found");
    const mixedCaseApi = await fetch(`${http}/API/auth/session`, {
      redirect: "manual",
      signal: AbortSignal.timeout(5_000),
    });
    await mixedCaseApi.body?.cancel();
    const remote = sendRequest(`${http}/pair`, {
      headers: { host: "migration.example" },
      signal: AbortSignal.timeout(5_000),
    });
    const pending = once(remote, "response");
    remote.end();
    const [page] = await pending;
    page.resume();
    assert.equal(page.headers.location, undefined);
    assert.equal(
      (await readFile(env.RUST_ANYTHING_FALLBACK_LOG, "utf8")).slice(beforeRedirects.length),
      "GET /api/migration-route-does-not-exist\nGET /API/auth/session\nGET /pair\n",
    );
  }

  const session = await fetch(`${http}/api/auth/browser-session`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ credential }),
    signal: AbortSignal.timeout(5_000),
  });
  assert.equal(session.status, 200);
  const cookie = session.headers
    .getSetCookie()
    .find((value) => value.startsWith("t3_dev_session_"));
  assert.ok(cookie);
  await session.body?.cancel();

  const authenticated = await fetch(`${http}/api/auth/session`, {
    headers: { cookie: cookie.split(";", 1)[0], origin: "https://configured.example" },
  });
  assert.equal(authenticated.status, 200);
  const authenticatedState = await authenticated.json();
  assert.equal(authenticatedState.authenticated, true);
  assert.deepEqual(authenticatedState.auth, anonymousState.auth);
  if (serve) assert.equal(await sessionFallbackCount(), credentialedFallbacks + 1);

  const response = await fetch(`${http}/api/auth/websocket-ticket/rpc`, {
    method: "POST",
    headers: { cookie: cookie.split(";", 1)[0] },
    signal: AbortSignal.timeout(5_000),
  });
  assert.equal(response.status, 200);
  const { ticket } = await response.json();
  const query = new URLSearchParams({ orchestrationProtocol: "2", wsTicket: ticket });
  socket = new WebSocket(`ws://127.0.0.1:${port}/ws?${query}`);
  await once(socket, "open", { signal: AbortSignal.timeout(5_000) });
  const pong = once(socket, "message", { signal: AbortSignal.timeout(5_000) });
  socket.send(JSON.stringify({ _tag: "Ping" }));
  const [message] = await pong;
  assert.deepEqual(JSON.parse(message.data), { _tag: "Pong" });

  const messages = on(socket, "message", { signal: AbortSignal.timeout(15_000) });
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
    assert.equal(reply.exit._tag, "Success", method);
    if (method === "peerLinks.names") {
      assert.deepEqual(reply.exit.value, {
        links:
          baseDir === undefined
            ? []
            : [
                { environmentId: "a", label: "Box" },
                { environmentId: "b", label: "Box" },
              ],
      });
    } else {
      assert.equal(typeof reply.exit.value, "object");
    }
    pending.delete(reply.requestId);
    if (pending.size === 0) break;
  }
  if (serve && env.RUST_ANYTHING_UNIT_PEER_LINK_NAMES !== "original") {
    // Prove the already-open socket's native dispatcher reads the current grant.
    const db = new DatabaseSync(join(baseDir, "userdata", "statev2.sqlite"));
    const id = authenticatedState.sessionId;
    const { scopes } = db.prepare("SELECT scopes FROM auth_sessions WHERE session_id = ?").get(id);
    try {
      db.prepare("UPDATE auth_sessions SET scopes = '[]' WHERE session_id = ?").run(id);
      const reply = once(socket, "message", { signal: AbortSignal.timeout(5_000) });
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
      assert.equal(denied.requestId, "31");
      assert.equal(denied.exit._tag, "Failure");
      assert.match(JSON.stringify(denied.exit), /orchestration:read/);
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
      const request = sendRequest(
        http + "/ws?" + query,
        {
          agent: false,
          headers: {
            connection: "Upgrade",
            upgrade: "websocket",
            "sec-websocket-version": "13",
            "sec-websocket-key": randomBytes(16).toString("base64"),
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
  assert.equal(pairing.status, 200);
  const paired = await post("/api/auth/browser-session", undefined, {
    credential: (await pairing.json()).credential,
  });
  assert.equal(paired.status, 200);
  const pairedCookie = paired.headers.getSetCookie()[0].split(";", 1)[0];
  const pairedState = await (
    await fetch(http + "/api/auth/session", { headers: { cookie: pairedCookie } })
  ).json();
  assert.equal(pairedState.authenticated, true);
  assert.ok(pairedState.sessionId);
  const denied = await post("/api/auth/pairing-token", pairedCookie, {});
  assert.equal(denied.status, 403);
  const issued = await post("/api/auth/websocket-ticket/rpc", pairedCookie);
  assert.equal(issued.status, 200);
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
    await once(scopedSocket, "open", { signal: AbortSignal.timeout(5_000) });
    const reply = once(scopedSocket, "message", { signal: AbortSignal.timeout(5_000) });
    scopedSocket.send(JSON.stringify({ _tag: "Ping" }));
    assert.equal(JSON.parse((await reply)[0].data)._tag, "Pong");
    const forbidden = once(scopedSocket, "message", { signal: AbortSignal.timeout(5_000) });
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
    assert.equal(deniedRpc.requestId, "33");
    assert.equal(deniedRpc.exit._tag, "Failure");
    assert.match(JSON.stringify(deniedRpc.exit), /orchestration:read/);
    const media = await post("/api/auth/websocket-ticket/media", pairedCookie);
    assert.equal(media.status, 200);
    assert.equal(await rejectUpgrade((await media.json()).ticket), 401);
    const closed = once(scopedSocket, "close", { signal: AbortSignal.timeout(10_000) });
    const revoke = await post("/api/auth/clients/revoke", adminCookie, {
      sessionId: pairedState.sessionId,
    });
    assert.equal(revoke.status, 200);
    assert.equal((await revoke.json()).revoked, true);
    await closed;
  } finally {
    scopedSocket.close();
  }
  assert.equal(await rejectUpgrade(scoped), 401);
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
      const connection = createConnection({ host: "127.0.0.1", port });
      try {
        await once(connection, "connect", { signal: AbortSignal.timeout(1_000) });
      } catch (error) {
        if (error.code !== "ECONNREFUSED") throw error;
        closed = true;
      } finally {
        connection.destroy();
      }
      if (!closed) await sleep(100);
    }
    assert.ok(closed, "the Rust frontend must release the public port when the CLI exits");
  }
}
