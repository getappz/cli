import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeEvents from "node:events";
import * as NodeFSP from "node:fs/promises";
import * as NodeNet from "node:net";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import * as NodeTimersPromises from "node:timers/promises";
import * as NodeURL from "node:url";

import { desktopDiscoveryCases } from "./desktop_discovery_cases.mjs";
import { scheduledMcpIsolationCases } from "./scheduled_mcp_isolation_cases.mjs";
import { scheduledPlanCases } from "./scheduled_plan_cases.mjs";
import { linkedScheduleCases } from "./linked_schedule_cases.mjs";
import { peerLinkRpcCases } from "./peer_link_rpc_cases.mjs";
import { terminalLifecycleCases } from "./terminal_lifecycle_cases.mjs";

// Real Node and Rust servers, disposable profiles, identical authenticated RPC requests.
const args = process.argv.slice(2);
const modes = args.filter((arg) =>
  [
    "--workspace",
    "--desktop",
    "--no-listener-scan",
    "--mcp-isolation",
    "--terminal",
    "--ghostty",
    "--plan",
    "--managed-plan",
    "--linked-schedules",
    "--peer-links",
  ].includes(arg),
);
const compareWorkspace = modes.includes("--workspace");
const ghostty = modes.includes("--ghostty");
const terminal = ghostty || modes.includes("--terminal");
const desktop = modes.includes("--desktop");
const mcpIsolation = modes.includes("--mcp-isolation");
const managedPlan = modes.includes("--managed-plan");
const plan = managedPlan || modes.includes("--plan");
const linkedSchedules = modes.includes("--linked-schedules");
const peerLinks = modes.includes("--peer-links");
if (args[0] === "--compare") {
  NodeAssert.ok(args[1], "Pass the Rust t3 executable");
  const script = NodeURL.fileURLToPath(import.meta.url);
  const capture = (...extra) =>
    JSON.parse(
      NodeChildProcess.execFileSync(process.execPath, [script, ...extra, ...modes], {
        encoding: "utf8",
        timeout: 360_000,
        windowsHide: true,
        stdio: ["ignore", "pipe", "inherit"],
      }),
    );
  const expected = capture();
  NodeAssert.deepEqual(capture("--native", args[1]), expected);
  const suite = managedPlan
    ? "managed scheduled plan execution"
    : ghostty
      ? "Ghostty cold replay"
      : terminal
        ? "terminal lifecycle"
        : desktop
          ? "desktop"
          : mcpIsolation
            ? "MCP schedule isolation"
            : plan
              ? "scheduled plan execution"
              : linkedSchedules
                ? "linked scheduling"
                : peerLinks
                  ? "peer link RPC"
                  : "scheduled-task lifecycle";
  console.log(`Node and Rust match ${expected.length} ${suite} checks.`);
  process.exit(0);
}
const native = args[0] === "--native" ? NodePath.resolve(args[1]) : null;
const repo = NodeURL.fileURLToPath(new URL("../../..", import.meta.url));
const base = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-schedules-parity-"));
const workspace = NodePath.join(base, "workspace");
const policyPath = NodePath.join(base, "policy.json");
const fallback = NodePath.join(base, "fallback.log");
const env = {
  ...process.env,
  T3CODE_HOME: base,
  CI: "1",
  NO_COLOR: "1",
  T3CODE_DEV_AUTH_TOKEN: "scheduled-parity-fixture-credential-0000",
  T3CODE_TELEMETRY_ENABLED: "false",
  RUST_ANYTHING_FALLBACK_LOG: fallback,
};
for (const key of Object.keys(env)) if (key.startsWith("T3CODE_RUST_")) delete env[key];
if (managedPlan) env.T3CODE_DEV_MANAGED_POLICY_PATH = policyPath;
if (terminal) {
  env.T3CODE_TERMINAL_SHELL = process.execPath;
}
if (terminal || plan || linkedSchedules || peerLinks) {
  env.HOME = base;
  env.USERPROFILE = base;
}
if (desktop || terminal)
  env.T3CODE_PORT_DISCOVERY = modes.includes("--no-listener-scan") ? "0" : "1";
let child;
let socket;
let origin;
const output = [];
let sequence = 0;

