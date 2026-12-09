import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeEvents from "node:events";
import * as NodeFSP from "node:fs/promises";
import * as NodeNet from "node:net";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeTimersPromises from "node:timers/promises";
import * as NodeURL from "node:url";

const args = process.argv.slice(2);
const binary = args[0] === "--native" ? NodePath.resolve(args.splice(0, 2)[1]) : null;
const [scenario] = args;
NodeAssert.ok(
  [
    "defaults",
    "config-settings",
    "clone-layout",
    "corrupt-file",
    "thread-tags",
    "idle-compaction",
    "update-response",
    "provider-mutation",
    "access-denied",
    "script-denied",
    "reset-file",
  ].includes(scenario),
);
const repo = NodeURL.fileURLToPath(new URL("../../../", import.meta.url));
const original = NodePath.join(repo, "apps/server/src/bin.ts");
const base = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-settings-parity-"));
const settingsPath = NodePath.join(base, "userdata", "settings.json");
let server;
let socket;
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
  await NodeFSP.mkdir(NodePath.join(base, "userdata"));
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
  if (scenario === "provider-mutation") pair.push("--scope", "providers:manage");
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

  const read = (keys) => rpc("server.getSettings", {}, keys);
  const update = (patch, keys = Object.keys(patch)) =>
    rpc("server.updateSettings", { patch }, keys);
  let result;
  if (scenario === "defaults") {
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
  } else if (scenario === "access-denied") {
    result = await update({ requireConnectDeviceApproval: true });
  } else if (scenario === "script-denied") {
    result = await update({ defaultProjectScripts: [] });
  } else if (scenario === "reset-file") {
    await update({ ghqCloneLayout: true });
    await update({ ghqCloneLayout: false });
    result = JSON.parse(await NodeFSP.readFile(settingsPath, "utf8"));
  }
  console.log(JSON.stringify(result).replaceAll(JSON.stringify(base).slice(1, -1), "<BASE>"));
} finally {
  socket?.close();
  if (server?.exitCode === null && server.signalCode === null) {
    const stopped = NodeEvents.once(server, "exit");
    server.kill();
    await stopped;
  }
  await NodeFSP.rm(base, { recursive: true, force: true, maxRetries: 4 });
}
