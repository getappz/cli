import * as NodeChildProcess from "node:child_process";
import * as NodeCrypto from "node:crypto";
import * as NodeEvents from "node:events";
import * as NodeFS from "node:fs";
import * as NodeNet from "node:net";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeTimersPromises from "node:timers/promises";
import * as NodeURL from "node:url";

const { createHmac, randomBytes, timingSafeEqual } = NodeCrypto;
const { setTimeout: sleep } = NodeTimersPromises;
export function serverPaths(url) {
  return {
    packaged: NodeURL.fileURLToPath(new URL("./server/apps/server/dist/bin.mjs", url)),
    source: NodeURL.fileURLToPath(new URL("../../apps/server/dist/bin.mjs", url)),
  };
}

// Wire-compatible with packages/shared/src/{desktopReadinessProof,desktopBootstrapToken}.ts.
function token(secret, now = Date.now()) {
  return createHmac("sha256", secret)
    .update("t3-desktop-bootstrap:" + Math.floor(now / (12 * 60 * 60 * 1000)))
    .digest("hex");
}
export function makeBootstrap(port, t3Home) {
  const secret = randomBytes(32).toString("hex");
  return {
    mode: "desktop",
    noBrowser: true,
    host: "127.0.0.1",
    port,
    t3Home,
    desktopBootstrapToken: token(secret),
    desktopBootstrapSecret: secret,
    desktopReadinessSecret: randomBytes(32).toString("hex"),
    desktopAppUpdate: false,
    tailscaleServeEnabled: false,
    tailscaleServePort: 443,
  };
}

export function childEnvironment(env) {
  const result = { ...env };
  for (const name of [
    "T3_NATIVE_SERVER_URL",
    "T3_NATIVE_SESSION_TOKEN",
    "T3CODE_DEV_AUTH_TOKEN",
    "T3CODE_DEV_URL",
    "T3CODE_HOST",
    "T3CODE_PORT",
    "T3CODE_MODE",
    "T3CODE_HOME",
    "T3CODE_NO_BROWSER",
    "T3CODE_DESKTOP_WS_URL",
    "T3CODE_DESKTOP_LAN_HOST",
    "T3CODE_DESKTOP_HTTPS_ENDPOINTS",
    "T3CODE_TAILSCALE_SERVE",
    "T3CODE_TAILSCALE_SERVE_PORT",
    "T3CODE_BOOTSTRAP_FD",
    "T3CODE_RUST_HTTP_FRONTEND_PARENT_PID",
  ])
    delete result[name];
  // The server uses this explicit PID on Windows if the bridge exits unexpectedly.
  result.T3CODE_RUST_HTTP_FRONTEND_PARENT_PID = String(process.pid);
  return result;
}

async function availablePort() {
  const server = NodeNet.createServer().listen(0, "127.0.0.1");
  await NodeEvents.once(server, "listening");
  const { port } = server.address();
  await new Promise((resolve, reject) => server.close((err) => (err ? reject(err) : resolve())));
  return port;
}

export async function bootstrapLocalSession(origin, bootstrap, transport, exitReason) {
  const deadline = Date.now() + 120000;
  while (Date.now() < deadline) {
    const stopped = exitReason();
    if (stopped) throw Error(stopped);
    const challenge = randomBytes(24).toString("hex");
    let ready;
    try {
      ready = await transport(
        new URL("/.well-known/t3/desktop-readiness?challenge=" + challenge, origin),
        {
          redirect: "error",
          signal: AbortSignal.timeout(1500),
        },
      );
    } catch {
      await sleep(200);
      continue;
    }
    if (!ready.ok) {
      await sleep(200);
      continue;
    }
    const expected = createHmac("sha256", bootstrap.desktopReadinessSecret)
      .update("t3-desktop-readiness:" + challenge)
      .digest();
    const proof = (await ready.text()).trim();
    if (!/^[\da-f]{64}$/u.test(proof) || !timingSafeEqual(expected, Buffer.from(proof, "hex")))
      throw Error("The local server did not prove its launch identity.");
    const params = new URLSearchParams({
      grant_type: "urn:ietf:params:oauth:grant-type:token-exchange",
      subject_token: token(bootstrap.desktopBootstrapSecret),
      subject_token_type: "urn:t3:params:oauth:token-type:environment-bootstrap",
      requested_token_type: "urn:ietf:params:oauth:token-type:access_token",
      client_device_type: "desktop",
      client_label: "T3 Code Desktop",
    });
    let exchange;
    try {
      exchange = await transport(new URL("/oauth/token", origin), {
        method: "POST",
        body: params,
        redirect: "error",
        signal: AbortSignal.timeout(10000),
      });
    } catch {
      await sleep(500);
      continue;
    }
    if ([502, 503, 504].includes(exchange.status)) {
      await sleep(500);
      continue;
    }
    if (!exchange.ok) throw Error("The local desktop authorization was refused.");
    const session = await exchange.json().catch(() => {
      throw Error("The local server returned an invalid session.");
    });
    if (
      session?.token_type !== "Bearer" ||
      typeof session.access_token !== "string" ||
      !/^[!-~]+$/u.test(session.access_token)
    )
      throw Error("The local server returned an invalid session.");
    return { authorization: "Bearer " + session.access_token };
  }
  throw Error("The local server did not become ready in time.");
}

