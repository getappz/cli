import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { on, once } from "node:events";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";

const args = process.argv.slice(2);
const scenarios = [
  "daily",
  "hourly",
  "invalid-window",
  "rates",
  "consent",
  "grant",
  "scope",
  "pi",
  "muse",
];
if (args[0] === "--compare") {
  assert.ok(args[1], "pass the path to the Rust t3 binary");
  for (const scenario of args.slice(2).length ? args.slice(2) : scenarios) {
    const script = fileURLToPath(import.meta.url);
    const run = (...args) =>
      JSON.parse(
        execFileSync(process.execPath, [script, ...args, scenario], {
          encoding: "utf8",
          timeout: 110_000,
          windowsHide: true,
        }),
      );
    assert.deepEqual(run("--native", args[1]), run(), scenario);
    console.log(`${scenario}: matched`);
  }
  process.exit(0);
}
const native = args[0] === "--native" ? resolve(args.splice(0, 2)[1]) : null;
const [scenario] = args;
if (![...scenarios, "limits"].includes(scenario)) process.exit(2);

const original = fileURLToPath(new URL("../../../apps/server/src/bin.ts", import.meta.url));
const base = await mkdtemp(join(tmpdir(), "t3-usage-parity-"));
const reservation = createServer().listen(0, "127.0.0.1");
await once(reservation, "listening");
const { port } = reservation.address();
await new Promise((done) => reservation.close(done));
const origin = `http://127.0.0.1:${port}`;
const userdata = join(base, "userdata");
const claude = join(base, "claude", "projects");
const codex = join(base, "codex", "sessions");
const day = new Date().toISOString().slice(0, 10);
const date = (time) => `${day}T${time}.000Z`;
const model = "fixture-model";
const fallback = join(base, "fallback.log");
const museBinary = join(base, process.platform === "win32" ? "muse-fixture.exe" : "muse-fixture");
let credential = "usage-parity-fixture-credential-0000";
let child;
let socket;
try {
  await Promise.all([userdata, claude, codex].map((dir) => mkdir(dir, { recursive: true })));
  const instances = Object.fromEntries(
    ["claudeAgent", "codex", "pi", "openCode", "muse", "antigravity", "cursor"].map((driver) => [
      driver,
      { driver, enabled: false },
    ]),
  );
  const access = ["consent", "grant"].includes(scenario) ? {} : { usageAccess: "allowed" };
  for (const [driver, home] of [
    ["claudeAgent", claude],
    ["codex", codex],
  ]) {
    instances[driver] = { driver, config: { homePath: resolve(home, "..") }, ...access };
  }
  if (scenario === "pi") {
    const pi = join(base, "pi sessions");
    const launch = join(base, "pi launch");
    instances.pi = {
      driver: "pi",
      enabled: true,
      usageAccess: "allowed",
      config: { launchArgs: `--session-dir ${launch.replaceAll(" ", "\\ ")}` },
      environment: [{ name: "PI_CODING_AGENT_SESSION_DIR", value: pi, sensitive: false }],
    };
    for (const [index, path] of [launch, pi].entries()) {
      await mkdir(path);
      await writeFile(
        join(path, "session.jsonl"),
        [
          { type: "session", id: `pi-session-${index}` },
          {
            type: "message",
            id: `usage-${index}`,
            timestamp: date("03:00:00"),
            message: {
              role: "assistant",
              provider: "fixture",
              model: index ? model : "launch-model",
              usage: { input: 4, output: 5, cacheRead: 6, cost: { total: 0.15 } },
            },
          },
        ]
          .map((record) => JSON.stringify(record))
          .join("\n") + "\n",
      );
    }
  }
  if (scenario === "limits") {
    const fake = join(base, process.platform === "win32" ? "codex-fixture.exe" : "codex-fixture");
    const source = fileURLToPath(new URL("./fixtures/usage_codex.rs", import.meta.url));
    execFileSync("rustc", ["--edition", "2024", "-o", fake, source], {
      windowsHide: true,
      timeout: 15_000,
    });
    instances.codex.config.binaryPath = fake;
  }
  if (scenario === "muse") {
    const home = join(base, "muse home");
    const source = fileURLToPath(new URL("./fixtures/usage_muse.rs", import.meta.url));
    execFileSync("rustc", ["--edition", "2024", "-o", museBinary, source], {
      windowsHide: true,
      timeout: 15_000,
    });
    instances.muse = {
      driver: "muse",
      enabled: true,
      usageAccess: "allowed",
      config: { binaryPath: museBinary },
      environment: [
        { name: "MUSE_USAGE_FIXTURE_HOME", value: home, sensitive: false },
        { name: "META_API_KEY", value: "fixture-key", sensitive: false },
      ],
    };
    const otherHome = join(base, "other muse home");
    instances.otherMuse = {
      ...instances.muse,
      environment: [{ name: "MUSE_USAGE_FIXTURE_HOME", value: otherHome, sensitive: false }],
    };
    const entry = (id, session, event, version, source) => ({
      schema_version: 1,
      record_type: "event",
      payload_type: "runtime.session",
      payload_schema_version: version,
      id,
      recorded_at: Date.parse(date("03:00:00")) * 1000,
      stream: { kind: "session", id: session },
      payload: { source_run_record_id: source, event },
    });
    const event = {
      kind: "model_completed",
      model,
      usage: {
        input_tokens: 10,
        output_tokens: 5,
        cache_read_tokens: 4,
        cache_write_tokens: 3,
        reasoning_tokens: 2,
      },
    };
    for (const [dir, rows] of [
      ["a", [entry("original", "muse-session", event, 1)]],
      [
        "b",
        [
          entry("copy", "copied-session", event, 1, "original"),
          entry(
            "review",
            "review-session",
            { ...event, kind: "automated_review_completed", model: { model_id: model } },
            3,
          ),
        ],
      ],
    ]) {
      const path = join(home, "sessions", dir);
      await mkdir(path, { recursive: true });
      await writeFile(
        join(path, "session.jsonl"),
        rows.map((row) => JSON.stringify(row)).join("\n") + "\n",
      );
      await writeFile(
        join(path, "unrelated.jsonl"),
        JSON.stringify(entry("unrelated", "unrelated", event, 1)) + "\n",
      );
    }
    const other = join(otherHome, "sessions");
    await mkdir(other, { recursive: true });
    await writeFile(
      join(other, "session.jsonl"),
      JSON.stringify(
        entry(
          "other-copy",
          "other-session",
          { ...event, usage: { ...event.usage, output_tokens: 9 } },
          1,
          "original",
        ),
      ) + "\n",
    );
  }
  await writeFile(
    join(userdata, "settings.json"),
    JSON.stringify({ providerInstances: instances }),
  );
  await writeFile(
    join(userdata, "usage-model-rates.json"),
    JSON.stringify({
      // Keep the fixture offline even if startup outlasts the rate-refresh floor.
      fetchedAtMs: Date.now() + 3_600_000,
      document: { [model]: { input_cost_per_token: 0.01, output_cost_per_token: 0.02 } },
    }),
  );
  await writeFile(
    join(claude, "first.jsonl"),
    [1, 2]
      .map((input) =>
        JSON.stringify({
          type: "assistant",
          sessionId: "claude-session",
          timestamp: date("01:15:00"),
          requestId: "request-1",
          message: { id: "message-1", model, usage: { input_tokens: input, output_tokens: 3 } },
        }),
      )
      .join("\n") + "\n",
  );
  const usage = {
    input_tokens: 10,
    cached_input_tokens: 4,
    output_tokens: 5,
    reasoning_output_tokens: 2,
    total_tokens: 15,
  };
  await writeFile(
    join(codex, "rollout.jsonl"),
    [
      { type: "session_meta", payload: { id: "codex-session" } },
      { type: "turn_context", payload: { model } },
      {
        type: "event_msg",
        payload: {
          type: "token_count",
          info: { last_token_usage: usage, total_token_usage: usage },
        },
      },
      {
        type: "event_msg",
        payload: {
          type: "token_count",
          info: { last_token_usage: usage, total_token_usage: usage },
        },
      },
    ]
      .map((row) => JSON.stringify({ ...row, timestamp: date("01:20:00") }))
      .join("\n") + "\n",
  );

  const env = {
    ...process.env,
    T3CODE_DEV_AUTH_TOKEN: credential,
    T3CODE_HOST_ID: "usage-parity-host",
    T3CODE_TELEMETRY_ENABLED: "false",
    RUST_ANYTHING_FALLBACK_LOG: fallback,
    NODE_DISABLE_COMPILE_CACHE: "1",
  };
  for (const key of Object.keys(env)) {
    if (key.startsWith("T3CODE_RUST_")) delete env[key];
  }
  const flags = [
    "serve",
    "--host",
    "127.0.0.1",
    "--port",
    String(port),
    "--base-dir",
    base,
    "--no-browser",
    "--dev-url",
    "http://127.0.0.1:1",
  ];
  child = spawn(native ?? process.execPath, native ? flags : [original, ...flags], {
    env,
    cwd: fileURLToPath(new URL("../../../", import.meta.url)),
    stdio: ["ignore", "pipe", "pipe"],
    windowsHide: true,
  });
  let stderr = "";
  child.stdout.setEncoding("utf8").on("data", (data) => {
    stderr = (stderr + data).slice(-3000);
  });
  child.stderr.setEncoding("utf8").on("data", (data) => {
    stderr = (stderr + data).slice(-3000);
  });
  const deadline = Date.now() + 70_000;
  while (true) {
    const response = await fetch(`${origin}/.well-known/t3/environment`, {
      signal: AbortSignal.timeout(1_000),
    }).catch(() => null);
    await response?.body?.cancel();
    if (response?.ok) break;
    assert(
      child.exitCode === null && child.signalCode === null && Date.now() < deadline,
      stderr || `server did not start (code ${child.exitCode}, signal ${child.signalCode})`,
    );
    await delay(100);
  }
  if (native) {
    const scopes =
      scenario === "scope"
        ? ["--scope", "orchestration:read"]
        : [
            "--scope",
            "orchestration:read",
            "--scope",
            "diagnostics:read",
            "--scope",
            "providers:manage",
          ];
    const pair = ["pair", ...scopes, "--base-dir", base];
    const paired = execFileSync(native, pair, {
      encoding: "utf8",
      env,
      windowsHide: true,
      timeout: 15_000,
    });
    credential = /^Token: (.+)$/m.exec(paired)?.[1];
    assert.ok(credential);
  }
  const session = await fetch(`${origin}/api/auth/browser-session`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ credential }),
  });
  assert.equal(session.status, 200);
  const cookie = session.headers.getSetCookie()[0].split(";", 1)[0];
  await session.body.cancel();
  if (!native && scenario === "scope") {
    const response = await fetch(`${origin}/api/auth/session`, { headers: { cookie } });
    const { sessionId } = await response.json();
    assert.ok(sessionId);
    const db = new DatabaseSync(join(userdata, "statev2.sqlite"));
    try {
      const updated = db
        .prepare("UPDATE auth_sessions SET scopes = ? WHERE session_id = ?")
        .run(JSON.stringify(["orchestration:read"]), sessionId);
      assert.equal(updated.changes, 1);
    } finally {
      db.close();
    }
  }
  const ticketResponse = await fetch(`${origin}/api/auth/websocket-ticket/rpc`, {
    method: "POST",
    headers: { cookie },
  });
  assert.equal(ticketResponse.status, 200);
  const { ticket } = await ticketResponse.json();
  socket = new WebSocket(
    `ws://127.0.0.1:${port}/ws?orchestrationProtocol=2&wsTicket=${encodeURIComponent(ticket)}`,
  );
  await once(socket, "open", { signal: AbortSignal.timeout(5_000) });
  let payload = { sinceDay: day, untilDay: day, timeZone: "Asia/Kolkata", awaitRefresh: true };
  if (scenario === "hourly") {
    payload = {
      ...payload,
      resolution: "hour",
      sinceTime: date("01:10:00"),
      untilTime: date("02:10:00"),
    };
  }
  if (scenario === "invalid-window") payload.sinceDay = "9999-12-31";
  let request = 0;
  async function rpc(tag, payload) {
    const id = String(++request);
    const replies = on(socket, "message", { signal: AbortSignal.timeout(25_000) });
    socket.send(JSON.stringify({ _tag: "Request", id, tag, payload, headers: [] }));
    for await (const [event] of replies) {
      const frame = JSON.parse(event.data);
      if (frame._tag === "Exit" && frame.requestId === id) return frame.exit;
      if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
    }
    throw new Error(`WebSocket closed before ${tag} replied`);
  }
  if (scenario === "grant") {
    const config = await rpc("server.getConfig", {});
    assert.equal(config._tag, "Success");
    assert.ok(config.value.settings.providerInstances.claudeAgent);
    const grant = await rpc("server.updateSettings", {
      patch: {},
      providerInstanceMutation: {
        operation: "upsert",
        instanceId: "claudeAgent",
        instance: {
          ...config.value.settings.providerInstances.claudeAgent,
          driver: "claudeAgent",
          usageAccess: "allowed",
        },
      },
    });
    assert.equal(grant._tag, "Success", JSON.stringify(grant));
    assert.equal(grant.value.providerInstances.claudeAgent.usageAccess, "allowed");
    const stored = JSON.parse(await readFile(join(userdata, "settings.json"), "utf8"));
    assert.equal(stored.providerInstances.claudeAgent.config.homePath, resolve(claude, ".."));
  }
  let exit;
  if (scenario === "muse") {
    const cold = await rpc("server.getUsageSummary", { ...payload, awaitRefresh: false });
    assert.equal(cold._tag, "Success", JSON.stringify(cold));
    const source = cold.value.sources.find((source) => source.fingerprint.provider === "muse");
    assert.ok(source?.refreshing || source?.scannedFiles === 2, JSON.stringify(cold.value.sources));
  }
  if (scenario === "limits") {
    if (!native) await rpc("server.refreshProviders", { instanceId: "codex" });
    const refresh = await rpc("server.refreshProviders", { limitsOnly: true, instanceId: "codex" });
    assert.deepEqual(refresh, { _tag: "Success", value: { providers: [] } });
    const config = await rpc("server.getConfig", {});
    assert.equal(config._tag, "Success");
    const codex = config.value.providers.find((provider) => provider.instanceId === "codex");
    assert.ok(codex?.usageLimits, JSON.stringify(codex));
    const { checkedAt, ...limits } = codex.usageLimits;
    assert.ok(Number.isFinite(Date.parse(checkedAt)));
    exit = { _tag: "Success", value: { status: codex.auth.status, limits } };
  } else {
    exit =
      scenario === "rates"
        ? await rpc("server.refreshUsageRates", {})
        : await rpc("server.getUsageSummary", payload);
  }
  assert.ok(exit);
  assert.equal(
    exit._tag,
    ["invalid-window", "scope"].includes(scenario) ? "Failure" : "Success",
    JSON.stringify(exit),
  );
  const value = exit.value;
  if (scenario === "muse") {
    const buckets = value.buckets.filter((bucket) => bucket.provider === "muse");
    assert.equal(buckets.length, 1, JSON.stringify(value.sources));
    assert.deepEqual(buckets[0].totals, {
      uncachedInputTokens: 6,
      cachedInputTokens: 8,
      cacheCreationTokens: 6,
      outputTokens: 14,
      reasoningTokens: 4,
    });
    if (native) await rm(museBinary);
    const warm = await rpc("server.getUsageSummary", payload);
    assert.equal(warm._tag, "Success");
    assert.deepEqual(
      warm.value.buckets.filter((bucket) => bucket.provider === "muse"),
      buckets,
    );
  }
  if (value) {
    delete value.readAt;
    delete value.scanDurationMs;
    if (value.pricing) value.pricing.fetchedAt = Boolean(value.pricing.fetchedAt);
    if ("fetchedAt" in value) value.fetchedAt = Boolean(value.fetchedAt);
    for (const source of value.sources ?? []) {
      if (source.fingerprint.volumeId) source.fingerprint.volumeId = "<volume>";
    }
  }
  if (native) {
    const log = await readFile(fallback, "utf8").catch((error) => {
      if (error.code !== "ENOENT") throw error;
      return "";
    });
    assert.equal(log, "");
  }
  const normalized = JSON.stringify(exit, (_, field) =>
    field && typeof field === "object" && !Array.isArray(field)
      ? Object.fromEntries(Object.entries(field).sort(([a], [b]) => a.localeCompare(b)))
      : field,
  )
    .replaceAll(JSON.stringify(base).slice(1, -1), "<fixture>")
    .replaceAll(day + "T", "2000-01-01T")
    .replaceAll(JSON.stringify(day), '"2000-01-01"')
    .replaceAll(`'${day}'`, "'2000-01-01'");
  console.log(normalized);
} finally {
  socket?.close();
  if (child && child.exitCode === null && child.signalCode === null) {
    const exited = once(child, "exit");
    child.kill();
    await exited;
  }
  await rm(base, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 });
}
