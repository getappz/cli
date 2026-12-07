import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeCrypto from "node:crypto";
import * as NodeEvents from "node:events";
import * as NodeHttp from "node:http";
import * as NodeNet from "node:net";
import * as NodePath from "node:path";
import * as NodeReadline from "node:readline";
import * as NodeStreamPromises from "node:stream/promises";

const binary = process.argv[2];
NodeAssert.default.ok(binary, "pass the built Rust frontend executable");

const host = "127.0.0.1";
const publicHost = "fixture.example:43210";
const path = "/api/attach-probe?value=hello%20world";
const token = NodeCrypto.randomBytes(32).toString("hex");
let fixtureResponse;
let readinessProbes = 0;
const backend = NodeHttp.createServer((incoming, response) => {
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
await NodeEvents.once(backend, "listening", { signal: AbortSignal.timeout(5_000) });
const backendPort = backend.address().port;
const env = { ...process.env };
delete env.RUST_ANYTHING_FALLBACK_LOG;
const child = NodeChildProcess.spawn(NodePath.resolve(binary), ["--attach"], {
  env,
  stdio: ["pipe", "pipe", "inherit"],
  windowsHide: true,
});
const exited = NodeEvents.once(child, "exit");
const stdinFinished = NodeStreamPromises.finished(child.stdin);
void stdinFinished.catch(() => {});
const lines = NodeReadline.createInterface({ input: child.stdout });
let upload;

try {
  const ready = NodeEvents.once(lines, "line", { signal: AbortSignal.timeout(10_000) });
  child.stdin.write(
    `${JSON.stringify({ host: "localhost", port: 0, backendPort, token, browserOrigins: [], readySignal: true })}\n`,
  );
  const [line] = await Promise.race([
    ready,
    exited.then(([code, signal]) =>
      NodeAssert.default.fail(`frontend exited before readiness (${code}, ${signal})`),
    ),
  ]);
  const { host: frontendHost, port } = JSON.parse(line);
  NodeAssert.default.ok(
    ["127.0.0.1", "::1"].includes(frontendHost),
    "localhost must bind to loopback",
  );
  NodeAssert.default.ok(
    Number.isInteger(port) && port > 0 && port <= 65_535,
    "frontend must report its port",
  );

  const origin = `http://${frontendHost.includes(":") ? `[${frontendHost}]` : frontendHost}:${port}`;
  const preflight = () => fetch(origin, { method: "OPTIONS", signal: AbortSignal.timeout(5_000) });
  const starting = await preflight();
  NodeAssert.default.equal(starting.status, 503);
  NodeAssert.default.equal(starting.headers.get("retry-after"), "1");
  NodeAssert.default.deepEqual(await starting.json(), { status: "starting", migration: null });
  child.stdin.write('{"current":2,"total":7}\n');
  const progressDeadline = Date.now() + 5_000;
  for (;;) {
    const page = await fetch(origin, {
      headers: { accept: "text/html" },
      signal: AbortSignal.timeout(5_000),
    });
    NodeAssert.default.equal(page.status, 503);
    NodeAssert.default.equal(page.headers.get("x-content-type-options"), "nosniff");
    if ((await page.text()).includes("Upgrading database (2 of 7)")) break;
    NodeAssert.default.ok(
      Date.now() < progressDeadline,
      "startup HTML must reflect migration progress",
    );
  }
  child.stdin.write("ready\n");
  const deadline = Date.now() + 5_000;
  for (;;) {
    const response = await preflight();
    await response.body?.cancel();
    if (response.status === 204) break;
    NodeAssert.default.ok(
      Date.now() < deadline,
      "native routes must activate after the ready signal",
    );
  }
  NodeAssert.default.equal(readinessProbes, 0);

  const signal = AbortSignal.timeout(5_000);
  upload = NodeHttp.request({
    hostname: frontendHost,
    port,
    path,
    method: "POST",
    headers: { host: publicHost },
  });
  upload.on("error", () => {});
  const reply = NodeEvents.once(upload, "response", { signal });
  void reply.catch(() => {});
  const firstUpload = NodeEvents.once(backend, "fixture-upload", { signal });
  upload.write("streamed ");
  await firstUpload;
  upload.end("request");

  const [response] = await reply;
  NodeAssert.default.equal(response.statusCode, 200);
  response.setEncoding("utf8");
  const chunks = NodeEvents.on(response, "data", { close: ["end"], signal });
  const first = await chunks.next();
  NodeAssert.default.equal(first.done, false);
  fixtureResponse.end();
  let body = first.value[0];
  for await (const [chunk] of chunks) body += chunk;
  NodeAssert.default.deepEqual(JSON.parse(body), {
    host: publicHost,
    path,
    body: "streamed request",
  });

  const stopped = NodeEvents.once(child, "exit", { signal: AbortSignal.timeout(5_000) });
  child.stdin.end();
  NodeAssert.default.deepEqual(await stopped, [0, null]);
  await stdinFinished;

  const connection = NodeNet.createConnection({ host: frontendHost, port });
  try {
    await NodeAssert.default.rejects(
      NodeEvents.once(connection, "connect", { signal: AbortSignal.timeout(5_000) }),
      {
        code: "ECONNREFUSED",
      },
    );
  } finally {
    connection.destroy();
  }
  console.log("Attached frontend streamed the request and response and stopped on stdin EOF");
} finally {
  upload?.destroy();
  lines.close();
  child.stdin.destroy();
  if (child.exitCode === null && child.signalCode === null) child.kill();
  const closed = NodeEvents.once(backend, "close");
  backend.close();
  backend.closeAllConnections();
  await Promise.all([exited.catch(() => {}), closed]);
}
