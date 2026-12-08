import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { on, once } from "node:events";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";

const args = process.argv.slice(2);
const binary = args[0] === "--native" ? resolve(args.splice(0, 2)[1]) : null;
const [scenario] = args;
assert.ok(
  [
    "defaults",
    "config-settings",
    "clone-layout",
    "corrupt-file",
    "thread-tags",
    "update-response",
    "provider-mutation",
    "access-denied",
    "script-denied",
    "reset-file",
  ].includes(scenario),
);
const repo = fileURLToPath(new URL("../../../", import.meta.url));
const original = join(repo, "apps/server/src/bin.ts");
const base = await mkdtemp(join(tmpdir(), "t3-settings-parity-"));
const settingsPath = join(base, "userdata", "settings.json");
let server;
let socket;
try {
  const portReservation = createServer().listen(0, "127.0.0.1");
  await once(portReservation, "listening");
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
  await mkdir(join(base, "userdata"));
  if (scenario === "corrupt-file") await writeFile(settingsPath, "[]\n");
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
  server = spawn(binary ?? process.execPath, binary ? flags : [original, ...flags], {
    cwd: repo,
    env,
    stdio: ["ignore", "pipe", "pipe"],
    windowsHide: true,
  });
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
    assert.ok(
      server.exitCode === null && server.signalCode === null && Date.now() < deadline,
      logs || `Server did not start (status ${server.exitCode}, signal ${server.signalCode})`,
    );
    await delay(100);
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
  const pairing = execFileSync(binary ?? process.execPath, binary ? pair : [original, ...pair], {
    cwd: repo,
    encoding: "utf8",
    env,
    timeout: 60_000,
    windowsHide: true,
  });
  const credential = /^Token: (.+)$/m.exec(pairing)?.[1];
  assert.ok(credential);
  const session = await fetch(`${origin}/api/auth/browser-session`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ credential }),
  });
  assert.equal(session.status, 200);
  const cookie = session.headers.getSetCookie()[0].split(";")[0];
  await session.body.cancel();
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

  let request = 0;
  async function rpc(tag, payload, keys) {
    const id = String(++request);
    const messages = on(socket, "message", { signal: AbortSignal.timeout(15_000) });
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
  } else if (scenario === "corrupt-file") {
    result = {
      update: await update({ ghqCloneLayout: true }),
      file: await readFile(settingsPath, "utf8"),
    };
  } else if (scenario === "update-response") {
    result = await rpc("server.updateSettings", { patch: { ghqCloneLayout: true } });
  } else if (scenario === "provider-mutation") {
    result = await rpc(
      "server.updateSettings",
      {
        patch: {},
        providerInstanceMutation: {
          operation: "upsert",
          instanceId: "fixture",
          instance: { driver: "codex", enabled: false, displayName: "Fixture" },
        },
      },
      ["providerInstances"],
    );
  } else if (scenario === "access-denied") {
    result = await update({ requireConnectDeviceApproval: true });
  } else if (scenario === "script-denied") {
    result = await update({ defaultProjectScripts: [] });
  } else if (scenario === "reset-file") {
    await update({ ghqCloneLayout: true });
    await update({ ghqCloneLayout: false });
    result = JSON.parse(await readFile(settingsPath, "utf8"));
  }
  console.log(JSON.stringify(result).replaceAll(JSON.stringify(base).slice(1, -1), "<BASE>"));
} finally {
  socket?.close();
  if (server?.exitCode === null && server.signalCode === null) {
    const stopped = once(server, "exit");
    server.kill();
    await stopped;
  }
  await rm(base, { recursive: true, force: true, maxRetries: 4 });
}