export async function startManagedLocal(setStop) {
  const paths = serverPaths(import.meta.url);
  const packaged =
    NodePath.basename(NodePath.dirname(NodeURL.fileURLToPath(import.meta.url))) ===
    "desktop-runtime";
  const entry = packaged ? paths.packaged : paths.source;
  if (!NodeFS.existsSync(entry))
    throw Error(
      "The compiled local server is missing. Build the server or repair this desktop installation.",
    );
  const home = NodePath.resolve(
    process.env.T3_NATIVE_PROFILE_DIR?.trim() ||
      process.env.T3CODE_HOME?.trim() ||
      NodePath.join(NodeOS.homedir(), ".t3"),
  );
  const port = await availablePort();
  const bootstrap = makeBootstrap(port, home);
  const origin = "http://127.0.0.1:" + port;
  const child = NodeChildProcess.spawn(process.execPath, [entry, "--bootstrap-fd", "3"], {
    cwd: NodePath.resolve(NodePath.dirname(entry), ".."),
    env: childEnvironment(process.env),
    windowsHide: true,
    stdio: ["ignore", "ignore", "ignore", "pipe"],
  });
  let status, stopping;
  const ended = new Promise((resolve) => child.once("close", resolve));
  const running = () => child.pid && child.exitCode === null && child.signalCode === null;
  child.once("error", () => {
    status = "The local server process could not start.";
  });
  child.once("exit", (code) => {
    status =
      code === 78
        ? "This T3 profile already belongs to a running server. Close that instance or connect to it."
        : code === 77
          ? "The server was refused by the managed policy."
          : "The local server stopped.";
  });
  // The host may synchronously exit before an asynchronous shutdown completes.
  function force() {
    if (!running()) return;
    // oxlint-disable-next-line t3code/no-global-process-runtime -- This standalone launcher owns child-tree cleanup on Windows.
    if (NodeOS.platform() === "win32") {
      const result = NodeChildProcess.spawnSync(
        "taskkill",
        ["/PID", String(child.pid), "/T", "/F"],
        {
          windowsHide: true,
          stdio: "ignore",
          timeout: 5000,
        },
      );
      if (result.status !== 0 && running()) child.kill();
    } else child.kill("SIGKILL");
  }
  async function stop() {
    if (!running()) return;
    stopping ??= (async () => {
      // oxlint-disable-next-line t3code/no-global-process-runtime -- The Windows host must terminate the owned process tree.
      if (NodeOS.platform() === "win32") force();
      else child.kill("SIGTERM");
      await Promise.race([ended, sleep(5000, undefined, { ref: false })]);
      if (running()) {
        force();
        await Promise.race([ended, sleep(1000, undefined, { ref: false })]);
      }
    })();
    await stopping;
  }
  process.once("exit", force);
  void ended.then(() => process.off("exit", force));
  setStop(stop);
  child.stdio[3].on("error", () => {
    status ??= "The local server did not accept its bootstrap configuration.";
  });
  child.stdio[3].end(JSON.stringify(bootstrap) + "\n");
  try {
    const headers = await bootstrapLocalSession(origin, bootstrap, fetch, () => status);
    return { origin, headers, home };
  } catch (error) {
    await stop();
    throw error;
  }
}
