import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { once } from "node:events";
import { mkdtemp, readdir, readFile } from "node:fs/promises";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";

assert.ok(process.argv[2], "pass the built Rust t3 executable");
const home = await mkdtemp(join(tmpdir(), "t3-native-traces-"));
const fallback = join(home, "fallback.log");
const logs = join(home, "userdata", "logs");
const host = "127.0.0.1";
const reserve = createServer().listen(0, host);
await once(reserve, "listening");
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
const child = spawn(
  resolve(process.argv[2]),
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
  const files = (await readdir(logs)).filter(
    (name) => name.startsWith("server.trace") && name.includes(".ndjson"),
  );
  return (
    await Promise.all(files.map((name) => readFile(join(logs, name), "utf8").catch(() => "")))
  ).join("\n");
};
try {
  const deadline = Date.now() + 180_000;
  while (true) {
    const response = await fetch(url + "/.well-known/t3/environment").catch(() => undefined);
    await response?.body?.cancel();
    if (response?.ok) break;
    assert.ok(Date.now() < deadline && child.exitCode === null, "test server must become ready");
    await sleep(100);
  }
  const before = await readFile(fallback, "utf8");
  const ids = await Promise.all(
    Array.from({ length: 80 }, async () => {
      const response = await fetch(url + ticket, { method: "POST" });
      assert.equal(response.status, 401);
      return (await response.json()).traceId;
    }),
  );
  assert.equal(new Set(ids).size, ids.length);
  assert.equal(
    await readFile(fallback, "utf8"),
    before,
    "native requests must not reach the backend",
  );
  const secret = "fixture-sensitive-query-value";
  const delegated = await fetch(url + ticket + "?wsTicket=" + secret, { method: "POST" });
  assert.equal(delegated.status, 401);
  const delegatedId = (await delegated.json()).traceId;
  assert.notEqual(await readFile(fallback, "utf8"), before);
  const end = Date.now() + 15_000;
  while (true) {
    const text = await logText();
    assert.ok(!text.includes(secret), "trace files must exclude query credentials");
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
        assert.match(span.spanId, /^[0-9a-f]{16}$/);
        assert.equal(span.attributes["url.path"], ticket);
        assert.equal(span.attributes["http.response.status_code"], 401);
        assert.ok(BigInt(span.endTimeUnixNano) >= BigInt(span.startTimeUnixNano));
      }
      console.log(
        "80 native rejections and the delegated request share searchable redacted trace files.",
      );
      break;
    }
    assert.ok(Date.now() < end, "all native and delegated IDs must reach the single trace writer");
    await sleep(100);
  }
} finally {
  if (child.exitCode === null && child.pid !== undefined) {
    if (process.platform === "win32")
      execFileSync("taskkill", ["/pid", String(child.pid), "/t", "/f"], { stdio: "ignore" });
    else process.kill(-child.pid, "SIGTERM");
  }
}
