// rust-anything records this driver with the Node server and replays it with arguments rust <t3 executable>.
import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeEvents from "node:events";
import * as NodeFSP from "node:fs/promises";
import * as NodeHttp from "node:http";
import * as NodeNet from "node:net";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeTimersPromises from "node:timers/promises";
import * as NodeURL from "node:url";

const [mode, executable] = process.argv.slice(2);
const native = mode === "rust";
const original =
  process.env.T3_DIAGNOSTICS_NODE_ENTRY ??
  NodeURL.fileURLToPath(new URL("../../../apps/server/src/bin.ts", import.meta.url));
const base = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-diagnostics-parity-"));
const reservation = NodeNet.createServer().listen(0, "127.0.0.1");
await NodeEvents.once(reservation, "listening");
const { port } = reservation.address();
await new Promise((done) => reservation.close(done));
const origin = `http://127.0.0.1:${port}`;
const repoDir = NodePath.join(base, "repo");
const fallback = NodePath.join(base, "fallback.log");
let credential = "diagnostics-fixture-credential-0000";
let child;
let socket;
let previewServer;
let apiServer;

try {
  await NodeFSP.mkdir(repoDir, { recursive: true });
  const env = {
    ...process.env,
    CI: "1",
    NO_COLOR: "1",
    T3CODE_DEV_AUTH_TOKEN: credential,
    T3CODE_HOST_ID: "diagnostics-host",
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
  child = NodeChildProcess.spawn(
    native ? executable : original.endsWith(".exe") ? original : process.execPath,
    native || original.endsWith(".exe") ? flags : [original, ...flags],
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

  const deadline = Date.now() + 70_000;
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
    const paired = NodeChildProcess.execFileSync(
      executable,
      [
        "pair",
        "--scope",
        "orchestration:read",
        "--scope",
        "orchestration:operate",
        "--scope",
        "filesystem:read",
        "--scope",
        "terminal:read",
        "--scope",
        "access:read",
        "--base-dir",
        base,
      ],
      { encoding: "utf8", env, windowsHide: true, timeout: 15_000 },
    );
    credential = /^Token: (.+)$/m.exec(paired)?.[1];
    NodeAssert.default.ok(credential, "missing pair token");
  }

  const session = await fetch(`${origin}/api/auth/browser-session`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ credential }),
  });
  NodeAssert.default.equal(session.status, 200);
  const cookie = session.headers.getSetCookie()[0].split(";", 1)[0];
  await session.body.cancel();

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

  async function success(tag, payload) {
    const answer = await rpc(tag, payload);
    NodeAssert.default.equal(answer._tag, "Success", tag + ": " + JSON.stringify(answer));
    return answer.value;
  }
  const doc = NodePath.join(repoDir, "README.md");
  await NodeFSP.writeFile(doc, "hello\n");
  const metadata = await success("filesystem.getMetadata", {
    paths: [doc, repoDir, doc + ".missing", doc],
  });
  const read = await success("projects.readFile", { cwd: repoDir, relativePath: "README.md" });
  const missing = await success("projects.readFile", {
    cwd: repoDir,
    relativePath: "missing",
    allowMissing: true,
  });
  const limits = await success("server.getProviderRuntimeModeLimits", {
    instanceId: "codex",
    cwd: repoDir,
  });
  const activity = await rpc("server.reportClientActivity", {
    clientId: "maintenance-test",
    clientKind: "desktop-renderer",
    visible: true,
    focused: true,
    recentlyInteracted: true,
    scopes: [{ type: "provider-status" }],
    observedAt: "2026-12-09T00:00:00Z",
  });
  NodeAssert.default.equal(activity._tag, "Success", JSON.stringify(activity));

  const discovery = await success("server.discoverSourceControl", {});
  NodeAssert.default.ok(
    discovery.versionControlSystems.some(
      (system) => system.kind === "git" && system.status === "available",
    ),
  );
  await success("projects.mutate", {
    type: "project.create",
    commandId: "diagnostics-project-create",
    projectId: "diagnostics-project",
    title: "Diagnostic test",
    workspaceRoot: repoDir,
  });
  const nested = NodePath.join(repoDir, "nested");
  await NodeFSP.mkdir(nested);
  NodeChildProcess.execFileSync("git", ["init", "--quiet", nested], { windowsHide: true });
  const folders = await success("workspace.listFolders", { projectId: "diagnostics-project" });
  NodeAssert.default.deepEqual(folders.folders, [
    { path: nested, name: "nested", discovered: true, state: "git", hasCommits: false },
  ]);
  const missingProject = await rpc("workspace.listFolders", { projectId: "missing" });
  NodeAssert.default.equal(missingProject.cause[0].error._tag, "WorkspaceFoldersError");
  if (process.env.T3_DIAGNOSTICS_BENCH === "1") {
    const calls = [
      ["server.probe", {}, 50],
      [
        "server.reportClientActivity",
        {
          clientId: "maintenance-test",
          clientKind: "desktop-renderer",
          visible: true,
          focused: true,
          recentlyInteracted: true,
          scopes: [{ type: "provider-status" }],
          observedAt: "2026-12-09T00:00:00Z",
        },
        50,
      ],
      ["vcs.listRefs", { cwd: nested }, 25],
      ["workspace.listFolders", { projectId: "diagnostics-project" }, 25],
      ["server.discoverSourceControl", {}, 10],
    ];
    for (const [tag, payload, count] of calls) {
      await success(tag, payload);
      const times = [];
      for (let i = 0; i < count; i++) {
        const start = performance.now();
        await success(tag, payload);
        times.push(performance.now() - start);
      }
      times.sort((a, b) => a - b);
      console.error(
        JSON.stringify({
          method: tag,
          samples: count,
          p50Ms: Number(times[Math.ceil(count * 0.5) - 1].toFixed(3)),
          p95Ms: Number(times[Math.ceil(count * 0.95) - 1].toFixed(3)),
        }),
      );
    }
  }
  NodeChildProcess.execFileSync(
    "git",
    [
      "-c",
      "user.name=T3 Fixture",
      "-c",
      "user.email=fixture@example.com",
      "commit",
      "--allow-empty",
      "-qm",
      "first commit",
    ],
    { cwd: nested, windowsHide: true },
  );
  const afterCommit = await success("workspace.listFolders", { projectId: "diagnostics-project" });
  NodeAssert.default.deepEqual(afterCommit.folders, [
    { path: nested, name: "nested", discovered: true, state: "git" },
  ]);
  const missingThread = await rpc("orchestration.subscribeThread", { threadId: "missing-thread" });
  NodeAssert.default.equal(missingThread._tag, "Failure");
  const startup = {};
  {
    previewServer = NodeHttp.createServer((_request, response) => {
      response.setHeader("content-type", "text/html; charset=utf-8");
      response.end("<title>Preview</title>");
    });
    previewServer.listen(0, "127.0.0.1");
    await NodeEvents.once(previewServer, "listening");
    const previewUrl = `http://127.0.0.1:${previewServer.address().port}/`;
    apiServer = NodeHttp.createServer((_request, response) => {
      response.setHeader("content-type", "application/json");
      response.end("{}");
    });
    apiServer.listen(0, "127.0.0.1");
    await NodeEvents.once(apiServer, "listening");
    const apiPort = apiServer.address().port;
    const subscriptions = {
      subscribeDiscoveredLocalServers: {
        configuredUrls: [previewUrl, previewUrl, `http://127.0.0.1:${apiPort}/`],
      },
      subscribeTerminalMetadata: {},
      subscribeAuthAccess: {},
      subscribeProjectClones: {},
      subscribeDeviceState: {},
      subscribePreviewEvents: {},
    };
    const expectedSnapshots = new Set([
      "subscribeDiscoveredLocalServers",
      "subscribeAuthAccess",
      "subscribeProjectClones",
      "subscribeDeviceState",
      "subscribeTerminalMetadata",
    ]);
    const replies = NodeEvents.on(socket, "message", { signal: AbortSignal.timeout(10_000) });
    const active = new Map();
    for (const [tag, payload] of Object.entries(subscriptions)) {
      const id = String(++request);
      active.set(id, tag);
      socket.send(JSON.stringify({ _tag: "Request", id, tag, payload, headers: [] }));
    }
    let interrupted = false;
    for await (const [event] of replies) {
      const frame = JSON.parse(event.data);
      if (frame._tag === "Ping") socket.send(JSON.stringify({ _tag: "Pong" }));
      const tag = active.get(frame.requestId);
      if (!tag) continue;
      if (frame._tag === "Chunk") {
        const [item] = frame.values;
        NodeAssert.default.ok(expectedSnapshots.has(tag), `unexpected snapshot from ${tag}`);
        startup[tag] = item;
        if (tag === "subscribeDiscoveredLocalServers") {
          NodeAssert.default.ok(Number.isFinite(Date.parse(item.scannedAt)));
          const configured = item.servers.filter((server) =>
            [previewServer.address().port, apiPort].includes(server.port),
          );
          startup[tag] = {
            configuredUrlProbing: item.configuredUrlProbing,
            configured: configured.map((server) => ({
              port: server.port === apiPort ? "api" : "preview",
              url: server.url.replace(/:\d+\//, ":PORT/"),
            })),
          };
        }
        if (tag === "subscribeAuthAccess") {
          startup[tag] = {
            ...item,
            payload: {
              ...item.payload,
              clientSessions: item.payload.clientSessions.map(({ current }) => ({ current })),
            },
          };
        }
        if (tag === "subscribeTerminalMetadata") {
          const { managerId, ...snapshot } = item;
          startup[tag] = {
            ...snapshot,
            hasManagerId: typeof managerId === "string" && managerId.length > 0,
          };
        }
        if (tag === "subscribeDeviceState") {
          // The installed device tools and their host capabilities are outside the startup replay.
          const {
            hostStatus,
            hostStatuses,
            devices,
            sessions,
            onboardingCompleted,
            agentAccessEnabled,
            hubBasePath,
            revision,
          } = item;
          startup[tag] = {
            hostStatus,
            hostStatuses,
            devices,
            sessions,
            onboardingCompleted,
            agentAccessEnabled,
            hubBasePath,
            revision,
          };
        }
        expectedSnapshots.delete(tag);
        socket.send(JSON.stringify({ _tag: "Ack", requestId: frame.requestId }));
      } else if (frame._tag === "Exit") {
        NodeAssert.default.equal(frame.exit.cause[0]._tag, "Interrupt", JSON.stringify(frame));
        active.delete(frame.requestId);
      }
      if (!interrupted && expectedSnapshots.size === 0) {
        interrupted = true;
        for (const requestId of active.keys()) {
          socket.send(JSON.stringify({ _tag: "Interrupt", requestId }));
        }
      }
      if (active.size === 0) break;
    }
    NodeAssert.default.equal(active.size, 0);
  }
  if (native) {
    const limitedToken = /^Token: (.+)$/m.exec(
      NodeChildProcess.execFileSync(
        executable,
        ["pair", "--scope", "access:read", "--base-dir", base],
        { encoding: "utf8", env, windowsHide: true, timeout: 15_000 },
      ),
    )?.[1];
    NodeAssert.default.ok(limitedToken);
    const limitedSession = await fetch(`${origin}/api/auth/browser-session`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ credential: limitedToken }),
    });
    NodeAssert.default.equal(limitedSession.status, 200);
    const limitedCookie = limitedSession.headers.getSetCookie()[0].split(";", 1)[0];
    await limitedSession.body.cancel();
    const limitedTicket = await fetch(`${origin}/api/auth/websocket-ticket/rpc`, {
      method: "POST",
      headers: { cookie: limitedCookie },
    });
    NodeAssert.default.equal(limitedTicket.status, 200);
    const limited = new WebSocket(
      `ws://127.0.0.1:${port}/ws?orchestrationProtocol=2&wsTicket=${encodeURIComponent((await limitedTicket.json()).ticket)}`,
    );
    try {
      await NodeEvents.once(limited, "open", { signal: AbortSignal.timeout(5_000) });
      const frames = NodeEvents.on(limited, "message", { signal: AbortSignal.timeout(5_000) });
      for (const [id, tag, payload] of [
        ["1", "subscribeAuthAccess", {}],
        ["2", "subscribeTerminalMetadata", {}],
        ["3", "workspace.listFolders", { projectId: "diagnostics-project" }],
      ]) {
        limited.send(JSON.stringify({ _tag: "Request", id, tag, payload, headers: [] }));
      }
      const pending = new Set(["1", "2", "3"]);
      for await (const [event] of frames) {
        const frame = JSON.parse(event.data);
        if (!pending.delete(frame.requestId)) continue;
        if (frame.requestId === "1") {
          NodeAssert.default.equal(frame._tag, "Chunk");
          NodeAssert.default.equal(frame.values[0].type, "snapshot");
        } else {
          NodeAssert.default.equal(frame._tag, "Exit");
          const error = frame.exit.cause[0].error;
          NodeAssert.default.equal(error._tag, "EnvironmentAuthorizationError");
          NodeAssert.default.equal(
            error.requiredPermission,
            frame.requestId === "2" ? "terminal:read" : "filesystem:read",
          );
          NodeAssert.default.equal(
            error.requiredScope,
            frame.requestId === "2" ? "terminal:operate" : "orchestration:read",
          );
        }
        if (pending.size === 0) break;
      }
      NodeAssert.default.equal(pending.size, 0);
    } finally {
      limited.close();
    }
  }
  const asset = await success("assets.createUrl", {
    resource: {
      _tag: "draft-workspace-file",
      cwd: repoDir,
      path: "README.md",
      disposition: "attachment",
    },
  });
  NodeAssert.default.match(asset.relativeUrl, /^\/api\/assets\//);
  const response = await fetch(origin + asset.relativeUrl, { headers: { cookie } });
  NodeAssert.default.equal(response.status, 200);
  const contents = await response.text();
  NodeAssert.default.equal(contents, "hello\n");
  if (native) {
    const log = await NodeFSP.readFile(fallback, "utf8").catch((error) => {
      if (error.code !== "ENOENT") throw error;
      return "";
    });
    NodeAssert.default.equal(log, "", "unexpected Node fallback");
  }

  // Versions, signed URLs and account details depend on the host.
  const kinds = (rows) => rows.map((row) => row.kind).sort();
  const result = {
    metadata,
    read,
    missing,
    limits,
    activity,
    folders: folders.folders.map(({ path: _path, ...folder }) => folder),
    missingThread: missingThread.cause[0].error?._tag,
    startup,
    contents,
    systems: kinds(discovery.versionControlSystems),
    providers: kinds(discovery.sourceControlProviders),
  };
  console.log(
    JSON.stringify(result, (_, value) => {
      if (!value || typeof value !== "object" || Array.isArray(value)) return value;
      return Object.fromEntries(Object.entries(value).sort(([a], [b]) => a.localeCompare(b)));
    }),
  );
} finally {
  apiServer?.close();
  previewServer?.close();
  socket?.close();
  if (child && child.exitCode === null && child.signalCode === null) {
    const exited = NodeEvents.once(child, "exit");
    child.kill();
    await exited;
  }
  await NodeFSP.rm(base, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 });
}
