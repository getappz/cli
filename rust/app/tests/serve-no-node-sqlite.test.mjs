import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeEvents from "node:events";
import * as NodeFS from "node:fs";
import * as NodeNet from "node:net";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeTimersPromises from "node:timers/promises";
import * as NodeURL from "node:url";

const cli = NodePath.resolve(process.argv[2]);
const home = NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "t3-native-serve-"));
const repository = NodeURL.fileURLToPath(new URL("../../../", import.meta.url));
const reservation = NodeNet.createServer().listen(0, "127.0.0.1");
await NodeEvents.once(reservation, "listening");
const port = reservation.address().port;
await new Promise((done) => reservation.close(done));
const env = Object.fromEntries(
  Object.entries(process.env).filter(([key]) =>
    [
      "PATH",
      "SYSTEMROOT",
      "WINDIR",
      "COMSPEC",
      "PATHEXT",
      "TMP",
      "TEMP",
      "LANG",
      "LC_ALL",
    ].includes(key.toUpperCase()),
  ),
);
Object.assign(env, {
  HOME: home,
  USERPROFILE: home,
  APPDATA: home,
  LOCALAPPDATA: home,
  CODEX_HOME: NodePath.join(home, "codex"),
  XDG_CONFIG_HOME: NodePath.join(home, "config"),
  XDG_DATA_HOME: NodePath.join(home, "data"),
  XDG_STATE_HOME: NodePath.join(home, "state"),
  T3CODE_HOME: home,
  T3CODE_RUST_SQLITE_WORKER: cli,
  T3CODE_RUST_MIGRATOR: cli,
  T3CODE_RUST_OWNERSHIP: cli,
  T3CODE_RUST_V1_SNAPSHOT_CLI: cli,
  T3CODE_RUST_CLI: cli,
  NODE_OPTIONS: "--import=" + new URL("./forbid-node-sqlite.mjs", import.meta.url).href,
});
const child = NodeChildProcess.spawn(
  process.execPath,
  [
    "apps/server/src/bin.ts",
    "serve",
    "--no-browser",
    "--port",
    String(port),
    "--host",
    "127.0.0.1",
  ],
  { cwd: repository, env, stdio: ["ignore", "pipe", "pipe"], windowsHide: true },
);
const exit = NodeEvents.once(child, "close");
let output = "";
for (const pipe of [child.stdout, child.stderr])
  pipe.on("data", (chunk) => {
    output = (output + chunk.toString()).slice(-12000);
  });
try {
  const deadline = Date.now() + 90_000;
  let session;
  while (Date.now() < deadline && child.exitCode === null) {
    try {
      const response = await fetch(`http://127.0.0.1:${port}/api/auth/session`, {
        signal: AbortSignal.timeout(2500),
      });
      if (response.status === 200) {
        session = await response.json();
        break;
      }
    } catch {}
    await NodeTimersPromises.setTimeout(250);
  }
  NodeAssert.default.ok(session, "Source server failed to return a session.\n" + output);
  NodeAssert.default.equal(session.authenticated, false);
} finally {
  if (child.exitCode === null) child.kill("SIGTERM");
  await exit;
  NodeFS.rmSync(home, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 });
}