function normalize(task) {
  const result = { ...task };
  for (const key of ["createdAt", "updatedAt", "nextRunAt", "lastRunAt"]) {
    if (result[key] != null) {
      NodeAssert.ok(Number.isFinite(Date.parse(result[key])), `${key} must be a timestamp`);
      result[key] = "<timestamp>";
    }
  }
  return result;
}

async function stop() {
  socket?.close();
  socket = undefined;
  if (child && child.exitCode === null && child.signalCode === null) {
    const exited = NodeEvents.once(child, "exit");
    child.kill();
    await exited;
  }
}

async function start(profile = { base, workspace, env, native }, peer, authenticate = true) {
  const { base, workspace, env, native } = profile;
  const reservation = NodeNet.createServer().listen(0, "127.0.0.1");
  await NodeEvents.once(reservation, "listening");
  const { port } = reservation.address();
  await new Promise((done) => reservation.close(done));
  const serverOrigin = `http://127.0.0.1:${port}`;
  if (peer) peer.origin = serverOrigin;
  else origin = serverOrigin;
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
  const serverChild = NodeChildProcess.spawn(
    native ?? process.execPath,
    native ? flags : ["apps/server/src/bin.ts", ...flags, workspace],
    {
      cwd: native ? workspace : repo,
      env,
      stdio: ["ignore", "pipe", "pipe"],
      windowsHide: true,
    },
  );
  if (peer) peer.child = serverChild;
  else child = serverChild;
  let logs = "";
  for (const stream of [serverChild.stdout, serverChild.stderr]) {
    stream.setEncoding("utf8").on("data", (data) => {
      logs = (logs + data).slice(-4000);
    });
  }
  const deadline = Date.now() + 180_000;
  while (true) {
    const response = await fetch(`${serverOrigin}/.well-known/t3/environment`, {
      signal: AbortSignal.timeout(1000),
    }).catch(() => null);
    await response?.body?.cancel();
    if (response?.ok) break;
    NodeAssert.ok(
      serverChild.exitCode === null && serverChild.signalCode === null && Date.now() < deadline,
      logs ||
        `Server did not become ready (exit ${serverChild.exitCode}, signal ${serverChild.signalCode})`,
    );
    await NodeTimersPromises.setTimeout(100);
  }
  if (!authenticate) return;
  let credential = env.T3CODE_DEV_AUTH_TOKEN;
  if (native) {
    const paired = NodeChildProcess.execFileSync(
      native,
      [
        "pair",
        "--scope",
        "orchestration:read",
        "--scope",
        "orchestration:operate",
        ...(desktop || terminal ? ["--scope", "terminal:read"] : []),
        ...(terminal ? ["--scope", "terminal:operate"] : []),
        ...(peerLinks ? ["--scope", "access:read", "--scope", "access:write"] : []),
        "--base-dir",
        base,
      ],
      { env, encoding: "utf8", windowsHide: true },
    );
    credential = /^Token: (.+)$/m.exec(paired)?.[1];
    NodeAssert.ok(credential);
  }
  const session = await fetch(`${serverOrigin}/api/auth/browser-session`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ credential }),
  });
  NodeAssert.equal(session.status, 200);
  const cookie = session.headers.getSetCookie()[0].split(";", 1)[0];
  await session.body.cancel();
  const ticketResponse = await fetch(`${serverOrigin}/api/auth/websocket-ticket/rpc`, {
    method: "POST",
    headers: { cookie },
  });
  NodeAssert.equal(ticketResponse.status, 200);
  const { ticket } = await ticketResponse.json();
  const ws = new WebSocket(
    `${serverOrigin.replace("http:", "ws:")}/ws?orchestrationProtocol=2&wsTicket=${encodeURIComponent(ticket)}`,
  );
  if (peer) peer.socket = ws;
  else socket = ws;
  await NodeEvents.once(ws, "open", { signal: AbortSignal.timeout(5000) });
}

