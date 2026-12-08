import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeEvents from "node:events";
import * as NodeFSP from "node:fs/promises";
import * as NodeHttp from "node:http";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeTimersPromises from "node:timers/promises";

const args = process.argv.slice(2);
NodeAssert.equal(args.length, 2, "usage_sources_parity.mjs <Node server entry> <Rust binary>");
const [nodeEntry, native] = args.map((path) => NodePath.resolve(path));

async function test(executable) {
  const data = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-source-fixture-"));
  let child,
    socket,
    redeemed = false;
  const redeemedIds = [];
  const requestErrors = [];
  const respond = async (req, res) => {
    const out = (object, status = 200) => {
      res.writeHead(status, { "content-type": "application/json" });
      res.end(JSON.stringify(object));
    };
    if (req.headers.authorization !== "Bearer fixture-token") return out({}, 401);
    if (req.url === "/quota")
      return out({
        version: 1,
        accounts: [
          {
            id: "external",
            label: "External",
            token: "never exposed",
            windows: [{ id: "weekly", kind: "weekly", label: "Weekly", usedPercent: 35 }],
          },
        ],
      });
    if (req.url === "/team/v0/management/auth-files")
      return out({
        files: [
          {
            id: "codex.json",
            auth_index: "a",
            provider: "codex",
            email: "test@example.invalid",
            id_token: { chatgpt_account_id: "account" },
          },
          { id: "claude.json", auth_index: "b", provider: "claude" },
          { id: "unknown.json", auth_index: "c", provider: "unknown" },
        ],
      });
    if (req.url.startsWith("/team/v0/management/auth-files/models?")) {
      return out({ models: [{ id: req.url.includes("codex") ? "codex-model" : "claude-model" }] });
    }
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    const body = JSON.parse(Buffer.concat(chunks).toString() || "{}");
    if (req.url === "/team/v0/management/reset-quota") {
      NodeAssert.equal(body.auth_index, "a");
      return out({});
    }
    NodeAssert.equal(req.url, "/team/v0/management/api-call");
    NodeAssert.equal(body.header.Authorization, "Bearer $TOKEN$");
    const wrapped = (value) => out({ status_code: 200, body: JSON.stringify(value) });
    if (body.url.endsWith("/consume")) {
      const credit = JSON.parse(body.data);
      NodeAssert.equal(credit.credit_id, "credit");
      redeemedIds.push(credit.redeem_request_id);
      if (redeemed) return wrapped({ code: "already_redeemed" });
      redeemed = true;
      return wrapped({ code: "reset" });
    }
    if (body.url.endsWith("/rate-limit-reset-credits"))
      return wrapped({
        credits: redeemed
          ? []
          : [
              {
                id: "credit",
                status: "available",
                reset_type: "codex_rate_limits",
                expires_at: "2099-01-01T00:00:00Z",
              },
            ],
      });
    if (body.url.includes("anthropic"))
      return wrapped({ five_hour: { utilization: "malformed", resets_at: null } });
    return wrapped({
      plan_type: "plus",
      rate_limit: { primary_window: { used_percent: redeemed ? 0 : 44, reset_at: 1893456000 } },
    });
  };
  const upstream = NodeHttp.createServer((request, response) => {
    respond(request, response).catch((error) => {
      requestErrors.push(error);
      response.writeHead(500).end();
    });
  }).listen(0, "127.0.0.1");
  try {
    await NodeEvents.once(upstream, "listening");
    const fixtureHost = `127.0.0.1:${upstream.address().port}`;
    const upstreamOrigin = `http://${fixtureHost}`;
    const normalize = (value) =>
      JSON.parse(
        JSON.stringify(value, (key, field) => {
          if (key === "checkedAt") return undefined;
          if (typeof field === "string") return field.replace(fixtureHost, "fixture-host");
          return field;
        }),
      );
    const reservation = NodeHttp.createServer().listen(0, "127.0.0.1");
    await NodeEvents.once(reservation, "listening");
    const { port } = reservation.address();
    await new Promise((done) => reservation.close(done));
    const origin = "http://127.0.0.1:" + port;
    const userdata = NodePath.join(data, "userdata");
    await NodeFSP.mkdir(userdata);
    const instances = Object.fromEntries(
      ["claudeAgent", "codex", "cursor", "grok", "opencode", "pi", "muse", "antigravity"].map(
        (driver) => [driver, { driver, enabled: false }],
      ),
    );
    const usageLimitSources = {
      broken: { kind: "cliproxy", url: "localhost:8317" },
      hub: {
        kind: "cliproxy",
        url: upstreamOrigin + "/team/management.html",
        managementKey: "fixture-token",
      },
      quota: { kind: "http", url: upstreamOrigin + "/quota", managementKey: "fixture-token" },
    };
    await NodeFSP.writeFile(
      NodePath.join(userdata, "settings.json"),
      JSON.stringify({ providerInstances: instances, usageLimitSources }),
    );
    await NodeFSP.writeFile(
      NodePath.join(userdata, "usage-model-rates.json"),
      JSON.stringify({
        fetchedAtMs: Date.now() + 3_600_000,
        document: { fixture_model: { input_cost_per_token: 0, output_cost_per_token: 0 } },
      }),
    );
    const flags = [
      "serve",
      "--host",
      "127.0.0.1",
      "--port",
      String(port),
      "--base-dir",
      data,
      "--no-browser",
      "--dev-url",
      "http://127.0.0.1:1",
    ];
    let credential = "usage-source-synthetic-credential";
    const env = {
      ...process.env,
      T3CODE_DEV_AUTH_TOKEN: credential,
      T3CODE_TELEMETRY_ENABLED: "false",
      NODE_DISABLE_COMPILE_CACHE: "1",
    };
    for (const key of Object.keys(env)) {
      if (key.startsWith("T3CODE_RUST_")) delete env[key];
    }
    child = NodeChildProcess.spawn(
      executable ?? process.execPath,
      executable ? flags : [nodeEntry, ...flags],
      {
        stdio: ["ignore", "pipe", "pipe"],
        env,
      },
    );
    let logs = "";
    for (const stream of [child.stdout, child.stderr])
      stream.on("data", (chunk) => (logs = (logs + chunk).slice(-2000)));
    const deadline = Date.now() + 45000;
    while (
      !(
        await fetch(origin + "/.well-known/t3/environment", {
          signal: AbortSignal.timeout(1_000),
        }).catch(() => null)
      )?.ok
    ) {
      NodeAssert.ok(child.exitCode === null && Date.now() < deadline, logs);
      await NodeTimersPromises.setTimeout(100);
    }
    if (executable)
      credential = /^Token: (.+)$/m.exec(
        NodeChildProcess.execFileSync(
          executable,
          [
            "pair",
            "--scope",
            "orchestration:read",
            "--scope",
            "providers:manage",
            "--scope",
            "settings:write",
            "--base-dir",
            data,
          ],
          { encoding: "utf8", env, timeout: 15_000 },
        ),
      )[1];
    const session = await fetch(origin + "/api/auth/browser-session", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ credential }),
    });
    NodeAssert.equal(session.status, 200);
    const cookie = session.headers.getSetCookie()[0].split(";")[0];
    await session.body.cancel();
    const ticketRes = await fetch(origin + "/api/auth/websocket-ticket/rpc", {
      method: "POST",
      headers: { cookie },
    });
    NodeAssert.equal(ticketRes.status, 200);
    const { ticket } = await ticketRes.json();
    socket = new WebSocket(
      "ws://127.0.0.1:" +
        port +
        "/ws?orchestrationProtocol=2&clientCapabilities=httpUsageLimitSources&wsTicket=" +
        encodeURIComponent(ticket),
    );
    await NodeEvents.once(socket, "open", { signal: AbortSignal.timeout(5000) });
    const events = new NodeEvents.EventEmitter();
    let latestSources = [];
    const pending = new Map();
    let sequence = 0;
    socket.addEventListener("message", ({ data }) => {
      const frame = JSON.parse(data);
      if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
      if (frame._tag === "Chunk") {
        for (const event of frame.values) {
          if (event.type === "usageLimitSourcesUpdated") {
            latestSources = event.payload.sources;
            events.emit("sources", latestSources);
          }
        }
        socket.send(JSON.stringify({ _tag: "Ack", requestId: frame.requestId }));
      }
      if (frame._tag === "Exit") pending.get(frame.requestId)?.(frame.exit);
    });
    const send = (id, tag, payload) =>
      socket.send(JSON.stringify({ _tag: "Request", id, tag, payload, headers: [] }));
    const rpc = async (tag, payload) => {
      const id = String(++sequence);
      const result = await new Promise((resolve, reject) => {
        const timeout = setTimeout(() => reject(new Error(tag + " timeout " + logs)), 30000);
        pending.set(id, (exit) => {
          clearTimeout(timeout);
          resolve(exit);
        });
        send(id, tag, payload);
      });
      NodeAssert.equal(result._tag, "Success", JSON.stringify(result));
      return result.value;
    };
    const sources = async (accept) => {
      if (accept(latestSources)) return normalize(latestSources);
      for await (const [rows] of NodeEvents.on(events, "sources", {
        signal: AbortSignal.timeout(15_000),
      })) {
        if (accept(rows)) return normalize(rows);
      }
      NodeAssert.fail("No matching usage limit source event");
    };
    send("config", "subscribeServerConfig", { usageLimitSources: true });
    const config = await rpc("server.getConfig", {});
    NodeAssert.ok(!JSON.stringify(config.settings).includes("fixture-token"));
    await rpc("server.refreshProviders", { limitsOnly: true });
    const before = await sources((rows) => rows.length === 3);
    const payload = { sourceId: "hub", accountId: "codex.json", creditId: "credit" };
    const first = await rpc("provider.consumeResetCredit", payload);
    const retry = await rpc("provider.consumeResetCredit", payload);
    const after = await sources(
      (rows) =>
        rows.find((row) => row.id === "hub")?.accounts[0]?.usageLimits.resetCredits
          ?.availableCount === 0,
    );
    NodeAssert.deepEqual(first, { outcome: "reset" });
    NodeAssert.deepEqual(retry, { outcome: "alreadyRedeemed" });
    NodeAssert.deepEqual(requestErrors, []);
    NodeAssert.equal(redeemedIds.length, 2);
    NodeAssert.equal(redeemedIds[0], redeemedIds[1]);
    return {
      settings: config.settings.usageLimitSources.broken,
      before,
      first,
      retry,
      after,
      redeemedId: redeemedIds[0],
    };
  } finally {
    socket?.close();
    if (child?.exitCode === null && child.signalCode === null) {
      const exited = NodeEvents.once(child, "exit");
      child.kill();
      await exited;
    }
    await new Promise((resolve) => upstream.close(resolve));
    await NodeFSP.rm(data, { recursive: true, force: true, maxRetries: 4, retryDelay: 100 });
  }
}
const expected = await test(null);
const actual = await test(native);
NodeAssert.deepEqual(actual, expected);
console.log("usage source WebSocket fixture matched");
