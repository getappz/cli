import * as NodeChildProcess from "node:child_process";
import * as NodeCrypto from "node:crypto";
import * as NodeEvents from "node:events";
import * as NodeFSP from "node:fs/promises";
import * as NodeFS from "node:fs";
import * as NodeNet from "node:net";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeReadline from "node:readline";
import * as NodeTimersPromises from "node:timers/promises";
import * as NodeURL from "node:url";
const { spawn, spawnSync } = NodeChildProcess;
const { randomUUID: id } = NodeCrypto;
const { once } = NodeEvents;
const { mkdtemp, mkdir } = NodeFSP;
const { existsSync } = NodeFS;
const { createServer } = NodeNet;
const { tmpdir } = NodeOS;
const { join, resolve } = NodePath;
const { createInterface } = NodeReadline;
const { setTimeout: sleep } = NodeTimersPromises;
const { fileURLToPath } = NodeURL;

const root = fileURLToPath(new URL("../../", import.meta.url));
const home = await mkdtemp(join(tmpdir(), "t3-native-"));
const cwd = join(home, "project");
await mkdir(cwd);
const reservation = createServer().listen(0, "127.0.0.1");
await once(reservation, "listening");
const port = reservation.address().port;
await new Promise((resolve) => reservation.close(resolve));
const origin = "http://127.0.0.1:" + port;
const credential = id();
const entry = existsSync(resolve(root, "apps/server/dist/bin.mjs"))
  ? "apps/server/dist/bin.mjs"
  : "apps/server/src/bin.ts";
const server = spawn(
  process.execPath,
  [
    entry,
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
  ],
  {
    cwd: root,
    windowsHide: true,
    stdio: ["ignore", "ignore", "inherit"],
    env: { ...process.env, T3CODE_HOME: home, T3CODE_DEV_AUTH_TOKEN: credential },
  },
);
function stop() {
  if (server.exitCode !== null || server.signalCode !== null) return;
  // oxlint-disable-next-line t3code/no-global-process-runtime -- This standalone sidecar owns OS-specific child-tree teardown before the Effect runtime starts.
  if (NodeOS.platform() === "win32")
    spawnSync("taskkill", ["/PID", String(server.pid), "/T", "/F"], {
      windowsHide: true,
      stdio: "ignore",
    });
  else server.kill();
}
process.on("exit", stop);
for (const sig of ["SIGINT", "SIGTERM"]) process.once(sig, () => process.exit(0));
process.stdout.on("error", () => process.exit(1));
const emit = (type, value) => process.stdout.write(JSON.stringify({ type, value }) + "\n");
const lines = createInterface({ input: process.stdin });
lines.on("close", () => process.exit());
const projectId = id(),
  threadId = id(),
  terminalId = id();
