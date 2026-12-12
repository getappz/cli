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
const binary = args[0] === "--native" ? NodePath.resolve(args.splice(0, 2)[1]) : null;
const [scenario] = args;
NodeAssert.ok(
  [
    "server-checks",
    "defaults",
    "config-settings",
    "clone-layout",
    "corrupt-file",
    "thread-tags",
    "idle-compaction",
    "update-response",
    "provider-mutation",
    "provider-secrets",
    "provider-map",
    "access-denied",
    "script-denied",
    "reset-file",
    "storage-cleanup",
    "labs",
    "settings-panels",
    "background-activity",
    "project-preferences",
    "model-preferences",
    "text-generators",
    "offered-source-control-providers",
    "database-storage",
    "keybindings",
    "triage",
  ].includes(scenario),
);
const repo = NodeURL.fileURLToPath(new URL("../../../", import.meta.url));
const original = NodePath.join(repo, "apps/server/src/bin.ts");
const base = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-settings-parity-"));
const settingsPath = NodePath.join(base, "userdata", "settings.json");
let server;
let socket;
let modelServer;
let modelOrigin;
// An `npm` ahead of the real one on PATH, so no lookup leaves the machine.
async function installFakeNpm(env) {
  const bin = NodePath.join(base, "bin");
  await NodeFSP.mkdir(bin);
  const script = NodePath.join(bin, "npm.cjs");
  await NodeFSP.writeFile(
    script,
    `const fs = require("node:fs");
const spec = process.argv[5];
fs.appendFileSync(${JSON.stringify(NodePath.join(base, "npm.log"))}, process.argv.slice(2).join(" ") + "\\n");
const reply = {
  "t3@latest": [0, { version: "9.9.9", t3code: { databaseMigration: 42 } }],
  "t3@nightly": [0, "9.9.9-nightly.1"],
  "t3@1.0.0": [0, [{ version: "1.0.0" }]],
  "t3@2.0.0": [1, { error: { code: "E404" } }],
  "t3@3.0.0": [1, { error: { code: "E500" } }],
  "t3@4.0.0": [0, { version: "4.0.1" }],
}[spec] ?? [0, "not a version"];
process.stdout.write(JSON.stringify(reply[1]));
process.exitCode = reply[0];
`,
  );
  await NodeFSP.writeFile(
    NodePath.join(bin, "npm.cmd"),
    `@"${process.execPath}" "%~dp0npm.cjs" %*\r\n`,
  );
  await NodeFSP.writeFile(
    NodePath.join(bin, "npm"),
    `#!/bin/sh\nexec "${process.execPath}" "$(dirname "$0")/npm.cjs" "$@"\n`,
    { mode: 0o755 },
  );
  const key = Object.keys(env).find((name) => name.toUpperCase() === "PATH") ?? "PATH";
  env[key] = `${bin}${NodePath.delimiter}${env[key] ?? ""}`;
}
// A local repository stands in for GitHub, with fixed dates so both servers see one commit.
async function redirectSource(env) {
  const source = NodePath.join(base, "upstream");
  const identity = {
    ...process.env,
    GIT_AUTHOR_NAME: "Fixture",
    GIT_AUTHOR_EMAIL: "fixture@example.test",
    GIT_AUTHOR_DATE: "2000-01-01T00:00:00Z",
    GIT_COMMITTER_NAME: "Fixture",
    GIT_COMMITTER_EMAIL: "fixture@example.test",
    GIT_COMMITTER_DATE: "2000-01-01T00:00:00Z",
  };
  const run = (...command) =>
    NodeChildProcess.execFileSync("git", command, {
      cwd: source,
      env: identity,
      windowsHide: true,
    });
  const { version } = JSON.parse(
    await NodeFSP.readFile(NodePath.join(repo, "apps/server/package.json"), "utf8"),
  );
  await NodeFSP.mkdir(source);
  run("init", "--quiet", "--initial-branch=main");
  run("commit", "--quiet", "--allow-empty", "--no-gpg-sign", "-m", "Release");
  run("tag", "--no-sign", "-a", `v${version}`, "-m", "Release");
  run("config", "uploadpack.allowAnySHA1InWant", "true");
  run("config", "uploadpack.allowFilter", "true");
  Object.assign(env, {
    GIT_CONFIG_COUNT: "1",
    GIT_CONFIG_KEY_0: `url.${NodeURL.pathToFileURL(source).href}.insteadOf`,
    GIT_CONFIG_VALUE_0: "https://github.com/pingdotgg/t3code",
  });
}
try {
  const portReservation = NodeNet.createServer().listen(0, "127.0.0.1");
  await NodeEvents.once(portReservation, "listening");
  const { port } = portReservation.address();
  await new Promise((done) => portReservation.close(done));
  const origin = `http://127.0.0.1:${port}`;
  const env = {
    ...process.env,
    HOME: base,
    USERPROFILE: base,
    T3CODE_HOME: base,
    T3CODE_TELEMETRY_ENABLED: "false",
    T3CODE_NATIVE_SERVICE_LAUNCHER: "1",
  };
  delete env.VITE_DEV_SERVER_URL;
  // As run by hand: nothing would start the server again after a reclaim stopped it.
  if (scenario === "database-storage") delete env.T3CODE_NATIVE_SERVICE_LAUNCHER;
  await NodeFSP.mkdir(NodePath.join(base, "userdata"));
  if (scenario === "server-checks") await installFakeNpm(env);
  if (scenario === "triage") await redirectSource(env);
  if (scenario === "corrupt-file") await NodeFSP.writeFile(settingsPath, "[]\n");
  const flags = [
    "serve",
    "--host",
    "127.0.0.1",
    "--port",
    String(port),
    "--base-dir",
    base,
    "--no-browser",
  ];
  server = NodeChildProcess.spawn(
    binary ?? process.execPath,
    binary ? flags : [original, ...flags],
    {
      cwd: repo,
      env,
      stdio: ["ignore", "pipe", "pipe"],
      windowsHide: true,
    },
  );
  let logs = "";
  for (const stream of [server.stdout, server.stderr]) {
    stream.on("data", (chunk) => {
      logs = (logs + chunk).slice(-4000);
    });
  }
  const deadline = Date.now() + 90_000;
  while (true) {
    const response = await fetch(`${origin}/.well-known/t3/environment`, {
      signal: AbortSignal.timeout(1_000),
    }).catch(() => null);
    await response?.body?.cancel();
    if (response?.ok) break;
    NodeAssert.ok(
      server.exitCode === null && server.signalCode === null && Date.now() < deadline,
      logs || `Server did not start (status ${server.exitCode}, signal ${server.signalCode})`,
    );
    await NodeTimersPromises.setTimeout(100);
  }
  const pair = [
    "pair",
    "--base-dir",
    base,
    "--scope",
    "orchestration:read",
    "--scope",
    "settings:write",
  ];
  if (
    ["provider-mutation", "provider-secrets", "provider-map", "text-generators"].includes(scenario)
  ) {
    pair.push("--scope", "providers:manage");
  }
  if (scenario === "database-storage") pair.push("--scope", "environment:maintain");
  if (scenario === "triage") pair.push("--scope", "orchestration:operate");
  if (scenario === "server-checks") pair.push("--scope", "environment:maintain");
  const pairing = NodeChildProcess.execFileSync(
    binary ?? process.execPath,
    binary ? pair : [original, ...pair],
    {
      cwd: repo,
      encoding: "utf8",
      env,
      timeout: 60_000,
      windowsHide: true,
    },
  );
  const credential = /^Token: (.+)$/m.exec(pairing)?.[1];
  NodeAssert.ok(credential);
  const session = await fetch(`${origin}/api/auth/browser-session`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ credential }),
  });
  NodeAssert.equal(session.status, 200);
  const cookie = session.headers.getSetCookie()[0].split(";")[0];
  await session.body.cancel();
  const ticketResponse = await fetch(`${origin}/api/auth/websocket-ticket/rpc`, {
    method: "POST",
    headers: { cookie },
  });
  NodeAssert.equal(ticketResponse.status, 200);
  const { ticket } = await ticketResponse.json();
  socket = new WebSocket(
    `ws://127.0.0.1:${port}/ws?orchestrationProtocol=2&wsTicket=${encodeURIComponent(ticket)}`,
  );
  await NodeEvents.once(socket, "open", { signal: AbortSignal.timeout(5_000) });

  let request = 0;
  async function rpc(tag, payload, keys) {
    const id = String(++request);
    const messages = NodeEvents.on(socket, "message", { signal: AbortSignal.timeout(15_000) });
    socket.send(JSON.stringify({ _tag: "Request", id, tag, headers: [], payload }));
    for await (const [event] of messages) {
      const frame = JSON.parse(event.data);
      if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
      if (frame._tag !== "Exit" || frame.requestId !== id) continue;
      const { exit } = frame;
      if (exit._tag === "Success" && keys && exit.value) {
        return Object.fromEntries(keys.map((key) => [key, exit.value[key]]));
      }
      return exit;
    }
    throw new Error(`${tag} did not reply`);
  }

  // The first value a stream settles on; Node emits null until its first inspection.
  async function firstValue(tag) {
    const id = String(++request);
    const messages = NodeEvents.on(socket, "message", { signal: AbortSignal.timeout(15_000) });
    socket.send(JSON.stringify({ _tag: "Request", id, tag, headers: [], payload: {} }));
    for await (const [event] of messages) {
      const frame = JSON.parse(event.data);
      if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
      if (frame.requestId !== id) continue;
      NodeAssert.equal(frame._tag, "Chunk", event.data);
      socket.send(JSON.stringify({ _tag: "Ack", requestId: id }));
      const value = frame.values.find((value) => value !== null);
      if (value !== undefined) return value;
    }
    throw new Error(`${tag} sent no value`);
  }

  const read = (keys) => rpc("server.getSettings", {}, keys);
  const update = (patch, keys = Object.keys(patch)) =>
    rpc("server.updateSettings", { patch }, keys);
  let result;
  if (scenario === "database-storage") {
    const environment = await fetch(`${origin}/.well-known/t3/environment`);
    NodeAssert.equal((await environment.json()).capabilities.databaseStorage, true);
    // Sizes and the launcher differ by server, so compare their shape.
    const status = await firstValue("server.getDatabaseStorage");
    NodeAssert.ok(status.databaseBytes > status.reclaimableBytes, JSON.stringify(status));
    NodeAssert.match(status.compactCommand, / doctor "?--base-dir"? /);
    const {
      databaseBytes: _bytes,
      reclaimableBytes: _free,
      compactCommand: _command,
      ...rest
    } = status;
    const refused = await rpc("server.reclaimDatabaseSpace", {});
    const { reason, ...error } = refused.cause[0].error;
    NodeAssert.match(reason, /^Stop .+ on this machine, then run: .+ doctor /);
    result = { keys: Object.keys(status).sort(), ...rest, refused: error };
  } else if (scenario === "defaults") {
    result = await read();
  } else if (scenario === "config-settings") {
    const config = await rpc("server.getConfig", {}, ["settings"]);
    result = config.settings ?? config;
  } else if (scenario === "clone-layout") {
    const keys = ["addProjectBaseDirectory", "ghqCloneLayout"];
    result = {
      update: await update({ addProjectBaseDirectory: "  ~/workspace  ", ghqCloneLayout: true }),
      read: await read(keys),
      reset: await update({ addProjectBaseDirectory: "", ghqCloneLayout: false }),
      readAfterReset: await read(keys),
    };
  } else if (scenario === "thread-tags") {
    const keys = ["hiddenThreadTags", "hideTaggedThreads"];
    result = {
      defaults: await read(keys),
      update: await update({ hiddenThreadTags: ["done", "waiting"], hideTaggedThreads: true }),
      read: await read(keys),
      reset: await update({ hiddenThreadTags: [], hideTaggedThreads: false }),
      readAfterReset: await read(keys),
    };
  } else if (scenario === "idle-compaction") {
    const keys = ["idleCompaction", "compactIdleThreads"];
    result = {
      defaults: await read(keys),
      update: await update({ idleCompaction: "beforeCacheExpires" }, keys),
      read: await read(keys),
      reset: await update({ idleCompaction: "off" }, keys),
      readAfterReset: await read(keys),
    };
  } else if (scenario === "corrupt-file") {
    result = {
      update: await update({ ghqCloneLayout: true }),
      file: await NodeFSP.readFile(settingsPath, "utf8"),
    };
  } else if (scenario === "update-response") {
    result = await rpc("server.updateSettings", { patch: { ghqCloneLayout: true } });
  } else if (scenario === "provider-mutation") {
    const keys = ["providerInstances", "ghqCloneLayout"];
    const instance = { driver: "codex", enabled: false, displayName: "Fixture" };
    const mutate = (operation, fields = {}, patch = {}) =>
      rpc(
        "server.updateSettings",
        {
          patch,
          providerInstanceMutation: { operation, instanceId: "fixture", ...fields },
        },
        keys,
      );
    const created = await mutate("create", { instance });
    NodeAssert.deepEqual(created.providerInstances?.fixture, instance);
    const duplicate = await mutate("create", { instance }, { ghqCloneLayout: true });
    const cause = duplicate.cause?.[0]?.error;
    NodeAssert.equal(cause?.operation, "create-provider-instance");
    NodeAssert.equal(cause.providerInstanceId, "fixture");
    NodeAssert.deepEqual(await read(keys), created);
    const renamed = { driver: "codex", displayName: "Renamed" };
    const updated = await mutate("upsert", { instance: renamed }, { ghqCloneLayout: true });
    NodeAssert.deepEqual(updated, {
      providerInstances: { fixture: renamed },
      ghqCloneLayout: true,
    });
    NodeAssert.deepEqual(await read(keys), updated);
    const removed = await mutate("remove");
    NodeAssert.deepEqual(removed, { providerInstances: {}, ghqCloneLayout: true });
    NodeAssert.deepEqual(await read(keys), removed);
    result = { created, updated, removed };
  } else if (scenario === "provider-secrets") {
    const instanceId = "fixture";
    const environment = [
      { name: "FIXTURE_TOKEN", value: "private fixture token", sensitive: true },
      { name: "PUBLIC_VALUE", value: "fixture value", sensitive: false },
    ];
    const updateInstance = (instance) =>
      rpc(
        "server.updateSettings",
        {
          patch: {},
          providerInstanceMutation: { operation: "upsert", instanceId, instance },
        },
        ["providerInstances"],
      );
    const updated = await updateInstance({ driver: "codex", enabled: false, environment });
    const projected = updated.providerInstances?.[instanceId]?.environment;
    NodeAssert.deepEqual(projected, [
      { name: "FIXTURE_TOKEN", value: "", sensitive: true, valueRedacted: true },
      environment[1],
    ]);
    const encode = (value) => Buffer.from(value).toString("base64url");
    const slot = ["provider-env", encode(instanceId), encode("FIXTURE_TOKEN")].join("-") + ".bin";
    const path = NodePath.join(base, "userdata", "secrets", slot);
    NodeAssert.equal(await NodeFSP.readFile(path, "utf8"), environment[0].value);
    NodeAssert.ok(!(await NodeFSP.readFile(settingsPath, "utf8")).includes(environment[0].value));
    const kept = await updateInstance({ driver: "codex", enabled: false, environment: projected });
    NodeAssert.deepEqual(kept, updated);
    NodeAssert.equal(await NodeFSP.readFile(path, "utf8"), environment[0].value);
    const replaced = await updateInstance({
      driver: "codex",
      enabled: false,
      environment: [environment[1]],
    });
    NodeAssert.deepEqual(replaced.providerInstances?.[instanceId]?.environment, [environment[1]]);
    await NodeAssert.rejects(NodeFSP.access(path), { code: "ENOENT" });
    result = { updated, replaced };
  } else if (scenario === "provider-map") {
    const keys = ["providerInstances"];
    const first = { codex: { driver: "codex", displayName: "Local" } };
    const second = { fixture: { driver: "future-driver", enabled: false } };
    const save = async (instances) => {
      const saved = await update({ providerInstances: instances });
      NodeAssert.deepEqual(saved.providerInstances, instances);
      NodeAssert.deepEqual(await read(keys), saved);
      return saved;
    };
    result = { first: await save(first), replaced: await save(second), cleared: await save({}) };
  } else if (scenario === "access-denied") {
    result = await update({ requireConnectDeviceApproval: true });
  } else if (scenario === "script-denied") {
    result = await update({ defaultProjectScripts: [] });
  } else if (scenario === "reset-file") {
    await update({ ghqCloneLayout: true });
    await update({ ghqCloneLayout: false });
    result = JSON.parse(await NodeFSP.readFile(settingsPath, "utf8"));
  } else if (scenario === "storage-cleanup") {
    // The report stream's value once it satisfies `done`.
    const reportWhen = async (done) => {
      const id = String(++request);
      const tag = "server.getStorageCleanupReport";
      const messages = NodeEvents.on(socket, "message", { signal: AbortSignal.timeout(30_000) });
      socket.send(JSON.stringify({ _tag: "Request", id, tag, headers: [], payload: {} }));
      for await (const [event] of messages) {
        const frame = JSON.parse(event.data);
        if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
        if (frame.requestId !== id) continue;
        NodeAssert.equal(frame._tag, "Chunk", event.data);
        socket.send(JSON.stringify({ _tag: "Ack", requestId: id }));
        const value = frame.values.find(done);
        if (value === undefined) continue;
        socket.send(JSON.stringify({ _tag: "Interrupt", requestId: id }));
        return value;
      }
      throw new Error(`${tag} sent no value`);
    };
    const timeless = ({ startedAt, finishedAt, ...report }) => {
      NodeAssert.ok(Date.parse(startedAt) <= Date.parse(finishedAt));
      return report;
    };
    const rules = { browserArtifactsAfterDays: 7, logsAfterDays: 7 };
    await update({ storageCleanup: rules }, []);
    // Changing a rule sweeps by itself; waiting for it keeps the manual run alone with the files.
    const swept = await reportWhen((report) => report?.entries.length === 2);
    const state = NodePath.join(base, "userdata");
    const expired = new Date(Date.now() - 30 * 86_400_000);
    const files = [
      ["browser-artifacts/old.webm", expired],
      ["browser-artifacts/new.webm", new Date()],
      ["browser-artifacts/nested/old.webm", expired],
      ["logs/fixture.log", expired],
      ["logs/fixture.log.1", expired],
      ["logs/fixture.ndjson.2", new Date()],
      ["logs/provider/events.fixture.log.3", expired],
    ];
    for (const [name, modified] of files) {
      const file = NodePath.join(state, name);
      await NodeFSP.mkdir(NodePath.dirname(file), { recursive: true });
      await NodeFSP.writeFile(file, "1234");
      await NodeFSP.utimes(file, modified, modified);
    }
    // A deleted thread's checkpoint refs leave the repository; a live thread's stay.
    const repository = NodePath.join(base, "repository");
    const git = (...args) =>
      NodeChildProcess.execFileSync("git", args, { cwd: repository, encoding: "utf8" });
    NodeChildProcess.execFileSync("git", ["init", "-q", repository]);
    const identity = ["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"];
    git(...identity, "commit", "-q", "--allow-empty", "-m", "base");
    const ref = (name) => Buffer.from(name).toString("base64url");
    const scopeKey = NodeCrypto.createHash("sha256").update("scope:gone").digest("hex");
    for (const name of [
      `refs/t3/checkpoints/${ref("gone")}/turn/1`,
      `refs/t3/orchestration-v2/checkpoints/${ref(scopeKey.slice(0, 32))}/ordinal/1`,
      `refs/t3/checkpoints/${ref("live")}/turn/1`,
    ])
      git("update-ref", name, "HEAD");
    const database = new NodeSqlite.DatabaseSync(NodePath.join(state, "statev2.sqlite"), {
      timeout: 5000,
    });
    const insert = (table, values) => {
      for (const column of database.prepare(`PRAGMA table_info(${table})`).all()) {
        if (column.name in values || !column.notnull || column.dflt_value !== null) continue;
        values[column.name] = /INT/i.test(column.type)
          ? 0
          : column.name.endsWith("_json")
            ? "{}"
            : "2026-01-01T00:00:00.000Z";
      }
      const names = Object.keys(values);
      database
        .prepare(`INSERT INTO ${table} (${names}) VALUES (${names.map(() => "?")})`)
        .run(...Object.values(values));
    };
    const project_id = "fixture-project";
    insert("projection_projects", { project_id, workspace_root: repository });
    for (const [thread_id, deleted_at] of [
      ["gone", "2026-01-01T00:00:00.000Z"],
      ["live", null],
    ])
      insert("orchestration_v2_projection_threads", { thread_id, project_id, deleted_at });
    insert("orchestration_v2_projection_checkpoint_scopes", {
      scope_id: "scope:gone",
      thread_id: "gone",
    });
    database.close();
    const run = await rpc("server.runStorageCleanup", {});
    NodeAssert.equal(run._tag, "Success", JSON.stringify(run));
    const latest = await reportWhen((report) => report?.trigger === "manual");
    NodeAssert.deepEqual(latest, run.value);
    const remaining = [];
    for (const [name] of files) {
      const stat = await NodeFSP.stat(NodePath.join(state, name)).catch(() => null);
      if (stat) remaining.push(name);
    }
    const refs = git("for-each-ref", "--format=%(refname)", "refs/t3").trim().split("\n");
    NodeAssert.deepEqual(refs, [`refs/t3/checkpoints/${ref("live")}/turn/1`]);
    result = { automatic: timeless(swept), manual: timeless(run.value), remaining, refs };
  } else if (scenario === "triage") {
    const client = {
      label: "Parity",
      appVersion: "1.2.3",
      os: "TestOS",
      browser: "TestBrowser",
      webDeployment: "hosted",
    };
    const triageDir = NodePath.join(base, "userdata", "triage");
    const prepare = async () => {
      const before = await NodeFSP.readdir(triageDir).catch(() => []);
      const exit = await rpc("server.prepareTriage", { client });
      NodeAssert.equal(exit._tag, "Success", JSON.stringify(exit));
      const [session] = (await NodeFSP.readdir(triageDir)).filter((name) => !before.includes(name));
      const read = (name) => NodeFSP.readFile(NodePath.join(triageDir, session, name), "utf8");
      // What differs by run or by runtime: times, the pid and the line naming the runtime.
      const timeless = (text) =>
        text
          .replaceAll(session, "<SESSION>")
          .replace(/\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z/g, "<AT>")
          .replace(/pid \d+/g, "pid <PID>")
          .replace(/^- (Node: .*|Runtime: .*)$/m, "- <RUNTIME>")
          .replaceAll(JSON.stringify(encodeURI(base)).slice(1, -1), "<ENCODED_BASE>")
          .replaceAll(encodeURI(base), "<ENCODED_BASE>");
      return {
        prompt: timeless(exit.value.prompt),
        context: timeless(await read("context.md")),
        // The body is each server's own copy of the playbook, and the Rust one is newer.
        playbook: timeless(await read("triage-playbook.md")).split("\n---\n")[0],
      };
    };
    const first = await prepare();
    const sourceDir = NodePath.join(base, "source");
    const deadline = Date.now() + 30_000;
    while ((await NodeFSP.readdir(sourceDir)).length === 0) {
      NodeAssert.ok(Date.now() < deadline, "the source clone did not appear");
      await NodeTimersPromises.setTimeout(100);
    }
    const second = await prepare();
    result = { first, second, cloned: await NodeFSP.readdir(sourceDir) };
  } else if (scenario === "project-preferences") {
    const keys = [
      "enableAgentBrowserAccess",
      "enableAgentDeviceAccess",
      "projectSettingsOverrides",
      "projectAutoPullOverrides",
      "projectAgentBrowserAccessOverrides",
    ];
    const saved = await update(
      {
        enableAgentBrowserAccess: false,
        enableAgentDeviceAccess: true,
        projectSettingsOverrides: {
          fixture: {
            defaultAutoPull: false,
            defaultRuntimeMode: "approval-required",
            defaultThreadEnvMode: "worktree",
            enableAgentBrowserAccess: true,
            enableAgentDeviceAccess: true,
            branchNameInstructions: "custom instructions",
            reviewGuideInstructions: "project review",
            disabledSkills: { example: true },
          },
        },
      },
      keys,
    );
    NodeAssert.equal(saved.projectSettingsOverrides?.fixture?.defaultThreadEnvMode, "worktree");
    NodeAssert.deepEqual(await read(keys), saved);
    const legacy = await update({ projectAutoPullOverrides: { fixture: true } }, keys);
    NodeAssert.equal(legacy.projectSettingsOverrides?.fixture?.defaultAutoPull, true);
    NodeAssert.equal(legacy.projectSettingsOverrides?.fixture?.defaultThreadEnvMode, "worktree");
    const cleared = await update({ projectSettingsOverrides: { fixture: null } }, keys);
    NodeAssert.deepEqual(cleared.projectSettingsOverrides, {});
    result = { saved, legacy, cleared };
  } else if (scenario === "model-preferences") {
    const keys = ["favorites", "providerModelPreferences", "textGenerationModelSelection"];
    const saved = await update(
      {
        setModelFavorites: [{ provider: "codex", model: "example", favorite: true }],
        setModelsHidden: [{ provider: "codex", model: "test", hidden: true }],
        setProviderModelOrder: { provider: "codex", modelOrder: ["example", "test"] },
        textGenerationModelSelection: { instanceId: "codex", model: "gpt-6-luna" },
      },
      keys,
    );
    NodeAssert.deepEqual(saved.favorites, [{ provider: "codex", model: "example" }]);
    NodeAssert.equal(saved.textGenerationModelSelection?.model, "gpt-6-luna");
    NodeAssert.equal(saved.textGenerationModelSelection?.options, undefined);
    NodeAssert.deepEqual(await read(keys), saved);
    const cleared = await update(
      {
        setModelFavorites: [{ provider: "codex", model: "example", favorite: false }],
        setModelsHidden: [{ provider: "codex", model: "test", hidden: false }],
        textGenerationModelSelection: { options: [{ id: "reasoningEffort", value: "medium" }] },
      },
      keys,
    );
    NodeAssert.deepEqual(cleared.favorites, []);
    NodeAssert.deepEqual(cleared.textGenerationModelSelection?.options, [
      { id: "reasoningEffort", value: "medium" },
    ]);
    result = { saved, cleared };
  } else if (scenario === "text-generators") {
    const key = "fixture-api-key";
    const requests = [];
    modelServer = NodeHttp.createServer((request, response) => {
      requests.push([request.url, request.headers.authorization ?? null]);
      response.setHeader("content-type", "application/json");
      response.end(JSON.stringify({ data: [{ id: "fixture-model" }] }));
    }).listen(0, "127.0.0.1");
    await NodeEvents.once(modelServer, "listening");
    modelOrigin = `http://127.0.0.1:${modelServer.address().port}`;
    const generator = {
      kind: "openaiCompatible",
      label: "Fixture",
      baseUrl: `${modelOrigin}/v1`,
      apiKey: key,
    };
    const saved = await update({ textGenerators: { fixture: generator } });
    const apiKey = saved.textGenerators?.fixture?.apiKey;
    NodeAssert.equal(apiKey, "\u2022\u2022\u2022\u2022\u2022\u2022");
    NodeAssert.ok(!(await NodeFSP.readFile(settingsPath, "utf8")).includes(key));
    NodeAssert.deepEqual(await read(["textGenerators"]), saved);
    const echoed = await update({ textGenerators: { fixture: { ...generator, apiKey } } });
    NodeAssert.deepEqual(echoed, saved);
    const models = await rpc("server.listTextGeneratorModels", { id: "fixture" }, ["models"]);
    NodeAssert.deepEqual(models.models, [{ id: "fixture-model", name: "fixture-model" }]);
    NodeAssert.deepEqual(requests, [["/v1/models", `Bearer ${key}`]]);
    const changed = await update({
      textGenerators: { fixture: { ...generator, apiKey, baseUrl: `${modelOrigin}/other` } },
    });
    NodeAssert.equal(changed.textGenerators?.fixture?.apiKey, "");
    const changedModels = await rpc("server.listTextGeneratorModels", { id: "fixture" }, [
      "models",
    ]);
    NodeAssert.deepEqual(changedModels, models);
    NodeAssert.deepEqual(requests.at(-1), ["/other/models", null]);
    const cleared = await update({ textGenerators: { fixture: null } });
    NodeAssert.deepEqual(cleared.textGenerators, {});
    result = { saved, changed, cleared };
  } else if (scenario === "offered-source-control-providers") {
    const key = "offeredSourceControlProviders";
    const first = await update({ [key]: { github: false } });
    NodeAssert.deepEqual(first, { [key]: { github: false } });
    const second = await update({ [key]: { bitbucket: true } });
    NodeAssert.deepEqual(second, { [key]: { github: false, bitbucket: true } });
    const saved = await read([key]);
    NodeAssert.deepEqual(saved, second);
    result = { first, saved };
  } else if (scenario === "background-activity") {
    const keys = [
      "backgroundActivity",
      "backgroundActivityProfile",
      "automaticGitFetchInterval",
      "providerHealthRefreshInterval",
    ];
    const preset = await update({ backgroundActivity: { profile: "battery-saver" } }, keys);
    const custom = await update({ automaticGitFetchInterval: 12_000 }, keys);
    const reset = await update({ backgroundActivity: { profile: "balanced" } }, keys);
    NodeAssert.equal(preset.providerHealthRefreshInterval, 900_000);
    NodeAssert.equal(custom.automaticGitFetchInterval, 12_000);
    NodeAssert.equal(reset.backgroundActivity.profile, "balanced");
    result = { preset, custom, reset, read: await read(keys) };
  } else if (scenario === "server-checks") {
    const outcome = async (tag, payload) => {
      const exit = await rpc(tag, payload);
      return {
        tag: exit._tag,
        cause: exit.cause?.[0]?._tag,
        error: exit.cause?.[0]?.error,
        value: exit.value,
      };
    };
    const releases = {};
    for (const spec of [
      "latest",
      "latest",
      "nightly",
      "1.0.0",
      "2.0.0",
      "3.0.0",
      "4.0.0",
      "5.0.0",
      "next",
    ]) {
      releases[spec] = await outcome("server.getNpmRelease", { spec });
    }
    const requests = [];
    modelServer = NodeHttp.createServer((incoming, response) => {
      let body = "";
      incoming.on("data", (chunk) => (body += chunk));
      incoming.on("end", () => {
        requests.push([incoming.method, incoming.url, incoming.headers["content-type"], body]);
        if (incoming.url === "/slow") return;
        const status = { "/reject": 401, "/redirect": 302 }[incoming.url] ?? 200;
        response.writeHead(status, status === 302 ? { location: "/ok" } : {});
        response.end();
      });
    }).listen(0, "127.0.0.1");
    await NodeEvents.once(modelServer, "listening");
    modelOrigin = `http://127.0.0.1:${modelServer.address().port}`;
    const check = async (signal, url) => {
      const result = await outcome("server.checkOtlpEndpoint", { signal, url });
      if (result.value?.latencyMs !== undefined) {
        result.value.latencyMs = typeof result.value.latencyMs;
      }
      return result;
    };
    const closed = NodeNet.createServer().listen(0, "127.0.0.1");
    await NodeEvents.once(closed, "listening");
    const closedOrigin = `http://127.0.0.1:${closed.address().port}`;
    await new Promise((done) => closed.close(done));
    result = {
      releases,
      npm: await NodeFSP.readFile(NodePath.join(base, "npm.log"), "utf8"),
      traces: await check("traces", `  ${modelOrigin}/ok `),
      metrics: await check("metrics", `${modelOrigin}/reject`),
      logs: await check("logs", `${modelOrigin}/redirect`),
      slow: await check("traces", `${modelOrigin}/slow`),
      closed: await check("traces", closedOrigin),
      scheme: await check("traces", "ftp://127.0.0.1/"),
      signal: await check("events", `${modelOrigin}/ok`),
      requests,
      commitDesktop: await outcome("server.commitDesktopUpdate", { requestId: "request-1" }),
    };
  } else if (scenario === "labs" || scenario === "settings-panels") {
    const patch =
      scenario === "labs"
        ? {
            idleCompaction: "off",
            promptSuggestionsEnabled: true,
            guestSharingEnabled: true,
            snoozeLimitedThreads: true,
          }
        : {
            defaultRuntimeMode: "approval-required",
            defaultAutoPull: true,
            defaultThreadEnvMode: "worktree",
            speechAcceleration: "cpu",
            storageCleanup: { logsAfterDays: 30 },
            sourceControlWritingStyle: { followChangeRequestTemplates: false },
            reviewGuidesEnabled: true,
            worktreesDirectory: "~/worktrees",
          };
    const keys = Object.keys(patch);
    if (scenario === "labs") keys.push("compactIdleThreads");
    if (scenario === "settings-panels") keys.push("previousWorktreesDirectories");
    const saved = await update(patch, keys);
    for (const [key, value] of Object.entries(patch)) {
      if (value && typeof value === "object") {
        for (const [field, expected] of Object.entries(value)) {
          NodeAssert.deepEqual(saved[key]?.[field], expected, `${key}.${field}`);
        }
      } else {
        NodeAssert.deepEqual(saved[key], value, key);
      }
    }
    result = { saved, read: await read(keys) };
    if (scenario === "settings-panels") {
      const cleanup = await update({
        worktreeCleanup: { mode: "custom", rules: { worktreeAfterDays: 14 } },
      });
      NodeAssert.equal(cleanup.worktreeCleanup.rules.worktreeAfterDays, 14);
      const storage = await update({ storageCleanup: { browserArtifactsAfterDays: 15 } });
      NodeAssert.equal(storage.storageCleanup.logsAfterDays, 30);
      NodeAssert.equal(storage.storageCleanup.browserArtifactsAfterDays, 15);
    }
  } else if (scenario === "keybindings") {
    const file = NodePath.join(base, "userdata", "keybindings.json");
    const edit = async (method, payload) => {
      const exit = await rpc(`server.${method}Keybinding`, payload);
      const error = exit.cause?.[0]?.error;
      return {
        tag: exit._tag,
        cause: exit.cause?.[0]?._tag,
        error: error && [error._tag, error.configPath, error.detail],
        value: exit.value && {
          custom: exit.value.keybindings.filter((rule) =>
            /^(script\.|chat\.new$|workspace\.focus|terminal\.next$)/.test(rule.command),
          ),
          total: exit.value.keybindings.length,
          issues: exit.value.issues.map(({ kind, index }) => ({ kind, index })),
        },
        file: await NodeFSP.readFile(file, "utf8").catch(() => null),
      };
    };
    // Node saves every default into the file at startup and Rust does not, so both start empty.
    await NodeFSP.writeFile(file, "[]\n");
    const steps = {};
    steps.create = await edit("upsert", { key: "  mod+shift+9 ", command: "script.build.run" });
    steps.inherit = await edit("upsert", { key: "mod+shift+8", command: "workspace.focusNext" });
    steps.replaceDefault = await edit("upsert", {
      key: "mod+shift+7",
      command: "workspace.focusPrevious",
      replace: { key: "Shift+F6", command: "workspace.focusPrevious" },
    });
    steps.invalidPayload = await edit("upsert", { key: "mod+k", command: "no.such.command" });
    await NodeFSP.writeFile(
      file,
      `// hand edited
[
  {"key":"cmd+shift+u","command":"script.test.run","when":"a&&b","extra":1},
  {"key":"mod+u","command":"future.command"},
  {"key":"a+b","command":"chat.new"},
  "junk",
]
`,
    );
    steps.replaceCustom = await edit("upsert", {
      key: "mod+shift+u",
      command: "script.test.run",
      when: "a && b",
      replace: { key: "meta+shift+u", command: "script.test.run", when: "a && b" },
    });
    steps.removeOther = await edit("remove", { key: "mod+shift+u", command: "script.test.run" });
    steps.remove = await edit("remove", {
      key: "shift+mod+u",
      command: "script.test.run",
      when: "(a&&b)",
    });
    await NodeFSP.writeFile(file, "{}\n");
    steps.notArray = await edit("upsert", { key: "mod+k", command: "script.build.run" });
    await NodeFSP.rm(file);
    steps.removeMissing = await edit("remove", { key: "mod+k", command: "script.build.run" });

    // A keybinding edit reaches config subscribers as its own event.
    const id = String(++request);
    const messages = NodeEvents.on(socket, "message", { signal: AbortSignal.timeout(30_000) });
    socket.send(
      JSON.stringify({
        _tag: "Request",
        id,
        tag: "subscribeServerConfig",
        headers: [],
        payload: {},
      }),
    );
    let edited = false;
    subscription: for await (const [event] of messages) {
      const frame = JSON.parse(event.data);
      if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
      if (frame.requestId !== id) continue;
      NodeAssert.equal(frame._tag, "Chunk", JSON.stringify(frame));
      socket.send(JSON.stringify({ _tag: "Ack", requestId: id }));
      if (!edited && frame.values.some(({ type }) => type === "snapshot")) {
        edited = true;
        socket.send(
          JSON.stringify({
            _tag: "Request",
            id: String(++request),
            tag: "server.upsertKeybinding",
            headers: [],
            payload: { key: "mod+shift+6", command: "script.lint.run" },
          }),
        );
        continue;
      }
      for (const value of frame.values) {
        if (!edited || value.type !== "keybindingsUpdated") continue;
        steps.event = value.payload.keybindings.filter(({ command }) =>
          command.startsWith("script."),
        );
        break subscription;
      }
    }
    result = steps;
  }
  let output = JSON.stringify(result).replaceAll(JSON.stringify(base).slice(1, -1), "<BASE>");
  if (modelOrigin) output = output.replaceAll(modelOrigin, "<MODEL_ORIGIN>");
  await new Promise((resolve, reject) => {
    process.stdout.write(`${output}\n`, (error) => (error ? reject(error) : resolve()));
  });
} finally {
  socket?.close();
  modelServer?.closeAllConnections();
  modelServer?.close();
  if (server?.exitCode === null && server.signalCode === null) {
    const stopped = NodeEvents.once(server, "exit");
    server.kill();
    await stopped;
  }
  await NodeFSP.rm(base, { recursive: true, force: true, maxRetries: 4 });
}
// Undici can retain WebSocket handles after the Windows child has exited.
process.exit(0);
