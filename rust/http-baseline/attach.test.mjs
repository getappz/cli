import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { on, once } from "node:events";
import { createServer, request } from "node:http";
import { createConnection } from "node:net";
import { resolve } from "node:path";
import { createInterface } from "node:readline";
import { finished } from "node:stream/promises";

const binary = process.argv[2];
assert.ok(binary, "pass the built Rust frontend executable");

const host = "127.0.0.1";
const publicHost = "fixture.example:43210";
const path = "/api/attach-probe?value=hello%20world";
const token = randomBytes(32).toString("hex");
let fixtureResponse;
let readinessProbes = 0;
const backend = createServer((incoming, response) => {
  if (incoming.headers["x-t3-rust-frontend-token"] !== token) {
    response.writeHead(403).end();
    return;
  }
  if (incoming.url === "/.well-known/t3/environment") {
    readinessProbes++;
    response.writeHead(200).end();
    return;
  }

  if (incoming.url === path) {
    fixtureResponse = response;
    incoming.once("data", () => backend.emit("fixture-upload"));
  }
  let body = "";
  incoming.setEncoding("utf8");
  incoming.on("data", (chunk) => {
    body += chunk;
  });
  incoming.on("end", () => {
    response.setHeader("content-type", "application/json");
    const echo = JSON.stringify({ host: incoming.headers.host, path: incoming.url, body });
    if (incoming.url === path) response.write(echo);
    else response.end(echo);
  });
});

backend.listen(0, host);
await once(backend, "listening", { signal: AbortSignal.timeout(5_000) });
const backendPort = backend.address().port;
const env = { ...process.env };
delete env.RUST_ANYTHING_FALLBACK_LOG;
const child = spawn(resolve(binary), ["--attach"], {
  env,
  stdio: ["pipe", "pipe", "inherit"],
  windowsHide: true,
});
const exited = once(child, "exit");
const stdinFinished = finished(child.stdin);
void stdinFinished.catch(() => {});
const lines = createInterface({ input: child.stdout });
let upload;

try {
  const ready = once(lines, "line", { signal: AbortSignal.timeout(10_000) });
  child.stdin.write(
    `${JSON.stringify({ host: "localhost", port: 0, backendPort, token, browserOrigins: [], readySignal: true })}\n`,
  );
  const [line] = await Promise.race([
    ready,
    exited.then(([code, signal]) =>
      assert.fail(`frontend exited before readiness (${code}, ${signal})`),
    ),
  ]);
  const { host: frontendHost, port } = JSON.parse(line);
  assert.ok(["127.0.0.1", "::1"].includes(frontendHost), "localhost must bind to loopback");
  assert.ok(Number.isInteger(port) && port > 0 && port <= 65_535, "frontend must report its port");

  const origin = `http://${frontendHost.includes(":") ? `[${frontendHost}]` : frontendHost}:${port}`;
  const preflight = () => fetch(origin, { method: "OPTIONS", signal: AbortSignal.timeout(5_000) });
  const starting = await preflight();
  assert.equal(starting.status, 503);
  assert.equal(starting.headers.get("retry-after"), "1");
  assert.deepEqual(await starting.json(), { status: "starting", migration: null });
  child.stdin.write('{"current":2,"total":7}\n');
  const progressDeadline = Date.now() + 5_000;
  for (;;) {
    const page = await fetch(origin, {
      headers: { accept: "text/html" },
      signal: AbortSignal.timeout(5_000),
    });
    assert.equal(page.status, 503);
    assert.equal(page.headers.get("x-content-type-options"), "nosniff");
    if ((await page.text()).includes("Upgrading database (2 of 7)")) break;
    assert.ok(Date.now() < progressDeadline, "startup HTML must reflect migration progress");
  }
  child.stdin.write("ready\n");
  const deadline = Date.now() + 5_000;
  for (;;) {
    const response = await preflight();
    await response.body?.cancel();
    if (response.status === 204) break;
    assert.ok(Date.now() < deadline, "native routes must activate after the ready signal");
  }
  assert.equal(readinessProbes, 0);

  const signal = AbortSignal.timeout(5_000);
  upload = request({
    hostname: frontendHost,
    port,
    path,
    method: "POST",
    headers: { host: publicHost },
  });
  upload.on("error", () => {});
  const reply = once(upload, "response", { signal });
  void reply.catch(() => {});
  const firstUpload = once(backend, "fixture-upload", { signal });
  upload.write("streamed ");
  await firstUpload;
  upload.end("request");

  const [response] = await reply;
  assert.equal(response.statusCode, 200);
  response.setEncoding("utf8");
  const chunks = on(response, "data", { close: ["end"], signal });
  const first = await chunks.next();
  assert.equal(first.done, false);
  fixtureResponse.end();
  let body = first.value[0];
  for await (const [chunk] of chunks) body += chunk;
  assert.deepEqual(JSON.parse(body), { host: publicHost, path, body: "streamed request" });

  const stopped = once(child, "exit", { signal: AbortSignal.timeout(5_000) });
  child.stdin.end();
  assert.deepEqual(await stopped, [0, null]);
  await stdinFinished;

  const connection = createConnection({ host: frontendHost, port });
  try {
    await assert.rejects(once(connection, "connect", { signal: AbortSignal.timeout(5_000) }), {
      code: "ECONNREFUSED",
    });
  } finally {
    connection.destroy();
  }
  console.log("Attached frontend streamed the request and response and stopped on stdin EOF");
} finally {
  upload?.destroy();
  lines.close();
  child.stdin.destroy();
  if (child.exitCode === null && child.signalCode === null) child.kill();
  const closed = once(backend, "close");
  backend.close();
  backend.closeAllConnections();
  await Promise.all([exited.catch(() => {}), closed]);
}