async function rpc(tag, payload, stream = false, connection = socket) {
  const id = String(++sequence);
  const replies = NodeEvents.on(connection, "message", { signal: AbortSignal.timeout(20_000) });
  connection.send(JSON.stringify({ _tag: "Request", id, tag, payload, headers: [] }));
  try {
    for await (const [event] of replies) {
      const frame = JSON.parse(event.data);
      if (frame._tag === "Ping") connection.send(JSON.stringify({ _tag: "Pong" }));
      if (frame.requestId !== id) continue;
      if (stream && frame._tag === "Chunk") {
        const match = typeof stream === "function" ? frame.values.find(stream) : frame.values[0];
        if (match !== undefined) {
          connection.send(JSON.stringify({ _tag: "Interrupt", requestId: id }));
          return match;
        }
        connection.send(JSON.stringify({ _tag: "Ack", requestId: id }));
      }
      if (frame._tag === "Exit") return frame.exit;
    }
  } catch (error) {
    throw new Error("Waiting for " + tag, { cause: error });
  }
  throw new Error(`No response for ${tag}`);
}

async function success(tag, input, connection) {
  const exit = await rpc(tag, input, false, connection);
  NodeAssert.equal(exit._tag, "Success", `${tag}: ${JSON.stringify(exit)}`);
  return exit.value;
}

