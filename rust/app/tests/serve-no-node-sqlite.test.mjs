import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { mkdtempSync, rmSync } from "node:fs";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { setTimeout } from "node:timers/promises";
import { fileURLToPath } from "node:url";

const cli = resolve(process.argv[2]);
const home = mkdtempSync(join(tmpdir(), "t3-native-serve-"));
const repository = fileURLToPath(new URL("../../../", import.meta.url));
const reservation = createServer().listen(0, "127.0.0.1");
await once(reservation, "listening");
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
  CODEX_HOME: join(home, "codex"),
  XDG_CONFIG_HOME: join(home, "config"),
  XDG_DATA_HOME: join(home, "data"),
  XDG_STATE_HOME: join(home, "state"),
  T3CODE_HOME: home,
  T3CODE_RUST_SQLITE_WORKER: cli,
  T3CODE_RUST_MIGRATOR: cli,
  T3CODE_RUST_OWNERSHIP: cli,
  T3CODE_RUST_V1_SNAPSHOT_CLI: cli,
  T3CODE_RUST_CLI: cli,
  NODE_OPTIONS: "--import=" + new URL("./forbid-node-sqlite.mjs", import.meta.url).href,
});
const child = spawn(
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
const exit = once(child, "close");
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
    await setTimeout(250);
  }
  assert.ok(session, "Source server failed to return a session.\n" + output);
  assert.equal(session.authenticated, false);
} finally {
  if (child.exitCode === null) child.kill("SIGTERM");
  await exit;
  rmSync(home, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 });
}
