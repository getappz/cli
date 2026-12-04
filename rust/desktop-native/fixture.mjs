import * as NodeChildProcess from "node:child_process";
import * as NodeCrypto from "node:crypto";
import * as NodeEvents from "node:events";
import * as NodeFSP from "node:fs/promises";
import * as NodeFS from "node:fs";
import * as NodeNet from "node:net";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeTimersPromises from "node:timers/promises";
import * as NodeURL from "node:url";
const { spawn, spawnSync } = NodeChildProcess;
const { randomUUID: id } = NodeCrypto;
const { once } = NodeEvents;
const { mkdtemp, mkdir, writeFile } = NodeFSP;
const { existsSync } = NodeFS;
const { createServer } = NodeNet;
const { tmpdir } = NodeOS;
const { join, resolve } = NodePath;
const { setTimeout: sleep } = NodeTimersPromises;
const { fileURLToPath } = NodeURL;

const root = fileURLToPath(new URL("../../", import.meta.url));
export async function startFixture({ initialSettings } = {}) {
  const home = await mkdtemp(join(tmpdir(), "t3-native-"));
  const cwd = join(home, "project");
  await mkdir(cwd);
  if (initialSettings) {
    const userdata = join(home, "userdata");
    await mkdir(userdata, { recursive: true });
    await writeFile(join(userdata, "settings.json"), JSON.stringify(initialSettings), {
      flag: "wx",
    });
  }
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
  return { origin, credential, cwd, port, home, stop };
}

export async function seedFixture(rpc, post, cwd) {
  const projectId = id(),
    threadId = id();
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
  return threadId;
}
