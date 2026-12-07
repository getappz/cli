import * as NodeEvents from "node:events";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";
import * as NodeNet from "node:net";
import * as NodeTimersPromises from "node:timers/promises";
import * as NodeURL from "node:url";

const host = "127.0.0.1";
const testToken = process.env.T3CODE_MIGRATION_WS_TEST_TOKEN;
const testDevUrl = "http://127.0.0.1:1/dev?source=fixture#ignored";

const printConfig = (value) =>
  new Promise((resolve, reject) =>
    process.stdout.write(JSON.stringify(value), (error) => (error ? reject(error) : resolve())),
  );

if (process.argv[2] === "--print-browser-config") {
  const configuredUrl = testToken ? testDevUrl : process.env.VITE_DEV_SERVER_URL;
  const devUrl = configuredUrl === undefined ? undefined : new URL(configuredUrl);
  const { browserDevOrigins, browserDevRedirectConfig, parseDevAllowedOrigins } =
    await import("../../apps/server/src/httpCors.ts");
  const origins =
    devUrl === undefined
      ? []
      : browserDevOrigins(
          devUrl.origin,
          parseDevAllowedOrigins(process.env.T3CODE_DEV_ALLOWED_ORIGINS ?? ""),
        );
  await printConfig({ origins, ...browserDevRedirectConfig(devUrl) });
  process.exit(0);
}

if (process.argv[2] === "--print-static-build") {
  const { describePackagedBuild } = await import("../../apps/server/src/assets/buildManifest.ts");
  await printConfig(await describePackagedBuild());
  process.exit(0);
}

const replayPort = Number(process.argv[2]);
if (!Number.isInteger(replayPort) || replayPort < 1 || replayPort > 65535) {
  throw new Error("Pass the Rust Anything replay port as the first argument.");
}

const stateRoot = new URL("../../.t3/migration-http-runs/", import.meta.url);
NodeFS.mkdirSync(stateRoot, { recursive: true });
process.env.T3CODE_HOME = NodeFS.mkdtempSync(NodeURL.fileURLToPath(new URL("run-", stateRoot)));
process.env.T3CODE_ENVIRONMENT_LABEL = "Migration baseline";

const reservation = NodeNet.createServer().listen(0, host);
await NodeEvents.once(reservation, "listening");
const { port } = reservation.address();
reservation.close();
await NodeEvents.once(reservation, "close");

const args = ["serve", "--host", host, "--port", String(port), "--no-browser"];
const configFile = process.env.T3CODE_MIGRATION_SESSION_CONFIG_FILE;
if (configFile && process.env.T3CODE_BOOTSTRAP_FD === undefined) {
  NodeFS.writeFileSync(
    configFile,
    JSON.stringify({
      mode: process.env.T3CODE_MODE ?? "web",
      host,
      port,
      stateDir: NodePath.join(process.env.T3CODE_HOME, "userdata"),
      development: Boolean(testToken) || process.env.VITE_DEV_SERVER_URL !== undefined,
    }),
  );
}
if (testToken) {
  process.env.T3CODE_DEV_AUTH_TOKEN = testToken;
  args.push("--dev-url", testDevUrl);
}
process.argv.splice(2, process.argv.length, ...args);
const { runCliCommand } = await import("../../apps/server/src/binMain.ts");
await runCliCommand();

// Rust Anything starts requests when TCP opens. T3 can answer 503 while it migrates SQLite.
const deadline = Date.now() + 150_000;
let ready = false;
while (!ready && Date.now() < deadline) {
  const response = await fetch(`http://${host}:${port}/.well-known/t3/environment`, {
    signal: AbortSignal.timeout(1_000),
  }).catch(() => undefined);
  ready = response?.ok === true;
  await response?.body?.cancel();
  if (!ready) await NodeTimersPromises.setTimeout(100);
}
if (!ready) throw new Error("T3 Code did not finish starting within 150 seconds.");

const proxy = NodeNet.createServer((client) => {
  const backend = NodeNet.createConnection(port, host);
  client.on("error", () => backend.destroy());
  backend.on("error", () => client.destroy());
  client.pipe(backend).pipe(client);
});
proxy.listen(replayPort, host);
await NodeEvents.once(proxy, "listening");

// Windows can terminate the replay launcher before its child cleanup runs.
const parentPid = process.ppid;
setInterval(() => {
  try {
    process.kill(parentPid, 0);
  } catch (error) {
    if (error.code === "ESRCH") process.exit();
  }
}, 1_000).unref();
