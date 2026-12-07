import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeEvents from "node:events";
import * as NodeFSP from "node:fs/promises";
import * as NodeNet from "node:net";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeTimersPromises from "node:timers/promises";

NodeAssert.default.ok(process.argv[2], "pass the built Rust t3 executable");
const home = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-native-traces-"));
const fallback = NodePath.join(home, "fallback.log");
const logs = NodePath.join(home, "userdata", "logs");
const host = "127.0.0.1";
const reserve = NodeNet.createServer().listen(0, host);
await NodeEvents.once(reserve, "listening");
const { port } = reserve.address();
await new Promise((done) => reserve.close(done));
const env = {
  ...process.env,
  T3CODE_HOME: home,
  RUST_ANYTHING_FALLBACK_LOG: fallback,
  T3CODE_TRACE_MAX_BYTES: "65536",
  T3CODE_TRACE_MAX_FILES: "24",
  T3CODE_TRACE_BATCH_WINDOW_MS: "30",
};
const child = NodeChildProcess.spawn(
  NodePath.resolve(process.argv[2]),
  ["serve", "--host", host, "--port", String(port), "--no-browser"],
  {
    env,
    windowsHide: true,
    detached: process.platform !== "win32",
    stdio: "ignore",
  },
);
const url = `http://${host}:${port}`;
const ticket = "/api/auth/websocket-ticket";
const logText = async () => {
  const files = (await NodeFSP.readdir(logs)).filter(
    (name) => name.startsWith("server.trace") && name.includes(".ndjson"),
  );
  return (
    await Promise.all(
      files.map((name) => NodeFSP.readFile(NodePath.join(logs, name), "utf8").catch(() => "")),
    )
  ).join("\n");
};
try {
  const deadline = Date.now() + 180_000;
  while (true) {
    const response = await fetch(url + "/.well-known/t3/environment").catch(() => undefined);
    await response?.body?.cancel();
    if (response?.ok) break;
    NodeAssert.default.ok(
      Date.now() < deadline && child.exitCode === null,
      "test server must become ready",
    );
    await NodeTimersPromises.setTimeout(100);
  }
  const before = await NodeFSP.readFile(fallback, "utf8");
  const ids = await Promise.all(
    Array.from({ length: 80 }, async () => {
      const response = await fetch(url + ticket, { method: "POST" });
      NodeAssert.default.equal(response.status, 401);
      return (await response.json()).traceId;
    }),
  );
  NodeAssert.default.equal(new Set(ids).size, ids.length);
  NodeAssert.default.equal(
    await NodeFSP.readFile(fallback, "utf8"),
    before,
    "native requests must not reach the backend",
  );
  const secret = "fixture-sensitive-query-value";
  const delegated = await fetch(url + ticket + "?wsTicket=" + secret, { method: "POST" });
  NodeAssert.default.equal(delegated.status, 401);
  const delegatedId = (await delegated.json()).traceId;
  NodeAssert.default.notEqual(await NodeFSP.readFile(fallback, "utf8"), before);
  const end = Date.now() + 15_000;
  while (true) {
    const text = await logText();
    NodeAssert.default.ok(!text.includes(secret), "trace files must exclude query credentials");
    const spans = text
      .split("\n")
      .filter((line) => line.startsWith("{") && line.endsWith("}"))
      .map(JSON.parse);
    const serverSpans = new Map(
      spans.filter((s) => s.kind === "server").map((s) => [s.traceId, s]),
    );
    if (ids.every((id) => serverSpans.has(id)) && serverSpans.has(delegatedId)) {
      for (const id of ids) {
        const span = serverSpans.get(id);
        NodeAssert.default.match(span.spanId, /^[0-9a-f]{16}$/);
        NodeAssert.default.equal(span.attributes["url.path"], ticket);
        NodeAssert.default.equal(span.attributes["http.response.status_code"], 401);
        NodeAssert.default.ok(BigInt(span.endTimeUnixNano) >= BigInt(span.startTimeUnixNano));
      }
      console.log(
        "80 native rejections and the delegated request share searchable redacted trace files.",
      );
      break;
    }
    NodeAssert.default.ok(
      Date.now() < end,
      "all native and delegated IDs must reach the single trace writer",
    );
    await NodeTimersPromises.setTimeout(100);
  }
} finally {
  if (child.exitCode === null && child.pid !== undefined) {
    if (process.platform === "win32")
      NodeChildProcess.execFileSync("taskkill", ["/pid", String(child.pid), "/t", "/f"], {
        stdio: "ignore",
      });
    else process.kill(-child.pid, "SIGTERM");
  }
}
