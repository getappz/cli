import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeCrypto from "node:crypto";
import * as NodeEvents from "node:events";
import * as NodeFSP from "node:fs/promises";
import * as NodeHttp from "node:http";
import * as NodeNet from "node:net";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import * as NodeTimersPromises from "node:timers/promises";
import * as NodeURL from "node:url";

const args = process.argv.slice(2);
// ".exe" on Windows: the fixtures are built for the platform running this script.
const executableSuffix = NodePath.extname(process.execPath);
const TAB = String.fromCharCode(9);
const NL = String.fromCharCode(10);
const scenarios = [
  "daily",
  "hourly",
  "invalid-window",
  "rates",
  "consent",
  "grant",
  "claude-limits",
  "antigravity-limits",
  "cursor-limits",
  "opencode-limits",
  "fast-pricing",
  "retained-transcript",
  "grok-opencode",
  "scope",
  "pi",
  "muse",
  "providers",
  "keybindings",
  "editors",
  "provider-status",
  "provider-status-endpoint",
  "trace-format",
  "provider-status-kiro",
  "provider-status-fx",
  "provider-status-antigravity",
];
if (args[0] === "--compare") {
  NodeAssert.default.ok(args[1], "pass the path to the Rust t3 binary");
  for (const scenario of args.slice(2).length ? args.slice(2) : scenarios) {
    const script = NodeURL.fileURLToPath(import.meta.url);
    const run = (...args) =>
      JSON.parse(
        NodeChildProcess.execFileSync(process.execPath, [script, ...args, scenario], {
          encoding: "utf8",
          timeout: 210_000,
          windowsHide: true,
        }),
      );
    NodeAssert.default.deepEqual(run("--native", args[1]), run(), scenario);
    console.log(`${scenario}: matched`);
  }
  process.exit(0);
}
const native = args[0] === "--native" ? NodePath.resolve(args.splice(0, 2)[1]) : null;
const [scenario] = args;
if (![...scenarios, "limits", "providers"].includes(scenario)) process.exit(2);
// Both probe the instances their fake programs stand in for; the endpoint one routes Claude
// through a proxy named in Claude's settings.
const statusScenario = scenario.startsWith("provider-status");
const endpointScenario = scenario === "provider-status-endpoint";
// The Kiro one probes only Kiro instances, each a fake `kiro-cli`.
const kiroScenario = scenario === "provider-status-kiro";
// And the fx one only fx instances, each a fake `fx`.
const fxScenario = scenario === "provider-status-fx";
// And the Antigravity one only Antigravity instances, whose runtime it finds without running it.
const antigravityScenario = scenario === "provider-status-antigravity";
// The drivers a status scenario compares.
const statusDrivers = kiroScenario
  ? ["kiro"]
  : fxScenario
    ? ["fx"]
    : antigravityScenario
      ? ["antigravity"]
      : endpointScenario
        ? ["claudeAgent"]
        : ["codex", "claudeAgent"];

const original = process.env.T3_USAGE_PARITY_NODE_ENTRY
  ? NodePath.resolve(process.env.T3_USAGE_PARITY_NODE_ENTRY)
  : NodeURL.fileURLToPath(new URL("../../../apps/server/src/bin.ts", import.meta.url));
