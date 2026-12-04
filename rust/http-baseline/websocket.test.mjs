import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { on, once } from "node:events";
import { createServer } from "node:net";
import { setTimeout as sleep } from "node:timers/promises";
import { fileURLToPath } from "node:url";

const reservation = createServer().listen(0, "127.0.0.1");
await once(reservation, "listening");
const { port } = reservation.address();
reservation.close();
await once(reservation, "close");

const credential = randomBytes(32).toString("hex");
const original = fileURLToPath(new URL("launch-original.mjs", import.meta.url));
const [command, ...args] =
  process.argv.length > 2 ? process.argv.slice(2) : [process.execPath, original, String(port)];
const child = spawn(command, args, {
  env: {
    ...process.env,
    PORT: String(port),
    T3CODE_MIGRATION_WS_TEST_TOKEN: credential,
    T3CODE_DEV_ALLOWED_ORIGINS: " https://configured.example, ,https://second.example ",
  },
  stdio: "ignore",
  windowsHide: true,
});
const exited = once(child, "exit");
void exited.catch(() => {});
const http = `http://127.0.0.1:${port}`;
let socket;

try {
  const deadline = Date.now() + 180_000;
  let ready = false;
  while (!ready && Date.now() < deadline && child.exitCode === null) {
    const response = await fetch(`${http}/.well-known/t3/environment`, {
      signal: AbortSignal.timeout(1_000),
    }).catch(() => undefined);
    ready = response?.ok === true;
    await response?.body?.cancel();
    if (!ready) await sleep(100);
  }
  assert.ok(ready, "the test server must start");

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

  const anonymous = await fetch(`${http}/api/auth/session`);
  assert.equal(anonymous.status, 200);
  assert.equal(anonymous.headers.get("access-control-allow-origin"), "*");
  const anonymousState = await anonymous.json();
  assert.equal(anonymousState.authenticated, false);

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
  socket.send(
    JSON.stringify({ _tag: "Request", id: "1", tag: "server.getConfig", payload: {}, headers: [] }),
  );
  for await (const [event] of messages) {
    const reply = JSON.parse(event.data);
    if (reply._tag !== "Exit" || reply.requestId !== "1") continue;
    assert.equal(reply.exit._tag, "Success");
    assert.equal(typeof reply.exit.value, "object");
    break;
  }
  console.log("Authenticated WebSocket ping/pong and server.getConfig passed");
} finally {
  socket?.close();
  if (child.exitCode === null) child.kill();
  await exited;
}