const terminal = { threadId, terminalId };
let cookie;
async function post(path, body) {
  const res = await fetch(origin + path, {
    method: "POST",
    headers: { "content-type": "application/json", ...(cookie ? { cookie } : {}) },
    body: JSON.stringify(body),
    signal: AbortSignal.timeout(15000),
  });
  if (!res.ok) throw Error(path + " returned " + res.status + " " + (await res.text()));
  return res;
}
try {
  let ready = false;
  for (let i = 0; i < 400 && !ready; i++) {
    if (server.exitCode !== null) throw Error("Server exited " + server.exitCode);
    ready = await fetch(origin + "/.well-known/t3/environment", {
      signal: AbortSignal.timeout(1000),
    }).then(
      (r) => r.ok,
      () => false,
    );
    if (!ready) await sleep(250);
  }
  if (!ready) throw Error("Server startup timed out");
  const auth = await post("/api/auth/browser-session", { credential });
  cookie = auth.headers
    .getSetCookie()
    .find((c) => c.startsWith("t3_dev_session_"))
    ?.split(";")[0];
  if (!cookie) throw Error("Session cookie missing");
  const { ticket } = await (await post("/api/auth/websocket-ticket/rpc", {})).json();
  const ws = new WebSocket(
    origin.replace("http:", "ws:") +
      "/ws?orchestrationProtocol=2&wsTicket=" +
      encodeURIComponent(ticket),
  );
  await once(ws, "open");
  const pending = new Map();
  let seq = 0;
  function rpc(tag, payload, chunk) {
    const requestId = String(++seq);
    const done = new Promise((resolve, reject) =>
      pending.set(requestId, { resolve, reject, chunk }),
    );
    ws.send(JSON.stringify({ _tag: "Request", id: requestId, tag, payload, headers: [] }));
    return done;
  }
  ws.onmessage = ({ data }) => {
    const msg = JSON.parse(data);
    const call = pending.get(msg.requestId);
    if (!call) return;
    if (msg._tag === "Chunk") {
      msg.values.forEach((value) => call.chunk?.(value));
      ws.send(JSON.stringify({ _tag: "Ack", requestId: msg.requestId }));
    }
    if (msg._tag === "Exit") {
      pending.delete(msg.requestId);
      if (msg.exit._tag === "Success") call.resolve(msg.exit.value);
      else call.reject(Error(JSON.stringify(msg.exit)));
    }
  };
  ws.onclose = () => {
    for (const p of pending.values()) p.reject(Error("Disconnected"));
    pending.clear();
  };
  const instanceId = "native-replay";
  await rpc("server.updateSettings", {
    patch: {},
    providerInstanceMutation: {
      operation: "upsert",
      instanceId,
      instance: {
        driver: "acpRegistry",
        displayName: "Replay",
        enabled: true,
        config: {
          source: "local",
          commandPath: process.execPath,
          commandArgs: [resolve(root, "apps/server/scripts/dev-replay-agent.ts")],
        },
      },
    },
  });
  await post("/api/projects/mutate", {
    type: "project.create",
    commandId: id(),
    projectId,
    title: "Desktop fixture",
    workspaceRoot: cwd,
  });
  await rpc("orchestration.launchThread", {
    threadId,
    projectId,
    commandId: id(),
    title: "Native session",
    modelSelection: { instanceId, model: "showcase" },
    runtimeMode: "full-access",
    interactionMode: "default",
    workspaceStrategy: { type: "root" },
  });
  let refreshing = false,
    dirty = false;
  async function refresh() {
    dirty = true;
    if (refreshing) return;
    refreshing = true;
    try {
      while (dirty) {
        dirty = false;
        const p = await rpc("orchestration.getThreadProjection", { threadId });
        emit(
          "chat",
          p.messages.map(({ role, text }) => ({ role, text })),
        );
      }
    } finally {
      refreshing = false;
    }
  }
  const report = (err) => emit("error", String(err));
  rpc("orchestration.subscribeThread", { threadId }, () => refresh().catch(report)).catch(report);
  async function command({ type, value }) {
    switch (type) {
      case "send":
        return rpc("orchestration.dispatchCommand", {
          type: "message.dispatch",
          commandId: id(),
          threadId,
          messageId: id(),
          text: value,
          attachments: [],
          dispatchMode: { type: "queue_after_active" },
          createdBy: "user",
          creationSource: "server",
        });
      case "open":
        return rpc("terminal.attach", { ...terminal, cwd, ...value }, (e) => {
          if (e.type === "snapshot") emit("snapshot", e.snapshot.history);
          else if (e.type === "output") emit("output", e.data);
          else if (e.type === "error") report(e.message);
          else if (e.type === "closed" || e.type === "exited") emit("closed", null);
        });
      case "write":
        return rpc("terminal.write", { ...terminal, data: value });
      case "resize":
        await rpc("terminal.resize", { ...terminal, ...value });
        return emit("resized", value);
      case "close":
        await rpc("terminal.close", terminal);
        return emit("closed", null);
    }
  }
  lines.on("line", (line) => {
    try {
      command(JSON.parse(line)).catch(report);
    } catch (e) {
      report(e);
    }
  });
  emit("ready", { port, home });
} catch (e) {
  emit("error", String(e));
  process.exitCode = 1;
  lines.close();
}