const base = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-usage-parity-"));
const reservation = NodeNet.createServer().listen(0, "127.0.0.1");
await NodeEvents.once(reservation, "listening");
const { port } = reservation.address();
await new Promise((done) => reservation.close(done));
const origin = `http://127.0.0.1:${port}`;
const userdata = NodePath.join(base, "userdata");
const claude = NodePath.join(base, "claude", "projects");
const codex = NodePath.join(base, "codex", "sessions");
const day = new Date().toISOString().slice(0, 10);
const date = (time) => `${day}T${time}.000Z`;
const model = "fixture-model";
const fallback = NodePath.join(base, "fallback.log");
const museBinary = NodePath.join(base, `muse-fixture${executableSuffix}`);
let credential = "usage-parity-fixture-credential-0000";
let child;
let socket;
let quotaServer;
let quotaEnvironment;
try {
  await Promise.all(
    [userdata, claude, codex].map((dir) => NodeFSP.mkdir(dir, { recursive: true })),
  );
  const instances = Object.fromEntries(
    ["claudeAgent", "codex", "pi", "opencode", "muse", "antigravity", "cursor", "grok"].map(
      (driver) => [driver, { driver, enabled: false }],
    ),
  );
  const access = ["consent", "grant"].includes(scenario) ? {} : { usageAccess: "allowed" };
  for (const [driver, home] of [
    ["claudeAgent", claude],
    ["codex", codex],
  ]) {
    instances[driver] = {
      driver,
      config: {
        homePath: NodePath.resolve(home, ".."),
        binaryPath: NodePath.join(base, `missing-${driver}${executableSuffix}`),
      },
      ...access,
    };
  }
  if (scenario === "grok-opencode") {
    const grokHome = NodePath.join(base, "grok");
    const grokSession = NodePath.join(grokHome, "sessions", "one");
    const opencodeHome = NodePath.join(base, "opencode");
    const opencodeSession = NodePath.join(opencodeHome, "storage", "message", "one");
    instances.grok = {
      driver: "grok",
      enabled: true,
      config: { enabled: true },
      usageAccess: "allowed",
      environment: [{ name: "GROK_HOME", value: grokHome }],
    };
    instances.opencode = {
      driver: "opencode",
      enabled: true,
      config: { binaryPath: NodePath.join(base, `missing-opencode${executableSuffix}`) },
      usageAccess: "allowed",
      environment: [{ name: "OPENCODE_DATA_DIR", value: opencodeHome }],
    };
    await Promise.all(
      [grokSession, opencodeSession].map((dir) => NodeFSP.mkdir(dir, { recursive: true })),
    );
    const ms = Date.parse(date("01:18:00"));
    await NodeFSP.writeFile(
      NodePath.join(grokSession, "updates.jsonl"),
      JSON.stringify({
        params: {
          sessionId: "grok-session",
          _meta: { agentTimestampMs: ms },
          update: {
            sessionUpdate: "turn_completed",
            prompt_id: "prompt",
            usage: {
              inputTokens: 100,
              cachedReadTokens: 20,
              outputTokens: 10,
              costUsdTicks: 500000000,
            },
          },
        },
      }) + "\n",
    );
    await NodeFSP.writeFile(
      NodePath.join(opencodeSession, "msg.json"),
      JSON.stringify({
        role: "assistant",
        sessionID: "opencode-session",
        modelID: model,
        time: { created: ms },
        tokens: { input: 10, output: 5, reasoning: 2, cache: { read: 3, write: 4 } },
        cost: 0.5,
      }),
    );
  }
  if (scenario === "providers") {
    // The Rust crate embeds a copy of Node's model manifest.
    const manifest = (path) =>
      NodeFSP.readFile(NodeURL.fileURLToPath(new URL(path, import.meta.url)), "utf8");
    NodeAssert.default.equal(
      await manifest("../src/provider_jobs/model-manifest.json"),
      await manifest("../../../apps/server/src/provider/model-manifest.json"),
      "copy apps/server/src/provider/model-manifest.json to rust/app/src/provider_jobs/",
    );
    // Runnable, without a home override: the instances the Rust catalog lists.
    instances.claudeAgent = {
      driver: "claudeAgent",
      config: {
        binaryPath: process.execPath,
        customModels: [
          "fixture-claude",
          { slug: "claude-haiku-4-5", name: "Renamed Haiku" },
          { slug: "fixture-named", name: "Fixture Named" },
        ],
      },
    };
    instances.codex = {
      driver: "codex",
      config: { binaryPath: process.execPath, customModels: ["fixture-codex"] },
    };
  }
  // Environment the editors scenario gives both servers, so only the fixtures can be found.
  const editorEnv = { set: {}, unset: [] };
  if (scenario === "editors") {
    const windows = process.platform === "win32";
    const bin = NodePath.join(base, "bin");
    const home = NodePath.join(base, "home");
    const local = NodePath.join(base, "local");
    const toolbox = windows
      ? NodePath.join(local, "JetBrains", "Toolbox", "scripts")
      : process.platform === "darwin"
        ? NodePath.join(home, "Library", "Application Support", "JetBrains", "Toolbox", "scripts")
        : NodePath.join(home, ".local", "share", "JetBrains", "Toolbox", "scripts");
    const install = async (dir, name, output) => {
      await NodeFSP.mkdir(dir, { recursive: true });
      // Zed only counts when `--version` starts with "Zed"; elsewhere nothing is run.
      const file = NodePath.join(dir, windows ? `${name}.cmd` : name);
      await NodeFSP.writeFile(
        file,
        windows ? "@echo off\r\n" : `#!/bin/sh\n${output ? `echo '${output}'` : ""}\n`,
      );
      await NodeFSP.chmod(file, 0o755);
    };
    await install(bin, "code");
    await install(bin, "zed", "Zed 0.200.0");
    // Toolbox keeps `webstorm` for one install and numbers the next install's `goland`.
    await install(toolbox, "webstorm");
    await install(toolbox, "goland1");
    if (process.platform === "darwin") await install(bin, "open");
    if (process.platform === "linux") {
      await install(bin, "xdg-open");
      await install(bin, "xdg-mime", "org.fixture.desktop");
    }
    const systemRoot = process.env.SystemRoot ?? process.env.SYSTEMROOT ?? String.raw`C:\Windows`;
    editorEnv.set = {
      PATH: windows ? [bin, systemRoot, NodePath.join(systemRoot, "System32")].join(";") : bin,
      HOME: home,
      LOCALAPPDATA: local,
      ProgramFiles: NodePath.join(base, "programs"),
      "ProgramFiles(x86)": NodePath.join(base, "programs-x86"),
      ProgramW6432: NodePath.join(base, "programs"),
      ...(process.platform === "linux" ? { DISPLAY: ":99" } : {}),
    };
    editorEnv.unset = [
      "XDG_DATA_HOME",
      "WAYLAND_DISPLAY",
      "WSL_DISTRO_NAME",
      "WSL_INTEROP",
      "SSH_CONNECTION",
      "SSH_TTY",
      "container",
      ...(process.platform === "linux" ? [] : ["DISPLAY"]),
    ];
  }
  if (scenario === "keybindings" || (scenario === "editors" && !native)) {
    if (!native) {
      // The Rust crate embeds Node's keybinding defaults, issue messages and editor definitions.
      NodeChildProcess.execFileSync(
        process.execPath,
        [
          NodeURL.fileURLToPath(new URL("../scripts/gen_config_defaults.mjs", import.meta.url)),
          "--check",
          NodeURL.fileURLToPath(new URL("../../../", import.meta.url)),
        ],
        { stdio: ["ignore", "ignore", "inherit"], timeout: 60_000, windowsHide: true },
      );
    }
    const entries = [
      { key: " mod+j ", command: "chat.new", when: "!terminalFocus && (a || b)" },
      { key: "mod+shift+b", command: "script.build.run" },
      { key: "a", command: "not.a.command" },
      { key: "a+b", command: "chat.new" },
      { key: "mod+k", command: "chat.find", when: "x &&" },
      { key: "\u{1F600}".repeat(33), command: "chat.find" },
      7,
    ];
    // Comments and a trailing comma are accepted. Node skips its startup default sync when the
    // file has issues, so it stays as written.
    await NodeFSP.writeFile(
      NodePath.join(userdata, "keybindings.json"),
      `// custom shortcuts\n${JSON.stringify(entries, null, 2).replace(/\n\]$/, ",\n]")}\n`,
    );
  }
  if (scenario === "pi") {
    const pi = NodePath.join(base, "pi sessions");
    const launch = NodePath.join(base, "pi launch");
    instances.pi = {
      driver: "pi",
      enabled: true,
      usageAccess: "allowed",
      config: { launchArgs: `--session-dir ${launch.replaceAll(" ", "\\ ")}` },
      environment: [{ name: "PI_CODING_AGENT_SESSION_DIR", value: pi, sensitive: false }],
    };
    for (const [index, path] of [launch, pi].entries()) {
      await NodeFSP.mkdir(path);
      await NodeFSP.writeFile(
        NodePath.join(path, "session.jsonl"),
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
    const fake = NodePath.join(base, `codex-fixture${executableSuffix}`);
    const source = NodeURL.fileURLToPath(new URL("./fixtures/usage_codex.rs", import.meta.url));
    NodeChildProcess.execFileSync("rustc", ["--edition", "2024", "-o", fake, source], {
      windowsHide: true,
      timeout: 15_000,
    });
    instances.codex.config.binaryPath = fake;
  }
  if (scenario === "claude-limits") {
    const fake = NodePath.join(base, `claude-fixture${executableSuffix}`);
    const source = NodeURL.fileURLToPath(new URL("./fixtures/usage_claude.rs", import.meta.url));
    NodeChildProcess.execFileSync("rustc", ["--edition", "2024", "-o", fake, source], {
      windowsHide: true,
      timeout: 15_000,
    });
    instances.claudeAgent.config.binaryPath = fake;
  }
  if (scenario === "antigravity-limits") {
    const fake = NodePath.join(base, `agy${executableSuffix}`);
    const source = NodeURL.fileURLToPath(
      new URL("./fixtures/usage_antigravity.rs", import.meta.url),
    );
    NodeChildProcess.execFileSync("rustc", ["--edition", "2024", "-o", fake, source], {
      windowsHide: true,
      timeout: 15_000,
    });
    instances.antigravity = {
      driver: "antigravity",
      enabled: true,
      usageAccess: "allowed",
      config: { binaryPath: fake },
      environment: [{ name: "GOOGLE_API_KEY", value: "should-be-stripped", sensitive: false }],
    };
    const profileKey = NodeCrypto.createHash("sha256").update("antigravity").digest("hex");
    const signIn = NodePath.join(
      userdata,
      "providers",
      "antigravity",
      profileKey,
      "antigravity-acp",
    );
    await NodeFSP.mkdir(signIn, { recursive: true });
    await NodeFSP.writeFile(NodePath.join(signIn, "antigravity-oauth-token"), "fixture-token");
  }
  if (scenario === "cursor-limits" || scenario === "opencode-limits") {
    const cursor = scenario === "cursor-limits";
    const credential = cursor ? "Bearer fixture-token" : "Basic b3BlbmNvZGU6Zml4dHVyZQ==";
    const reset = Date.parse("2033-05-18T03:33:20Z");
    const meter = { percent: 23, limited: false, resetsAt: reset };
    const quotas = new Map([
      [
        "/aiserver.v1.DashboardService/GetCurrentPeriodUsage",
        {
          billingCycleStart: "2033-04-18T03:33:20Z",
          billingCycleEnd: "2033-05-18T03:33:20Z",
          planUsage: { totalPercentUsed: 10, apiPercentUsed: 15 },
        },
      ],
      ["/v1/me", { apiKeyName: "fixture", createdAt: "2033-04-18T03:33:20Z" }],
      ["/v1/models", { items: [{ id: "grok", displayName: "Grok" }] }],
      ["/api/info", { version: "2.0.18", pid: 4242, urls: [], paths: { tmp: "/tmp/opencode" } }],
      [
        "/api/experimental/usage/limits",
        {
          location: { directory: "/remote" },
          data: {
            workspace: {
              id: "fixture",
              name: "Remote Workspace",
              usageURL: "https://opencode.ai/console/fixture",
            },
            go: { rolling: meter, weekly: { ...meter, percent: 70 }, monthly: meter },
            budgets: [],
          },
        },
      ],
      ["/api/provider", { data: [{ id: "opencode", integrationID: "opencode" }] }],
    ]);
    quotaServer = NodeHttp.createServer((request, response) => {
      request.resume();
      const quota = quotas.get(new URL(request.url, "http://127.0.0.1").pathname);
      const authorized = credential === request.headers.authorization;
      response.writeHead(!authorized ? 401 : quota === undefined ? 404 : 200, {
        "content-type": "application/json",
      });
      response.end(JSON.stringify(authorized ? (quota ?? {}) : {}));
    }).listen(0, "127.0.0.1");
    await NodeEvents.once(quotaServer, "listening");
    const endpoint = `http://127.0.0.1:${quotaServer.address().port}`;
    if (cursor) {
      quotaEnvironment = { CURSOR_BACKEND_URL: endpoint };
      instances.cursor = {
        driver: "cursor",
        enabled: true,
        usageAccess: "allowed",
        config: { apiEndpoint: endpoint },
        environment: [
          { name: "CURSOR_AUTH_TOKEN", value: "fixture-token", sensitive: false },
          { name: "CURSOR_API_KEY", value: "fixture-token", sensitive: false },
        ],
      };
    } else {
      instances.opencode = {
        driver: "opencode",
        enabled: true,
        usageAccess: "allowed",
        config: { serverUrl: endpoint, serverPassword: "fixture" },
      };
    }
  }
  if (kiroScenario) {
    // One fake kiro-cli per instance: a copy of the fixture beside the table of answers it reads.
    const fixture = NodePath.join(base, `status-kiro-fixture${executableSuffix}`);
    const source = NodeURL.fileURLToPath(new URL("./fixtures/status_kiro.rs", import.meta.url));
    NodeChildProcess.execFileSync("rustc", ["--edition", "2024", "-o", fixture, source], {
      windowsHide: true,
      timeout: 30_000,
    });
    const table = (...lines) => lines.map((line) => `${line}${NL}`).join("");
    const line = (key, ...fields) => [key, ...fields].join(TAB);
    const json = (value) => JSON.stringify(value);
    const version = line("--version", 0, "kiro-cli 1.25.3\\n");
    const initialize = line(
      "initialize",
      json({ protocolVersion: 1, agentCapabilities: { loadSession: true }, authMethods: [] }),
    );
    const template = (options) =>
      line(
        "template",
        json({
          configOptions: [
            { id: "mode", type: "select", currentValue: "kiro_default", options },
            { id: "autopilot", type: "boolean", currentValue: true },
          ],
        }),
      );
    const answers = {
      // Signed in with an account: the model list and the agent picker come with it. An
      // Identity Center login follows the JSON with a plain-text profile.
      kiro: table(
        version,
        line(
          "whoami",
          0,
          `${json({ accountType: "BuilderId", email: "fixture@example.test" })}\\nProfile:\\n  name: fixture`,
        ),
        line(
          "models",
          0,
          json({
            models: [
              { model_id: "auto", model_name: "Auto" },
              { model_id: "claude-opus-5.5", model_name: "Claude Opus 5.5" },
              { model_id: "mystery" },
            ],
            default_model: "auto",
          }),
        ),
        initialize,
        template([
          { value: "kiro_default", name: "Default", description: "The default agent" },
          { value: "planner", name: " Planner ", description: null },
          { value: " ", name: "blank" },
        ]),
      ),
      // An API key, a failed model list and a single agent: the built-in model, no picker.
      kiroApiKey: table(
        version,
        line("whoami", 0, json({ accountType: "ApiKey" })),
        line("models", 1, "error"),
        initialize,
        template([{ value: "kiro_default", name: "Default" }]),
      ),
      // A model list whose default is not listed, and an agent that exits at once.
      kiroNoAgents: table(
        version,
        line("whoami", 0, json({ email: null })),
        line("models", 0, json({ models: [{ model_id: "kimi-k3" }], default_model: "hidden" })),
        line("initialize", "EXIT"),
      ),
      kiroSignedOut: table(version, line("whoami", 1, json({ account: null }))),
      kiroUnknown: table(version, line("whoami", 3, "boom")),
      kiroBroken: table(line("--version", 2, "kiro-cli 1.25.3")),
    };
    await NodeFSP.mkdir(NodePath.join(base, "status"));
    for (const [name, answer] of Object.entries(answers)) {
      const binaryPath = NodePath.join(base, "status", `${name}${executableSuffix}`);
      await NodeFSP.copyFile(fixture, binaryPath);
      await NodeFSP.writeFile(NodePath.join(base, "status", `${name}.txt`), answer);
      instances[name] = { driver: "kiro", enabled: true, config: { binaryPath } };
    }
    instances.kiro.config.customModels = [{ slug: "mystery", name: "Renamed" }, "fixture-kiro"];
    instances.kiroApiKey.config.customModels = ["fixture-kiro"];
    Object.assign(instances, {
      kiroMissing: {
        driver: "kiro",
        enabled: true,
        config: { binaryPath: NodePath.join(base, "status", `absent-kiro${executableSuffix}`) },
      },
      kiroDisabled: { driver: "kiro", enabled: false },
      // Kiro is off unless enabled.
      kiroDefaultOff: { driver: "kiro" },
    });
    editorEnv.unset.push("KIRO_API_KEY");
    const emptyBin = NodePath.join(base, "empty-bin");
    await NodeFSP.mkdir(emptyBin);
    const systemRoot = process.env.SystemRoot ?? process.env.SYSTEMROOT;
    editorEnv.set.PATH = [
      emptyBin,
      ...(systemRoot ? [systemRoot, NodePath.join(systemRoot, "System32")] : []),
    ].join(NodePath.delimiter);
  }
  if (fxScenario) {
    // One fake fx per instance: a copy of the fixture beside the table of answers it reads.
    const fixture = NodePath.join(base, `status-fx-fixture${executableSuffix}`);
    const source = NodeURL.fileURLToPath(new URL("./fixtures/status_fx.rs", import.meta.url));
    NodeChildProcess.execFileSync("rustc", ["--edition", "2024", "-o", fixture, source], {
      windowsHide: true,
      timeout: 30_000,
    });
    const table = (...lines) => lines.map((line) => `${line}${NL}`).join("");
    const line = (key, ...fields) => [key, ...fields].join(TAB);
    const json = (value) => JSON.stringify(value);
    const version = line("--version", 0, "fx 0.0.18\\n");
    // `fx status --json`: the default backend (`-`, no FX_PROVIDER) and each backend's own.
    const status = (backend, value) => line("status", backend, 0, json(value));
    const models = (backend, ...ids) => line("models", backend, 0, json({ ids }));
    const allModes = [{ id: "ask" }, { id: "auto" }, { id: "full-access" }];
    const answers = {
      // Every backend that is signed in lists its models; a signed-out one says how to sign in,
      // and an endpoint from fx's profile settings tells what it lacks.
      fx: table(
        version,
        status("-", {
          auth: "oauth",
          model: "gpt-fixture",
          model_source: "Codex subscription",
          modes: allModes,
        }),
        status("gateway", { auth: "oauth" }),
        models("gateway", "openai/gpt-x", "openai/gpt-x", "anthropic/claude-y", " "),
        status("codex", { auth: "chatgpt" }),
        models("codex", "gpt-fixture", "gpt-other"),
        status("grok", { auth: "missing" }),
        status("local", { auth: "missing", auth_help: "Set LOCAL_KEY." }),
      ),
      // The default backend is signed out, and one that lists nothing is not an error.
      fxDefaultSignedOut: table(
        version,
        status("-", { auth: "oauth", model: "grok-x", model_source: "Grok subscription" }),
        status("gateway", { auth: "oauth" }),
        models("gateway", "openai/gpt-x"),
        status("codex", { auth: "chatgpt" }),
        models("codex"),
        status("grok", { auth: "missing" }),
        status("local", { auth: "oauth" }),
        models("local", "qwen"),
      ),
      // A backend whose models fx failed to list leaves the list incomplete.
      fxListingFailed: table(
        version,
        status("-", { auth: "oauth", model: "m" }),
        status("gateway", { auth: "oauth" }),
        line("models", "gateway", 1, "boom"),
        status("codex", { auth: "chatgpt" }),
        models("codex", "gpt-fixture"),
        status("grok", { auth: "missing" }),
        status("local", { auth: "missing" }),
      ),
      // The machine says it is signed out, but a backend has its own credential.
      fxBackendSignedIn: table(
        line("--version", 0, "fx dev build"),
        status("-", { auth: "missing", modes: [{ id: "ask" }, { id: "code" }] }),
        status("gateway", { auth: "missing" }),
        status("codex", { auth: "chatgpt" }),
        models("codex", "gpt-fixture"),
        status("grok", { auth: "missing" }),
        status("local", { auth: "missing" }),
      ),
      fxSignedOut: table(
        version,
        status("-", { auth: "missing" }),
        status("gateway", { auth: "missing" }),
        status("codex", { auth: "missing" }),
        status("grok", { auth: "missing" }),
        status("local", { auth: "missing" }),
      ),
      // Nothing it prints is fx's status.
      fxUnknown: table(
        version,
        line("status", "-", 0, "not json"),
        status("gateway", { auth: 3 }),
        line("status", "codex", 1, "boom"),
      ),
      fxBroken: table(line("--version", 2, "fx 0.0.18")),
    };
    await NodeFSP.mkdir(NodePath.join(base, "status"));
    for (const [name, answer] of Object.entries(answers)) {
      const binaryPath = NodePath.join(base, "status", `${name}${executableSuffix}`);
      await NodeFSP.copyFile(fixture, binaryPath);
      await NodeFSP.writeFile(NodePath.join(base, "status", `${name}.txt`), answer);
      instances[name] = { driver: "fx", enabled: true, config: { binaryPath } };
    }
    instances.fx.config.customModels = [
      { slug: "gateway:openai/gpt-x", name: "Renamed" },
      "fixture-fx",
    ];
    Object.assign(instances, {
      fxMissing: {
        driver: "fx",
        enabled: true,
        config: { binaryPath: NodePath.join(base, "status", `absent-fx${executableSuffix}`) },
      },
      fxDisabled: { driver: "fx", enabled: false },
      // fx is off unless enabled.
      fxDefaultOff: { driver: "fx" },
    });
    // fx's profile settings name the configured endpoints; the built-in names are reserved.
    const home = NodePath.join(base, "home");
    await NodeFSP.mkdir(NodePath.join(home, ".fx"), { recursive: true });
    await NodeFSP.writeFile(
      NodePath.join(home, ".fx", "settings.json"),
      json({ providers: { local: {}, Gateway: {}, "1bad": {}, "bad id": {} } }),
    );
    editorEnv.set.HOME = home;
    editorEnv.unset.push("FX_HOME");
    const emptyBin = NodePath.join(base, "empty-bin");
    await NodeFSP.mkdir(emptyBin);
    const systemRoot = process.env.SystemRoot ?? process.env.SYSTEMROOT;
    editorEnv.set.PATH = [
      emptyBin,
      ...(systemRoot ? [systemRoot, NodePath.join(systemRoot, "System32")] : []),
    ].join(NodePath.delimiter);
  }
  if (antigravityScenario) {
    // The probe never runs agy, so each fake is an empty executable file: the agy CLI named by a
    // custom path, another program, and the managed install's recorded release.
    const fake = async (file, bytes = "") => {
      await NodeFSP.mkdir(NodePath.dirname(file), { recursive: true });
      await NodeFSP.writeFile(file, bytes, { mode: 0o755 });
    };
    const agy = NodePath.join(base, "status", `agy${executableSuffix}`);
    const other = NodePath.join(base, "status", `other${executableSuffix}`);
    await fake(agy);
    await fake(other);
    const managed = NodePath.join(
      base,
      "tools",
      "antigravity-acp",
      `${process.platform}-${process.arch}`,
    );
    const release = "a".repeat(64);
    const cli = process.platform === "win32" ? "agy.exe" : "antigravity";
    await fake(NodePath.join(managed, "versions", release, cli), "bin");
    await NodeFSP.writeFile(
      NodePath.join(managed, "versions", release, ".install-complete.json"),
      JSON.stringify({
        releaseId: release,
        version: "1.5.22",
        executable: { name: cli, bytes: 3 },
      }),
    );
    await NodeFSP.writeFile(
      NodePath.join(managed, "active.json"),
      JSON.stringify({ releaseId: release }),
    );
    const enabled = (config) => ({ driver: "antigravity", enabled: true, config });
    Object.assign(instances, {
      antigravity: enabled({ binaryPath: agy }),
      // Without a custom path, the managed install, which names its version.
      agManaged: enabled({}),
      agBusiness: enabled({
        binaryPath: agy,
        authMethod: "oauth-business",
        gcpProject: "fixture-project",
        gcpLocation: "us-central1",
      }),
      // Gemini Enterprise without its project is a settings error.
      agNoProject: enabled({ binaryPath: agy, authMethod: "oauth-business" }),
      agNotCli: enabled({ binaryPath: other }),
      agMissing: enabled({
        binaryPath: NodePath.join(base, "status", `absent${executableSuffix}`),
      }),
      agDisabled: { driver: "antigravity", enabled: false },
      // Antigravity is off unless enabled.
      agDefaultOff: { driver: "antigravity" },
    });
    const emptyBin = NodePath.join(base, "empty-bin");
    await NodeFSP.mkdir(emptyBin);
    const systemRoot = process.env.SystemRoot ?? process.env.SYSTEMROOT;
    editorEnv.set.PATH = [
      emptyBin,
      ...(systemRoot ? [systemRoot, NodePath.join(systemRoot, "System32")] : []),
    ].join(NodePath.delimiter);
  }
  if (statusScenario && !kiroScenario && !fxScenario && !antigravityScenario) {
    // One fake codex per instance: a copy of the fixture beside the table of answers it reads.
    const fixture = NodePath.join(base, `status-fixture${executableSuffix}`);
    const source = NodeURL.fileURLToPath(new URL("./fixtures/status_codex.rs", import.meta.url));
    NodeChildProcess.execFileSync("rustc", ["--edition", "2024", "-o", fixture, source], {
      windowsHide: true,
      timeout: 30_000,
    });
    const table = (...lines) =>
      lines
        .map(
          (line) => `${line}
`,
        )
        .join("");
    const initialize = `initialize	${JSON.stringify({
      codexHome: "/fixture",
      platformFamily: "unix",
      platformOs: "linux",
      userAgent: "codex-cli/0.150.0",
    })}`;
    const account = (response) => `account/read	${JSON.stringify(response)}`;
    const config = (value) => `config/read	${JSON.stringify({ config: value, origins: {} })}`;
    const model = (slug, extra) => ({
      id: slug,
      model: slug,
      displayName: slug,
      description: "",
      hidden: false,
      isDefault: false,
      supportedReasoningEfforts: ["low", "medium", "xhigh"].map((reasoningEffort) => ({
        reasoningEffort,
        description: "",
      })),
      defaultReasoningEffort: "xhigh",
      ...extra,
    });
    const models = `model/list	${JSON.stringify({
      data: [
        model("gpt-5.6-terra", { isDefault: true }),
        model("gpt-5.6-sol", {
          serviceTiers: [
            { id: "priority", name: "Fast", description: "Faster" },
            { id: "ultrafast", name: "Ultrafast", description: "" },
          ],
          defaultServiceTier: "priority",
          availableAccessPrograms: { cyber: ["daybreakBlue", "daybreakRed"] },
        }),
        model("openai.gpt-6-astra", { additionalSpeedTiers: ["fast"] }),
      ],
      nextCursor: null,
    })}`;
    // No skills entry is for the servers' own directory, so every entry's skills are listed.
    const skills = `skills/list	${JSON.stringify({
      data: [
        {
          cwd: "/elsewhere",
          errors: [],
          skills: [
            {
              name: "fixture-skill",
              path: "/elsewhere/fixture-skill",
              enabled: true,
              description: "A fixture skill",
              scope: "repo",
              interface: { displayName: "Fixture Skill", shortDescription: "Short" },
            },
          ],
        },
      ],
    })}`;
    const answers = {
      codex: table(
        initialize,
        account({
          requiresOpenaiAuth: true,
          account: { type: "chatgpt", planType: "plus", email: "fixture@example.test" },
        }),
        config({ service_tier: "fast", daybreak: true }),
        models,
        skills,
        // The plan the usage read reports wins over the login's, and the account id is trimmed.
        `account/rateLimits/read	${JSON.stringify({
          accountId: " fixture-account ",
          rateLimits: {
            limitId: "codex",
            planType: "pro",
            primary: { usedPercent: 25, resetsAt: 2000000000 },
            secondary: { usedPercent: 50, windowDurationMins: 10080 },
          },
        })}`,
      ),
      codexApiKey: table(
        initialize,
        account({ requiresOpenaiAuth: false, account: { type: "apiKey" } }),
        config({
          model_provider: "custom",
          model_providers: { custom: { base_url: "https://llm.example.test:8443/v1" } },
          features: { api_key_cyber_access_programs: false },
        }),
        models,
      ),
      codexNoLogin: table(initialize, account({ requiresOpenaiAuth: false, account: null })),
      codexSignedOut: table(initialize, account({ requiresOpenaiAuth: true, account: null })),
      codexFailing: table(
        initialize,
        "account/read	ERROR	fixture failure",
        "--version	codex-cli 0.149.1",
      ),
    };
    await NodeFSP.mkdir(NodePath.join(base, "status"));
    if (endpointScenario) for (const name of Object.keys(answers)) delete answers[name];
    for (const [name, answer] of Object.entries(answers)) {
      const binaryPath = NodePath.join(base, "status", `${name}${executableSuffix}`);
      await NodeFSP.copyFile(fixture, binaryPath);
      await NodeFSP.writeFile(NodePath.join(base, "status", `${name}.txt`), answer);
      instances[name] = { driver: "codex", config: { binaryPath } };
    }
    // A custom name renames a built-in model; another custom slug follows Codex's models.
    instances.codex.config.customModels = [
      { slug: "gpt-5.6-sol", name: "Sol Renamed" },
      "fixture-custom",
    ];
    if (instances.codexFailing) instances.codexFailing.config.customModels = ["fixture-custom"];
    Object.assign(instances, {
      codexMissing: {
        driver: "codex",
        config: { binaryPath: NodePath.join(base, "status", `absent${executableSuffix}`) },
      },
      // Without a binary path Codex is `codex`, which no directory of the PATH below has.
      codexNoPath: { driver: "codex" },
      codexDisabled: { driver: "codex", enabled: false },
    });
    // One fake claude per instance, the same way: `--version` and the answer to `initialize`.
    const claudeFixture = NodePath.join(base, `status-claude-fixture${executableSuffix}`);
    NodeChildProcess.execFileSync(
      "rustc",
      [
        "--edition",
        "2024",
        "-o",
        claudeFixture,
        NodeURL.fileURLToPath(new URL("./fixtures/status_claude.rs", import.meta.url)),
      ],
      { windowsHide: true, timeout: 30_000 },
    );
    const claudeAnswer = (version, account) =>
      table(
        ...(version ? [`--version${TAB}${version}`] : []),
        `initialize${TAB}${JSON.stringify({
          // Claude Code's own `compact` is merged into Appz Studio's.
          commands: [
            { name: "init", description: "Set up CLAUDE.md", argumentHint: "" },
            { name: "review", description: " Review a pull request ", argumentHint: "[pr]" },
            { name: "Compact", description: "", argumentHint: "[focus]" },
            { name: "REVIEW", description: "later", argumentHint: "later" },
          ],
          models: [],
          account,
          output_style: "default",
          available_output_styles: [],
        })}`,
      );
    const claudeAnswers = {
      claudeAgent: claudeAnswer("2.1.300 (Claude Code)", {
        email: "fixture@example.test",
        subscriptionType: "max",
        tokenSource: "claudeai",
        apiKeySource: "none",
      }),
      claudeApiKey: claudeAnswer("v2.1.150", {
        tokenSource: "none",
        apiKeySource: "ANTHROPIC_API_KEY",
      }),
      claudeSignedOut: claudeAnswer("2.1.400 (Claude Code)", {
        tokenSource: "none",
        apiKeySource: "none",
      }),
      claudeBedrock: claudeAnswer("2.1.400", { apiProvider: "bedrock", email: "aws@example.test" }),
      claudeFailing: table(`--version${TAB}2.1.400`, `initialize${TAB}ERROR${TAB}fixture failure`),
      claudeExits: table(`--version${TAB}2.1.400`, `initialize${TAB}EXIT`),
      // Without a --version line the fixture exits 1.
      claudeBroken: claudeAnswer(undefined, { tokenSource: "claudeai" }),
    };
    for (const [name, answer] of Object.entries(claudeAnswers)) {
      const binaryPath = NodePath.join(base, "status", `${name}${executableSuffix}`);
      await NodeFSP.copyFile(claudeFixture, binaryPath);
      await NodeFSP.writeFile(NodePath.join(base, "status", `${name}.txt`), answer);
      instances[name] = { driver: "claudeAgent", config: { binaryPath } };
    }
    // A custom name renames a built-in model; one Claude Code is too old for becomes a custom row.
    instances.claudeAgent.config.customModels = [
      { slug: "claude-haiku-4-5", name: "Renamed Haiku" },
      "fixture-claude",
    ];
    instances.claudeApiKey.config.customModels = [{ slug: "claude-opus-5-5", name: "Pinned Opus" }];
    Object.assign(instances, {
      claudeMissing: {
        driver: "claudeAgent",
        config: { binaryPath: NodePath.join(base, "status", `absent-claude${executableSuffix}`) },
      },
      claudeDisabled: { driver: "claudeAgent", enabled: false },
    });
    // Claude's home: a signed-out instance names it, and its settings can name a proxy.
    const claudeConfig = NodePath.join(base, "claude-config");
    await NodeFSP.mkdir(claudeConfig);
    editorEnv.set.CLAUDE_CONFIG_DIR = claudeConfig;
    editorEnv.unset.push("ANTHROPIC_BASE_URL");
    if (endpointScenario) {
      await NodeFSP.writeFile(
        NodePath.join(claudeConfig, "settings.json"),
        `{${NL}  // route through a proxy${NL}  "env": { "ANTHROPIC_BASE_URL": "https://llm.example.test:8443/v1", },${NL}}${NL}`,
      );
    }
    const emptyBin = NodePath.join(base, "empty-bin");
    await NodeFSP.mkdir(emptyBin);
    const systemRoot = process.env.SystemRoot ?? process.env.SYSTEMROOT;
    editorEnv.set.PATH = [
      emptyBin,
      ...(systemRoot ? [systemRoot, NodePath.join(systemRoot, "System32")] : []),
    ].join(NodePath.delimiter);
  }
  if (scenario === "muse") {
    const home = NodePath.join(base, "muse home");
    const source = NodeURL.fileURLToPath(new URL("./fixtures/usage_muse.rs", import.meta.url));
    NodeChildProcess.execFileSync("rustc", ["--edition", "2024", "-o", museBinary, source], {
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
    const otherHome = NodePath.join(base, "other muse home");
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
      const path = NodePath.join(home, "sessions", dir);
      await NodeFSP.mkdir(path, { recursive: true });
      await NodeFSP.writeFile(
        NodePath.join(path, "session.jsonl"),
        rows.map((row) => JSON.stringify(row)).join("\n") + "\n",
      );
      await NodeFSP.writeFile(
        NodePath.join(path, "unrelated.jsonl"),
        JSON.stringify(entry("unrelated", "unrelated", event, 1)) + "\n",
      );
    }
    const other = NodePath.join(otherHome, "sessions");
    await NodeFSP.mkdir(other, { recursive: true });
    await NodeFSP.writeFile(
      NodePath.join(other, "session.jsonl"),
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
  await NodeFSP.writeFile(
    NodePath.join(userdata, "settings.json"),
    JSON.stringify({ providerInstances: instances }),
  );
  await NodeFSP.writeFile(
    NodePath.join(userdata, "usage-model-rates.json"),
    JSON.stringify({
      // Keep the fixture offline even if startup outlasts the rate-refresh floor.
      fetchedAtMs: Date.now() + 3_600_000,
      document: {
        [model]: {
          input_cost_per_token: 0.01,
          output_cost_per_token: 0.02,
          ...(scenario === "fast-pricing"
            ? {
                input_cost_per_token_above_1k_tokens: 0.03,
                output_cost_per_token_above_1k_tokens: 0.04,
                provider_specific_entry: { fast: 2 },
              }
            : {}),
        },
      },
    }),
  );
  await NodeFSP.writeFile(
    NodePath.join(claude, "first.jsonl"),
    [1, 2]
      .map((input) =>
        JSON.stringify({
          type: "assistant",
          sessionId: "claude-session",
          timestamp: date("01:15:00"),
          requestId: "request-1",
          message: {
            id: "message-1",
            model,
            usage: {
              input_tokens: scenario === "fast-pricing" ? 1500 : input,
              output_tokens: 3,
              ...(scenario === "fast-pricing" ? { speed: "fast" } : {}),
            },
          },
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
  await NodeFSP.writeFile(
    NodePath.join(codex, "rollout.jsonl"),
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
    ...quotaEnvironment,
    T3CODE_DEV_AUTH_TOKEN: credential,
    T3CODE_HOST_ID: "usage-parity-host",
    T3CODE_TELEMETRY_ENABLED: "false",
    RUST_ANYTHING_FALLBACK_LOG: fallback,
    NODE_DISABLE_COMPILE_CACHE: "1",
    // Both servers write their trace file within a tenth of a second.
    T3CODE_TRACE_BATCH_WINDOW_MS: "100",
  };
  for (const key of Object.keys(env)) {
    if (key.startsWith("T3CODE_RUST_")) delete env[key];
    // Windows spells PATH any way; a copy of its environment keeps every spelling.
    if (/^path$/i.test(key) && editorEnv.set.PATH) delete env[key];
  }
  for (const key of editorEnv.unset) delete env[key];
  Object.assign(env, editorEnv.set);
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
  child = NodeChildProcess.spawn(
    native ?? process.execPath,
    native ? flags : [original, ...flags],
    {
      env,
      cwd: NodeURL.fileURLToPath(new URL("../../../", import.meta.url)),
      stdio: ["ignore", "pipe", "pipe"],
      windowsHide: true,
    },
  );
  let stderr = "";
  child.stdout.setEncoding("utf8").on("data", (data) => {
    stderr = (stderr + data).slice(-3000);
  });
  child.stderr.setEncoding("utf8").on("data", (data) => {
    stderr = (stderr + data).slice(-3000);
  });
  const deadline = Date.now() + (native ? 70_000 : 150_000);
  while (true) {
    const response = await fetch(`${origin}/.well-known/t3/environment`, {
      signal: AbortSignal.timeout(1_000),
    }).catch(() => null);
    await response?.body?.cancel();
    if (response?.ok) break;
    NodeAssert.default(
      child.exitCode === null && child.signalCode === null && Date.now() < deadline,
      stderr || `server did not start (code ${child.exitCode}, signal ${child.signalCode})`,
    );
    await NodeTimersPromises.setTimeout(100);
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
    const paired = NodeChildProcess.execFileSync(native, pair, {
      encoding: "utf8",
      env,
      windowsHide: true,
      timeout: 15_000,
    });
    credential = /^Token: (.+)$/m.exec(paired)?.[1];
    NodeAssert.default.ok(credential);
  }
  const session = await fetch(`${origin}/api/auth/browser-session`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ credential }),
  });
  NodeAssert.default.equal(session.status, 200);
  const cookie = session.headers.getSetCookie()[0].split(";", 1)[0];
  await session.body.cancel();
  if (!native && scenario === "scope") {
    const response = await fetch(`${origin}/api/auth/session`, { headers: { cookie } });
    const { sessionId } = await response.json();
    NodeAssert.default.ok(sessionId);
    const db = new NodeSqlite.DatabaseSync(NodePath.join(userdata, "statev2.sqlite"));
    try {
      const updated = db
        .prepare("UPDATE auth_sessions SET scopes = ? WHERE session_id = ?")
        .run(JSON.stringify(["orchestration:read"]), sessionId);
      NodeAssert.default.equal(updated.changes, 1);
    } finally {
      db.close();
    }
  }
  const ticketResponse = await fetch(`${origin}/api/auth/websocket-ticket/rpc`, {
    method: "POST",
    headers: { cookie },
  });
  NodeAssert.default.equal(ticketResponse.status, 200);
  const { ticket } = await ticketResponse.json();
  socket = new WebSocket(
    `ws://127.0.0.1:${port}/ws?orchestrationProtocol=2&wsTicket=${encodeURIComponent(ticket)}`,
  );
  await NodeEvents.once(socket, "open", { signal: AbortSignal.timeout(5_000) });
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
    const replies = NodeEvents.on(socket, "message", { signal: AbortSignal.timeout(25_000) });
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
    NodeAssert.default.equal(config._tag, "Success");
    NodeAssert.default.ok(config.value.settings.providerInstances.claudeAgent);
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
    NodeAssert.default.equal(grant._tag, "Success", JSON.stringify(grant));
    NodeAssert.default.equal(grant.value.providerInstances.claudeAgent.usageAccess, "allowed");
    const stored = JSON.parse(
      await NodeFSP.readFile(NodePath.join(userdata, "settings.json"), "utf8"),
    );
    NodeAssert.default.equal(
      stored.providerInstances.claudeAgent.config.homePath,
      NodePath.resolve(claude, ".."),
    );
  }
  let exit;
  if (scenario === "muse") {
    const cold = await rpc("server.getUsageSummary", { ...payload, awaitRefresh: false });
    NodeAssert.default.equal(cold._tag, "Success", JSON.stringify(cold));
    const source = cold.value.sources.find((source) => source.fingerprint.provider === "muse");
    NodeAssert.default.ok(
      source?.refreshing || source?.scannedFiles === 2,
      JSON.stringify(cold.value.sources),
    );
  }
  if (scenario === "retained-transcript") {
    const before = await rpc("server.getUsageSummary", payload);
    NodeAssert.default.equal(before._tag, "Success");
    NodeAssert.default.ok(before.value.buckets.some((bucket) => bucket.provider === "codex"));
    await NodeFSP.unlink(NodePath.join(codex, "rollout.jsonl"));
    await NodeFSP.rmdir(codex);
    exit = await rpc("server.getUsageSummary", payload);
    NodeAssert.default.equal(exit._tag, "Success");
    NodeAssert.default.deepEqual(
      exit.value.buckets.filter((bucket) => bucket.provider === "codex"),
      before.value.buckets.filter((bucket) => bucket.provider === "codex"),
    );
  } else if (scenario === "claude-limits") {
    if (!native) await rpc("server.refreshProviders", { instanceId: "claudeAgent" });
    const refresh = await rpc("server.refreshProviders", {
      limitsOnly: true,
      instanceId: "claudeAgent",
    });
    NodeAssert.default.deepEqual(refresh, { _tag: "Success", value: { providers: [] } });
    const config = await rpc("server.getConfig", {});
    NodeAssert.default.equal(config._tag, "Success");
    const claude = config.value.providers.find((provider) => provider.instanceId === "claudeAgent");
    NodeAssert.default.equal(claude?.auth.status, "authenticated");
    const { checkedAt, windows } = claude.usageLimits;
    NodeAssert.default.ok(Number.isFinite(Date.parse(checkedAt)));
    NodeAssert.default.deepEqual(
      windows.map((window) => window.id),
      ["five_hour", "seven_day"],
    );
    exit = { _tag: "Success", value: { status: claude.auth.status, windows } };
  } else if (scenario === "cursor-limits" || scenario === "opencode-limits") {
    const instanceId = scenario === "cursor-limits" ? "cursor" : "opencode";
    if (!native) await rpc("server.refreshProviders", { instanceId });
    const refresh = await rpc("server.refreshProviders", { limitsOnly: true, instanceId });
    NodeAssert.default.equal(refresh._tag, "Success");
    const config = await rpc("server.getConfig", {});
    NodeAssert.default.equal(config._tag, "Success");
    const provider = config.value.providers.find((entry) => entry.instanceId === instanceId);
    const { checkedAt, ...limits } = provider?.usageLimits ?? {};
    NodeAssert.default.ok(Number.isFinite(Date.parse(checkedAt)), JSON.stringify(provider));
    NodeAssert.default.ok(limits.windows?.length > 0, JSON.stringify(limits));
    exit = { _tag: "Success", value: limits };
  } else if (scenario === "antigravity-limits") {
    if (!native) await rpc("server.refreshProviders", { instanceId: "antigravity" });
    const refresh = await rpc("server.refreshProviders", {
      limitsOnly: true,
      instanceId: "antigravity",
    });
    NodeAssert.default.deepEqual(refresh, { _tag: "Success", value: { providers: [] } });
    const config = await rpc("server.getConfig", {});
    NodeAssert.default.equal(config._tag, "Success");
    const provider = config.value.providers.find(
      (provider) => provider.instanceId === "antigravity",
    );
    NodeAssert.default.ok(provider?.usageLimits, JSON.stringify(provider));
    const { checkedAt, ...limits } = provider.usageLimits;
    NodeAssert.default.ok(Number.isFinite(Date.parse(checkedAt)));
    NodeAssert.default.deepEqual(
      limits.windows.map((window) => window.id),
      ["5-hour", "week"],
    );
    exit = { _tag: "Success", value: limits };
  } else if (scenario === "limits") {
    if (!native) await rpc("server.refreshProviders", { instanceId: "codex" });
    const refresh = await rpc("server.refreshProviders", { limitsOnly: true, instanceId: "codex" });
    NodeAssert.default.deepEqual(refresh, { _tag: "Success", value: { providers: [] } });
    const config = await rpc("server.getConfig", {});
    NodeAssert.default.equal(config._tag, "Success");
    const codex = config.value.providers.find((provider) => provider.instanceId === "codex");
    NodeAssert.default.ok(codex?.usageLimits, JSON.stringify(codex));
    const { checkedAt, ...limits } = codex.usageLimits;
    NodeAssert.default.ok(Number.isFinite(Date.parse(checkedAt)));
    exit = { _tag: "Success", value: { status: codex.auth.status, limits } };
  } else if (scenario === "keybindings") {
    const config = await rpc("server.getConfig", {});
    NodeAssert.default.equal(config._tag, "Success", JSON.stringify(config));
    const { keybindings, issues } = config.value;
    NodeAssert.default.ok(keybindings.some((rule) => rule.command === "script.build.run"));
    NodeAssert.default.equal(issues.length, 5, JSON.stringify(issues));
    exit = { _tag: "Success", value: { keybindings, issues } };
  } else if (scenario === "editors") {
    const config = await rpc("server.getConfig", {});
    NodeAssert.default.equal(config._tag, "Success", JSON.stringify(config));
    const { availableEditors, shellRevealInFileManager, shellRevealInFileManagerKind } =
      config.value;
    for (const editor of ["vscode", "zed", "webstorm", "goland", "file-manager"]) {
      NodeAssert.default.ok(availableEditors.includes(editor), JSON.stringify(availableEditors));
    }
    NodeAssert.default.equal(shellRevealInFileManager, true);
    // Node puts the reveal fields right after the editors; Rust must keep that order.
    const order = Object.keys(config.value).filter((key) =>
      /^(availableEditors|shellReveal)/.test(key),
    );
    exit = {
      _tag: "Success",
      value: { availableEditors, shellRevealInFileManager, shellRevealInFileManagerKind, order },
    };
  } else if (statusScenario) {
    // A subscriber learns of a finished probe from a `providerStatuses` event.
    const events = [];
    socket.addEventListener("message", (message) => {
      const frame = JSON.parse(message.data);
      if (frame._tag !== "Chunk" || frame.requestId !== "config-stream") return;
      events.push(...frame.values);
      socket.send(JSON.stringify({ _tag: "Ack", requestId: "config-stream" }));
    });
    socket.send(
      JSON.stringify({
        _tag: "Request",
        id: "config-stream",
        tag: "subscribeServerConfig",
        payload: {},
        headers: [],
      }),
    );
    // The subscription is live once it has sent its snapshot.
    for (const end = Date.now() + 15_000; !events.some((event) => event.type === "snapshot");) {
      NodeAssert.default.ok(Date.now() < end, "no config snapshot");
      await NodeTimersPromises.setTimeout(50);
    }
    // Both servers probe their instances in the background. A refresh waits for every probe.
    const refreshed = await rpc("server.refreshProviders", {});
    NodeAssert.default.equal(refreshed._tag, "Success", JSON.stringify(refreshed));
    const config = await rpc("server.getConfig", {});
    NodeAssert.default.equal(config._tag, "Success", JSON.stringify(config));
    // Usage limits follow the consent scenarios, so only the fields every probe decides are
    // compared.
    const statuses = (providers) =>
      providers
        .filter((provider) => statusDrivers.includes(provider.driver))
        .map(
          // Rust lists Kiro, fx and Antigravity only with their turns, so the whole entry is
          // compared, apart from the version and compatibility advisories Rust reports for no
          // driver yet.
          kiroScenario || fxScenario
            ? ({
                checkedAt: _checkedAt,
                versionAdvisory: _versionAdvisory,
                compatibilityAdvisory: _compatibilityAdvisory,
                ...entry
              }) => entry
            : antigravityScenario
              ? // Not ported yet: sign-in from settings and the managed install (what `setup`
                // offers), text generation and usage limits.
                ({
                  checkedAt: _checkedAt,
                  versionAdvisory: _versionAdvisory,
                  compatibilityAdvisory: _compatibilityAdvisory,
                  setup: _setup,
                  supportsTextGeneration: _supportsTextGeneration,
                  usageLimits: _usageLimits,
                  ...entry
                }) => entry
              : ({
                  instanceId,
                  enabled,
                  installed,
                  version,
                  status,
                  auth,
                  message,
                  models,
                  skills,
                  slashCommands,
                  updateRequiredModels,
                }) => ({
                  updateRequiredModels,
                  instanceId,
                  enabled,
                  installed,
                  version,
                  status,
                  auth,
                  message,
                  models,
                  skills,
                  slashCommands,
                }),
        )
        .sort((a, b) => a.instanceId.localeCompare(b.instanceId));
    const providers = statuses(config.value.providers);
    NodeAssert.default.deepEqual(statuses(refreshed.value.providers), providers);
    // Guard against both servers agreeing on nothing.
    const byId = Object.fromEntries(providers.map((provider) => [provider.instanceId, provider]));
    const slugs = (provider) => provider.models.map((model) => model.slug);
    if (kiroScenario) {
      NodeAssert.default.equal(byId.kiro.status, "ready", JSON.stringify(byId.kiro));
    } else if (fxScenario) {
      NodeAssert.default.equal(byId.fx.status, "ready", JSON.stringify(byId.fx));
      NodeAssert.default.deepEqual(byId.fx.supportedRuntimeModes, [
        "approval-required",
        "auto",
        "full-access",
      ]);
      NodeAssert.default.equal(byId.fx.subProviders.length, 4);
      NodeAssert.default.equal(byId.fxDefaultSignedOut.status, "warning");
      NodeAssert.default.equal(byId.fxListingFailed.status, "warning");
      NodeAssert.default.equal(byId.fxBackendSignedIn.auth.label, "Codex subscription");
      NodeAssert.default.equal(byId.fxSignedOut.status, "error");
      NodeAssert.default.equal(byId.fxUnknown.status, "warning");
      NodeAssert.default.equal(byId.fxBroken.status, "error");
      NodeAssert.default.equal(byId.fxMissing.installed, false);
      NodeAssert.default.equal(byId.fxDisabled.status, "disabled");
      NodeAssert.default.equal(byId.fxDefaultOff.status, "disabled");
    } else if (antigravityScenario) {
      // Found but not run: the account is not checked until a turn's session.
      NodeAssert.default.equal(
        byId.antigravity.status,
        "warning",
        JSON.stringify(byId.antigravity),
      );
      NodeAssert.default.equal(
        byId.antigravity.message,
        "Antigravity is installed. Google account access is not checked yet.",
      );
      NodeAssert.default.equal(byId.agManaged.version, "1.5.22", JSON.stringify(byId.agManaged));
      NodeAssert.default.equal(byId.agBusiness.auth.type, "oauth-business");
      NodeAssert.default.equal(byId.agNoProject.status, "error");
      NodeAssert.default.equal(byId.agNotCli.status, "error");
      NodeAssert.default.equal(byId.agMissing.installed, false);
      NodeAssert.default.equal(byId.agDisabled.status, "disabled");
      NodeAssert.default.equal(byId.agDefaultOff.status, "disabled");
    } else if (endpointScenario) {
      // Claude's settings route every instance through a proxy, whose credentials Claude cannot
      // check: a signed-out account is ready, and Bedrock still names itself.
      NodeAssert.default.equal(byId.claudeAgent.status, "ready", JSON.stringify(byId.claudeAgent));
      NodeAssert.default.deepEqual(byId.claudeAgent.auth, {
        status: "authenticated",
        email: "fixture@example.test",
        type: "customEndpoint",
        label: "Custom API endpoint",
        endpoint: "https://llm.example.test:8443",
      });
      NodeAssert.default.equal(byId.claudeSignedOut.status, "ready");
      NodeAssert.default.equal(byId.claudeSignedOut.auth.type, "customEndpoint");
      NodeAssert.default.equal(byId.claudeBedrock.auth.type, "bedrock");
    } else {
      NodeAssert.default.equal(providers.length, 17, JSON.stringify(providers));
      NodeAssert.default.equal(byId.codex.status, "ready");
      NodeAssert.default.equal(byId.codex.auth.label, "ChatGPT Pro 200 Subscription");
      NodeAssert.default.equal(byId.codexApiKey.auth.endpoint, "https://llm.example.test:8443");
      NodeAssert.default.equal(byId.codexSignedOut.auth.status, "unauthenticated");
      NodeAssert.default.equal(byId.codexFailing.version, "0.149.1");
      NodeAssert.default.equal(byId.codexMissing.installed, false);
      NodeAssert.default.equal(byId.codexDisabled.status, "disabled");
      NodeAssert.default.deepEqual(
        byId.codex.models.map((model) => [model.slug, model.name, model.isDefault ?? false]),
        [
          ["gpt-5.6-terra", "GPT-5.6-Terra", false],
          ["gpt-5.6-sol", "Sol Renamed", false],
          ["openai.gpt-6-astra", "openai.gpt-6-Astra", true],
          ["fixture-custom", "fixture-custom", false],
        ],
      );
      NodeAssert.default.equal(byId.codex.models[0].isLegacy, true);
      // Codex 0.150.0 is too old for the manifest's newest models; a failed probe's 0.149.1 too.
      NodeAssert.default.ok(byId.codex.updateRequiredModels.length > 0);
      NodeAssert.default.ok(byId.codexFailing.updateRequiredModels.length > 0);
      NodeAssert.default.equal(byId.codex.skills[0].name, "fixture-skill");
      NodeAssert.default.equal(byId.codex.slashCommands.length, 3);
      NodeAssert.default.deepEqual(byId.codexFailing.models, [
        { slug: "fixture-custom", name: "fixture-custom", isCustom: true, capabilities: null },
      ]);
      const claude = byId.claudeAgent;
      NodeAssert.default.equal(claude.status, "ready", JSON.stringify(claude));
      NodeAssert.default.equal(claude.version, "2.1.300");
      NodeAssert.default.equal(claude.auth.label, "Claude Max Subscription");
      NodeAssert.default.deepEqual(
        claude.slashCommands.map((command) => command.name),
        ["compact", "init", "review"],
      );
      // 2.1.300 cannot run the newest model, and its upgrade is named.
      NodeAssert.default.deepEqual(
        claude.updateRequiredModels.map((model) => model.slug),
        ["claude-fable-5-2"],
      );
      NodeAssert.default.ok(claude.message.includes("Claude Fable 5.2"), claude.message);
      NodeAssert.default.ok(!slugs(claude).includes("claude-fable-5-2"));
      NodeAssert.default.ok(slugs(claude).includes("fixture-claude"));
      NodeAssert.default.equal(
        claude.models.find((model) => model.slug === "claude-haiku-4-5").name,
        "Renamed Haiku",
      );
      NodeAssert.default.equal(byId.claudeApiKey.auth.type, "apiKey");
      NodeAssert.default.equal(byId.claudeApiKey.version, "2.1.150");
      // Claude Code 2.1.150 cannot run Opus 5.5, so the pinned name makes it a custom row.
      NodeAssert.default.equal(
        byId.claudeApiKey.models.find((model) => model.slug === "claude-opus-5-5")?.isCustom,
        true,
      );
      NodeAssert.default.equal(byId.claudeSignedOut.auth.status, "unauthenticated");
      NodeAssert.default.ok(byId.claudeSignedOut.message.includes("CLAUDE_CONFIG_DIR"));
      NodeAssert.default.equal(byId.claudeBedrock.auth.type, "bedrock");
      NodeAssert.default.equal(byId.claudeFailing.status, "warning");
      NodeAssert.default.equal(byId.claudeExits.status, "warning");
      NodeAssert.default.equal(byId.claudeBroken.status, "error");
      NodeAssert.default.equal(byId.claudeBroken.installed, true);
      NodeAssert.default.equal(byId.claudeMissing.installed, false);
      NodeAssert.default.equal(byId.claudeDisabled.status, "disabled");
    }
    const probed = (event) =>
      event.type === "providerStatuses" &&
      event.payload.providers.some(
        (provider) =>
          provider.instanceId ===
            (kiroScenario
              ? "kiro"
              : fxScenario
                ? "fx"
                : antigravityScenario
                  ? "antigravity"
                  : endpointScenario
                    ? "claudeAgent"
                    : "codex") &&
          // Antigravity is not ready before a session: probed is enough.
          (provider.status === "ready" ||
            (antigravityScenario && provider.message?.startsWith("Antigravity is installed"))),
      );
    for (const end = Date.now() + 15_000; !events.some(probed);) {
      NodeAssert.default.ok(
        Date.now() < end,
        `no providerStatuses event: ${JSON.stringify(events.map((event) => event.type))}`,
      );
      await NodeTimersPromises.setTimeout(100);
    }
    // What the fake claude saw: the arguments, environment and request both servers start it with.
    const spawns = {};
    const [spawned, modes] = kiroScenario
      ? ["kiro", ["version", "whoami", "models", "acp"]]
      : antigravityScenario
        ? ["antigravity", []]
        : fxScenario
          ? [
              "fx",
              [
                "version",
                ...["-", "gateway", "codex", "grok", "local"].map((backend) => `status-${backend}`),
                ...["gateway", "codex"].map((backend) => `models-${backend}`),
              ],
            ]
          : ["claudeAgent", ["version", "initialize"]];
    for (const mode of modes) {
      const text = await NodeFSP.readFile(
        NodePath.join(base, "status", `${spawned}.${mode}`),
        "utf8",
      );
      spawns[mode] = text
        .split(/\r?\n/)
        .filter(Boolean)
        .map((line) => {
          const request = /^stdin: (.*)$/.exec(line);
          if (!request) return line;
          // The request id is random.
          // Node's ACP client also adds its random tracing fields.
          const {
            request_id: _id,
            id: _rpcId,
            sampled: _sampled,
            spanId: _spanId,
            traceId: _traceId,
            ...rest
          } = JSON.parse(request[1]);
          return { stdin: rest };
        });
    }
    exit = { _tag: "Success", value: { providers, spawns } };
  } else if (scenario === "trace-format") {
    for (const tag of ["server.getConfig", "server.refreshProviders"]) {
      const reply = await rpc(tag, {});
      NodeAssert.default.equal(reply._tag, "Success", JSON.stringify(reply));
    }
    // The `GET /ws` span ends, and is written, when its connection closes.
    const closed = NodeEvents.once(socket, "close", { signal: AbortSignal.timeout(5_000) });
    socket.close();
    await closed;
    const tracePath = NodePath.join(userdata, "logs", "server.trace.ndjson");
    const spanKey = (span) =>
      ["GET", "POST"].includes(span.name)
        ? `${span.name} ${span.attributes["url.path"]}`
        : span.name;
    // The spans both servers write for what this scenario does.
    const shared = [
      "GET /ws",
      "POST /api/auth/websocket-ticket/rpc",
      "ws.rpc.server.getConfig",
      "ws.rpc.server.refreshProviders",
    ];
    let spans = {};
    for (const end = Date.now() + 15_000; ; await NodeTimersPromises.setTimeout(100)) {
      const text = await NodeFSP.readFile(tracePath, "utf8").catch(() => "");
      spans = {};
      for (const line of text.split(NL).filter(Boolean)) {
        const span = JSON.parse(line);
        if (shared.includes(spanKey(span))) spans[spanKey(span)] = span;
      }
      if (shared.every((key) => spans[key])) break;
      NodeAssert.default.ok(
        Date.now() < end,
        `trace file lacks ${shared.filter((key) => !spans[key])}: ${text.slice(0, 2000)}`,
      );
    }
    const kind = (value) =>
      value === null ? "null" : Array.isArray(value) ? "array" : typeof value;
    const nanos = (value) => BigInt(value);
    const connection = spans["GET /ws"];
    const shapes = {};
    for (const [key, span] of Object.entries(spans)) {
      // Ids, times and durations differ by nature: check their form, then compare the rest.
      NodeAssert.default.match(span.traceId, /^[0-9a-f]{32}$/, key);
      NodeAssert.default.match(span.spanId, /^[0-9a-f]{16}$/, key);
      NodeAssert.default.match(span.startTimeUnixNano, /^[0-9]+$/, key);
      NodeAssert.default.match(span.endTimeUnixNano, /^[0-9]+$/, key);
      NodeAssert.default.ok(nanos(span.endTimeUnixNano) >= nanos(span.startTimeUnixNano), key);
      NodeAssert.default.ok(
        Math.abs(
          span.durationMs -
            Number(nanos(span.endTimeUnixNano) - nanos(span.startTimeUnixNano)) / 1e6,
        ) < 0.01,
        key,
      );
      if (key.startsWith("ws.rpc.")) {
        // An RPC call is a root span of its own, linked to the connection it came in on.
        NodeAssert.default.equal(span.parentSpanId, undefined, key);
        NodeAssert.default.deepEqual(
          span.links,
          [{ traceId: connection.traceId, spanId: connection.spanId, attributes: {} }],
          key,
        );
      }
      shapes[key] = {
        keys: Object.keys(span),
        types: Object.fromEntries(
          Object.entries(span).map(([field, value]) => [field, kind(value)]),
        ),
        // The port differs per server. Node adds `memory.heap_growth_bytes` only when a span grew
        // the V8 heap by 8 MB or more: a reading of its own heap that varies by run and that
        // Rust, without that heap, has nothing to report.
        attributes: Object.fromEntries(
          Object.entries(span.attributes)
            .filter(([field]) => field !== "memory.heap_growth_bytes")
            .map(([field, value]) => [
              field,
              value === port
                ? "<port>"
                : typeof value === "string"
                  ? value.replaceAll(`:${port}`, ":<port>")
                  : value,
            ]),
        ),
        linkKeys: span.links.map((link) => Object.keys(link)),
        exit: span.exit,
        kind: span.kind,
      };
    }
    exit = { _tag: "Success", value: { shapes } };
  } else if (scenario === "providers") {
    const config = await rpc("server.getConfig", {});
    NodeAssert.default.equal(config._tag, "Success", JSON.stringify(config));
    // Rust checks only that the program runs and does not probe it: the probe's results, and
    // the Codex models only a probe lists, are outside this comparison.
    const probed = [
      "auth",
      "checkedAt",
      "compatibilityAdvisory",
      "installed",
      "message",
      "slashCommands",
      "status",
      "usageLimits",
      "version",
    ];
    const providers = config.value.providers
      .filter((provider) => ["codex", "claudeAgent"].includes(provider.instanceId))
      .map((provider) => {
        const kept = Object.fromEntries(
          Object.entries(provider).filter(([key]) => !probed.includes(key)),
        );
        if (provider.driver === "codex") {
          kept.models = provider.models.filter((model) => model.isCustom);
        }
        return kept;
      })
      .sort((a, b) => a.instanceId.localeCompare(b.instanceId));
    exit = { _tag: "Success", value: { providers } };
  } else {
    exit =
      scenario === "rates"
        ? await rpc("server.refreshUsageRates", {})
        : await rpc("server.getUsageSummary", payload);
  }
  NodeAssert.default.ok(exit);
  NodeAssert.default.equal(
    exit._tag,
    ["invalid-window", "scope"].includes(scenario) ? "Failure" : "Success",
    JSON.stringify(exit),
  );
  const value = exit.value;
  if (scenario === "grok-opencode") {
    const buckets = value.buckets.filter(({ provider }) => ["grok", "opencode"].includes(provider));
    NodeAssert.default.deepEqual(
      buckets.map(({ provider, costUsd, totals }) => [
        provider,
        costUsd,
        totals.uncachedInputTokens,
      ]),
      [
        ["grok", 0.05, 80],
        ["opencode", 0.5, 10],
      ],
    );
  }
  if (scenario === "muse") {
    const buckets = value.buckets.filter((bucket) => bucket.provider === "muse");
    NodeAssert.default.equal(buckets.length, 1, JSON.stringify(value.sources));
    NodeAssert.default.deepEqual(buckets[0].totals, {
      uncachedInputTokens: 6,
      cachedInputTokens: 8,
      cacheCreationTokens: 6,
      outputTokens: 14,
      reasoningTokens: 4,
    });
    if (native) await NodeFSP.rm(museBinary);
    const warm = await rpc("server.getUsageSummary", payload);
    NodeAssert.default.equal(warm._tag, "Success");
    NodeAssert.default.deepEqual(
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
    const log = await NodeFSP.readFile(fallback, "utf8").catch((error) => {
      if (error.code !== "ENOENT") throw error;
      return "";
    });
    NodeAssert.default.equal(log, "");
  }
  const normalized = JSON.stringify(exit, (_, field) =>
    field && typeof field === "object" && !Array.isArray(field)
      ? Object.fromEntries(Object.entries(field).sort(([a], [b]) => a.localeCompare(b)))
      : field,
  )
    .replaceAll(JSON.stringify(base).slice(1, -1), "<fixture>")
    // A path quoted inside a message is escaped twice.
    .replaceAll(JSON.stringify(JSON.stringify(base).slice(1, -1)).slice(1, -1), "<fixture>")
    .replaceAll(day + "T", "2000-01-01T")
    .replaceAll(JSON.stringify(day), '"2000-01-01"')
    .replaceAll(`'${day}'`, "'2000-01-01'");
  console.log(normalized);
} finally {
  socket?.close();
  if (child && child.exitCode === null && child.signalCode === null) {
    const exited = NodeEvents.once(child, "exit");
    child.kill();
    await exited;
  }
  if (quotaServer) {
    quotaServer.closeAllConnections();
    await new Promise((done) => quotaServer.close(done));
  }
  await NodeFSP.rm(base, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 });
}
