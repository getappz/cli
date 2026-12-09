import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import test from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";

const [binary, selected] = process.argv.slice(2);
assert.ok(binary, "Usage: node rust/app/tests/http_surface_parity.mjs <Rust binary> [case]");
const root = fileURLToPath(new URL("../../../", import.meta.url));
const original = join(root, "apps", "server", "src", "bin.ts");

const cases = [
  ["project snapshot", "GET", "/api/projects"],
  ["project mutation", "POST", "/api/projects/mutate", {}],
  ["orchestration shell snapshot", "GET", "/api/orchestration/shell"],
  ["RPC WebSocket ticket", "POST", "/api/auth/websocket-ticket/rpc", {}],
  ["media WebSocket ticket", "POST", "/api/auth/websocket-ticket/media", {}],
  ["MCP tool list", "POST", "/mcp", { jsonrpc: "2.0", id: 1, method: "tools/list" }],
];

async function capture(native, casesToRun) {
  const reservation = createServer().listen(0, "127.0.0.1");
  await once(reservation, "listening");
  const { port } = reservation.address();
  await new Promise((done) => reservation.close(done));
  const origin = "http://127.0.0.1:" + port;
  const home = await mkdtemp(join(tmpdir(), "t3-http-surface-"));
  const fallback = join(home, "fallback.log");
  // Start with only process-launch necessities so a user's auth, cloud, or
  // Rust frontend settings cannot change which server or profile is tested.
  const env = Object.fromEntries(
    Object.entries(process.env).filter(([key]) =>
      /^(PATH|SYSTEMROOT|WINDIR|SYSTEMDRIVE|COMSPEC|PATHEXT|TEMP|TMP|TMPDIR)$/i.test(key),
    ),
  );
  Object.assign(env, {
    HOME: home,
    USERPROFILE: home,
    T3CODE_HOME: home,
    CI: "1",
    NO_COLOR: "1",
    T3CODE_TELEMETRY_ENABLED: "false",
    ...(native ? { RUST_ANYTHING_FALLBACK_LOG: fallback } : {}),
  });
  const argv = [
    "serve",
    "--host",
    "127.0.0.1",
    "--port",
    String(port),
    "--base-dir",
    home,
    "--no-browser",
    "--dev-url",
    "http://127.0.0.1:1",
  ];
  const child = spawn(native ?? process.execPath, native ? argv : [original, ...argv], {
    cwd: root,
    env,
    stdio: ["ignore", "pipe", "pipe"],
    windowsHide: true,
  });
  const closed = once(child, "close");
  void closed.catch(() => {});
  let output = "";
  for (const stream of [child.stdout, child.stderr]) {
    stream.setEncoding("utf8").on("data", (chunk) => {
      output = (output + chunk).slice(-8192);
    });
  }
  try {
    const deadline = Date.now() + 150_000;
    for (;;) {
      await Promise.race([
        delay(100),
        closed.then(([code]) => {
          throw new Error("Server exited " + code + "\n" + output);
        }),
      ]);
      try {
        const response = await fetch(origin + "/.well-known/t3/environment", {
          signal: AbortSignal.timeout(1000),
        });
        await response.body?.cancel();
        if (response.ok) break;
        throw new Error("Readiness response: " + response.status);
      } catch (error) {
        if (Date.now() >= deadline)
          throw new Error("Server did not start\n" + output, { cause: error });
      }
    }

    const results = [];
    for (const [, method, path, body] of casesToRun) {
      const response = await fetch(origin + path, {
        method,
        headers:
          body === undefined
            ? {}
            : {
                "Content-Type": "application/json",
                Accept: "application/json, text/event-stream",
              },
        body: JSON.stringify(body),
        redirect: "manual",
        signal: AbortSignal.timeout(5000),
      });
      const type = response.headers.get("content-type")?.split(";")[0] ?? null;
      const text = await response.text();
      const data = type === "application/json" && text ? JSON.parse(text) : text;
      // The servers mint independent trace IDs for each request.
      if (data && Object.hasOwn(data, "traceId")) {
        assert.match(data.traceId, /^[a-f0-9]{32}$/);
        data.traceId = "<trace-id>";
      }
      results.push({
        status: response.status,
        type,
        challenge: response.headers.get("www-authenticate")?.replaceAll(origin, "<origin>") ?? null,
        body: data,
      });
    }
    if (native) {
      const log = await readFile(fallback, "utf8").catch((error) => {
        if (error.code !== "ENOENT") throw error;
        return "";
      });
      assert.equal(log, "", "Rust delegated a request to Node");
    }
    return results;
  } finally {
    if (child.exitCode === null && child.signalCode === null) child.kill();
    await closed.catch(() => {});
    await rm(home, { recursive: true, force: true, maxRetries: 4, retryDelay: 100 });
  }
}

const selectedCases = selected ? cases.filter(([name]) => name === selected) : cases;
assert.ok(selectedCases.length, "Unknown case " + selected);
test("anonymous HTTP requests match the Node wire contract", async (t) => {
  const expected = await capture(null, selectedCases);
  const actual = await capture(resolve(binary), selectedCases);
  for (const [index, [name]] of selectedCases.entries()) {
    await t.test(name, () => {
      assert.ok(expected[index].status >= 400, "Node accepted an anonymous protected request");
      assert.deepEqual(actual[index], expected[index]);
    });
  }
});