async function scheduledTaskCases() {
  const projectId = "schedule-parity-project";
  await success("projects.mutate", {
    type: "project.create",
    commandId: "schedule-project-create",
    projectId,
    title: "Schedule parity",
    workspaceRoot: workspace,
  });
  const input = {
    id: "schedule-parity-task",
    title: "Hourly audit",
    prompt: "Audit diagnostic failures",
    enabled: false,
    schedule: { type: "interval", everyMs: 3_600_000 },
    projectId,
    workspaceStrategy: { type: "root" },
    modelSelection: { instanceId: "codex", model: "gpt-5.4" },
    runtimeMode: "full-access",
    interactionMode: "default",
  };
  const save = async (overrides = {}) => {
    const { task } = await success("scheduledTasks.upsert", { ...input, ...overrides });
    output.push(normalize(task));
    return task;
  };
  const initial = await rpc("scheduledTasks.subscribe", {}, true);
  NodeAssert.deepEqual(initial.tasks, []);
  output.push({ initiallyEmpty: true, hasTimeZone: typeof initial.timeZone === "string" });
  await save();
  await save({ title: "Updated audit", requireExisting: true });
  const enabledAt = Date.now();
  const { task: enabled } = await success("scheduledTasks.setEnabled", {
    id: input.id,
    enabled: true,
  });
  NodeAssert.ok(Date.parse(enabled.nextRunAt) >= enabledAt + 3_599_000);
  NodeAssert.ok(Date.parse(enabled.nextRunAt) <= Date.now() + 3_601_000);
  output.push(normalize(enabled));
  output.push(
    normalize((await success("scheduledTasks.setEnabled", { id: input.id, enabled: false })).task),
  );
  for (const threadMode of ["new_thread", "continue", "fresh_session"]) await save({ threadMode });
  await save({ schedule: { type: "once", runAt: "2099-01-02T03:04:05+05:30" } });
  const onceTask = await save({
    enabled: true,
    schedule: { type: "once", runAt: "2099-01-02T03:04:05+05:30" },
  });
  NodeAssert.equal(onceTask.nextRunAt, "2099-01-01T21:34:05.000Z");
  const fixedTask = await save({
    enabled: true,
    schedule: { type: "fixed_time", timeOfDay: "09:30", weekdays: [1, 3, 5] },
  });
  NodeAssert.ok(Date.parse(fixedTask.nextRunAt) > Date.now());
  NodeAssert.ok(Date.parse(fixedTask.nextRunAt) < Date.now() + 7 * 86_400_000);
  await save({ schedule: { type: "fixed_time", timeOfDay: "09:30", weekdays: [1, 3, 5] } });
  await success("orchestration.launchThread", {
    commandId: "schedule-thread-launch",
    projectId,
    threadId: "schedule-bound-thread",
    title: "Audit thread",
    modelSelection: input.modelSelection,
    runtimeMode: input.runtimeMode,
    interactionMode: input.interactionMode,
    workspaceStrategy: { type: "root" },
  });
  await save({ threadId: "schedule-bound-thread", threadMode: "continue" });
  NodeAssert.equal(
    (await save()).threadId,
    "schedule-bound-thread",
    "Editing must preserve binding",
  );
  NodeAssert.equal((await save({ unbindThread: true })).threadId, null);
  for (const [name, overrides] of [
    ["sub-minute", { schedule: { type: "interval", everyMs: 59_999 } }],
    ["invalid-time", { schedule: { type: "fixed_time", timeOfDay: "25:00" } }],
    ["impossible-date", { schedule: { type: "once", runAt: "2099-02-30T00:00:00Z" } }],
    ["empty-prompt", { prompt: " " }],
    ["require-existing", { id: "no-such-task", requireExisting: true }],
  ]) {
    const exit = await rpc("scheduledTasks.upsert", { ...input, ...overrides });
    NodeAssert.equal(exit._tag, "Failure", `${name}: ${JSON.stringify(exit)}`);
    output.push({ rejected: name });
  }
  const before = await rpc("scheduledTasks.subscribe", {}, true);
  NodeAssert.equal(before.tasks.length, 1, "Rejected inputs must not create extra tasks");
  output.push(before.tasks.map(normalize));
  await stop();
  await start();
  const after = await rpc("scheduledTasks.subscribe", {}, true);
  NodeAssert.deepEqual(after.tasks.map(normalize), before.tasks.map(normalize));
  output.push({ persistedAcrossRestart: true });
  output.push(await success("scheduledTasks.delete", { id: input.id }));
  NodeAssert.deepEqual((await rpc("scheduledTasks.subscribe", {}, true)).tasks, []);
  output.push({ deleted: true });
  if (compareWorkspace) {
    const composite = NodePath.join(workspace, "composite");
    const repositories = [
      ["api", "main"],
      ["site", "master"],
    ];
    const git = (cwd, ...args) =>
      NodeChildProcess.execFileSync("git", args, {
        cwd,
        encoding: "utf8",
        windowsHide: true,
      }).trim();
    for (const [name, branch] of repositories) {
      const path = NodePath.join(composite, name);
      await NodeFSP.mkdir(path, { recursive: true });
      git(path, "init", "-q", "-b", branch);
      await NodeFSP.writeFile(NodePath.join(path, "tracked.txt"), branch);
      git(path, "add", "tracked.txt");
      git(
        path,
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.com",
        "-c",
        "commit.gpgSign=false",
        "commit",
        "-qm",
        "Base",
      );
      await NodeFSP.writeFile(NodePath.join(path, "tracked.txt"), "dirty");
    }
    const trackedFolders = repositories.map(([name]) => ({
      name,
      path: NodePath.join(composite, name),
    }));
    await success("projects.mutate", {
      type: "project.create",
      commandId: "composite-project-create",
      projectId: "composite-project",
      title: "Composite project",
      workspaceRoot: composite,
      trackedFolders,
    });
    const compositeLaunch = {
      commandId: "composite-thread-launch",
      threadId: "composite-thread",
      projectId: "composite-project",
      title: "Isolated task",
      modelSelection: input.modelSelection,
      runtimeMode: input.runtimeMode,
      interactionMode: input.interactionMode,
      workspaceStrategy: {
        type: "worktree",
        baseRef: "HEAD",
        branch: "fixture-worktree",
        repositories: trackedFolders.map(({ path }) => ({ path })),
      },
    };
    await success("orchestration.launchThread", compositeLaunch);
    const compositeDb = new NodeSqlite.DatabaseSync(
      NodePath.join(base, "userdata", "statev2.sqlite"),
      { readOnly: true },
    );
    try {
      const folders = compositeDb.prepare(
        "SELECT project_path, repositories_json FROM task_folders WHERE project_id=?",
      );
      // Node acknowledges the launch before its background worktree preparation completes.
      const deadline = Date.now() + 90_000;
      while (true) {
        const rows = folders.all("composite-project");
        NodeAssert.ok(rows.length <= 1, "A launch must claim one task folder");
        if (
          rows.length === 1 &&
          JSON.parse(rows[0].repositories_json).length === repositories.length
        ) {
          break;
        }
        NodeAssert.ok(Date.now() < deadline, "The selected checkouts did not finish preparing");
        await NodeTimersPromises.setTimeout(100);
      }
      const folder = folders.get("composite-project");
      await success("orchestration.launchThread", compositeLaunch);
      NodeAssert.deepEqual(folders.all("composite-project"), [folder]);
      NodeAssert.notEqual(NodePath.normalize(folder.project_path), composite);
      const saved = JSON.parse(folder.repositories_json);
      NodeAssert.equal(saved.length, repositories.length, JSON.stringify(saved));
      for (const [name, branch] of repositories) {
        const checkout = NodePath.join(folder.project_path, name);
        const recorded = saved.find((repo) => NodePath.basename(repo.repositoryPath) === name);
        NodeAssert.equal(recorded?.worktreePath, checkout, JSON.stringify(saved));
        NodeAssert.equal(git(checkout, "branch", "--show-current"), "fixture-worktree");
        NodeAssert.equal(
          await NodeFSP.readFile(NodePath.join(checkout, "tracked.txt"), "utf8"),
          branch,
        );
        const original = NodePath.join(composite, name);
        NodeAssert.equal(git(original, "branch", "--show-current"), branch);
        NodeAssert.equal(
          await NodeFSP.readFile(NodePath.join(original, "tracked.txt"), "utf8"),
          "dirty",
        );
      }
      output.push({
        isolatedRepositories: saved
          .map(({ repositoryPath }) => NodePath.basename(repositoryPath))
          .sort(),
      });
    } finally {
      compositeDb.close();
    }
  }
  if (native) {
    // Exercise the actual bridge injected into provider turns without running a paid provider.
    const db = new NodeSqlite.DatabaseSync(NodePath.join(base, "userdata", "statev2.sqlite"));
    try {
      db.prepare(`INSERT INTO native_provider_jobs
        (run_id,thread_id,project_id,selection,mode,prompt,state)
        VALUES(?,?,?,?,?,?,'running')`).run(
        "schedule-mcp-fixture",
        "schedule-bound-thread",
        projectId,
        JSON.stringify(input.modelSelection),
        input.runtimeMode,
        "Fixture",
      );
      const request = (id, method, params = {}) =>
        JSON.stringify({ jsonrpc: "2.0", id, method, params });
      const messages = [
        request(1, "initialize", { protocolVersion: "2025-06-18", capabilities: {} }),
        request(2, "tools/list"),
        request(3, "tools/call", {
          name: "schedule_task",
          arguments: {
            title: "Bridge audit",
            prompt: "Audit diagnostics",
            enabled: false,
            bindToCurrentThread: true,
            schedule: input.schedule,
          },
        }),
        request(4, "tools/call", { name: "list_scheduled_tasks", arguments: {} }),
      ];
      const replies = NodeChildProcess.execFileSync(
        native,
        ["__agent-mcp", NodePath.join(base, "userdata"), "schedule-mcp-fixture"],
        {
          env,
          encoding: "utf8",
          windowsHide: true,
          timeout: 20_000,
          input: messages.join("\n") + "\n",
        },
      )
        .trim()
        .split("\n")
        .map(JSON.parse);
      NodeAssert.deepEqual(
        replies.map((reply) => reply.id),
        [1, 2, 3, 4],
      );
      const names = replies[1].result.tools.map((tool) => tool.name);
      for (const name of ["schedule_task", "list_scheduled_tasks", "delete_scheduled_task"])
        NodeAssert.ok(names.includes(name));
      NodeAssert.notEqual(replies[2].result.isError, true, JSON.stringify(replies[2]));
      NodeAssert.notEqual(replies[3].result.isError, true, JSON.stringify(replies[3]));
      const saved = (await rpc("scheduledTasks.subscribe", {}, true)).tasks;
      NodeAssert.equal(saved.length, 1);
      NodeAssert.equal(saved[0].threadId, "schedule-bound-thread");
      NodeAssert.equal(saved[0].threadMode, "continue");
      NodeAssert.equal(saved[0].projectId, projectId);
      NodeAssert.equal(
        db.prepare("SELECT count(*) AS n FROM native_agent_mcp_sessions").get().n,
        0,
        "Closing the bridge must remove its caller mapping",
      );
      await success("scheduledTasks.delete", { id: saved[0].id });
    } finally {
      db.close();
    }
  }
}

try {
  await NodeFSP.mkdir(workspace);
  const planBinary = process.env.T3_PARITY_PLAN_PROVIDER;
  const policy = {
    schemaVersion: 1,
    organization: "Scheduling fixture",
    limits: {
      maxRuntimeMode: "auto-accept-edits",
      providers: {
        allowedDrivers: ["codex"],
        instances: { codex: { locked: true, binaryPath: planBinary } },
      },
    },
  };
  const writePolicy = async (value) => {
    const pending = policyPath + ".pending";
    await NodeFSP.writeFile(pending, JSON.stringify(value));
    await NodeFSP.rename(pending, policyPath);
  };
  if (mcpIsolation || terminal || plan || linkedSchedules || peerLinks) {
    if (plan)
      NodeAssert.ok(
        planBinary && NodePath.isAbsolute(planBinary),
        "Set T3_PARITY_PLAN_PROVIDER to the compiled scheduled_plan fixture",
      );
    await NodeFSP.mkdir(NodePath.join(base, "userdata"));
    await NodeFSP.writeFile(
      NodePath.join(base, "userdata", "settings.json"),
      JSON.stringify({
        ...(linkedSchedules || peerLinks ? { linkedEnvironmentsEnabled: true } : {}),
        defaultModelSelection: { instanceId: "codex", model: "gpt-5.4" },
        providerInstances: {
          codex: {
            driver: "codex",
            config: {
              binaryPath: plan && !managedPlan ? planBinary : NodePath.join(base, "missing-codex"),
              ...(managedPlan ? { launchArgs: "--invalid-user-launch-arguments" } : {}),
            },
          },
          ...(managedPlan
            ? {
                "other-provider": {
                  driver: "claudeAgent",
                  config: { binaryPath: NodePath.join(base, "missing-claude") },
                },
              }
            : {}),
          ...(terminal
            ? {
                "fixture-provider": {
                  driver: "codex",
                  config: {
                    binaryPath: NodePath.join(base, "missing-codex"),
                    homePath: NodePath.join(base, "codex-home"),
                    shadowHomePath: NodePath.join(base, "codex-shadow"),
                  },
                  environment: [
                    { name: "T3_PARITY_TERMINAL_MARKER", value: "from-provider", sensitive: false },
                    { name: "GROK_HOME", value: "~/fixture-grok", sensitive: false },
                  ],
                },
              }
            : {}),
        },
      }),
    );
  }
  // Node loads policy at startup. Rust's local pairing bootstraps the fixture before
  // a policy is installed, then the running provider boundary reads the disposable file.
  if (managedPlan && !native) await writePolicy(policy);
  await start();
  if (managedPlan && native) await writePolicy(policy);
  if (terminal) {
    output.push(...(await terminalLifecycleCases({ base, rpc, success, workspace, ghostty })));
  } else if (desktop) {
    output.push(...(await desktopDiscoveryCases(rpc, env.T3CODE_PORT_DISCOVERY === "0")));
  } else if (mcpIsolation) {
    output.push(
      ...(await scheduledMcpIsolationCases({
        base,
        env,
        native,
        origin,
        repo,
        success,
        workspace,
      })),
    );
  } else if (plan) {
    const managed = managedPlan ? { policy } : undefined;
    if (managed && native) {
      managed.writePolicy = writePolicy;
      managed.restart = async () => {
        await stop();
        await start(undefined, undefined, false);
      };
    }
    output.push(...(await scheduledPlanCases({ base, rpc, success, workspace, managed })));
  } else if (peerLinks) {
    output.push(
      ...(await peerLinkRpcCases({ base, env, origin, repo, rpc, start, success })),
    );
  } else if (linkedSchedules) {
    output.push(
      ...(await linkedScheduleCases({ base, env, native, origin, repo, start, success })),
    );
  } else {
    await scheduledTaskCases();
  }
  if (native)
    NodeAssert.equal(
      await NodeFSP.readFile(fallback, "utf8").catch((e) => {
        if (e.code !== "ENOENT") throw e;
        return "";
      }),
      "",
      "Rust must not delegate to Node",
    );
  console.log(
    JSON.stringify(output, (_key, value) =>
      value !== null && typeof value === "object" && !Array.isArray(value)
        ? Object.fromEntries(
            Object.keys(value)
              .sort()
              .map((key) => [key, value[key]]),
          )
        : value,
    ),
  );
} finally {
  await stop();
  await NodeFSP.rm(base, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 });
}
