import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodePath from "node:path";

const installer = JSON.parse(
  NodeFS.readFileSync(new URL("../tauri.rust-bundle.conf.json", import.meta.url), "utf8"),
);
NodeAssert.equal(
  installer.bundle.resources["../server/dist-exe/cursor-sdk-worker/"],
  "cursor-sdk-worker/",
  "The standalone installer must ship the Cursor SDK worker and runtime dependencies",
);

const [worker, probe] = process.argv.slice(2);
NodeAssert.ok(
  worker,
  "Pass a built Node server entry or packaged t3.exe and optionally the Rust unit test executable",
);
const entry = NodePath.resolve(worker);
const isScript = /\.(?:ts|mjs|cjs|js)$/.test(entry);
if (!isScript) {
  NodeAssert.equal(
    JSON.parse(
      NodeFS.readFileSync(
        NodePath.join(NodePath.dirname(entry), "node_modules/@cursor/sdk/package.json"),
        "utf8",
      ),
    ).name,
    "@cursor/sdk",
  );
}

function run(command, args) {
  const result = NodeChildProcess.spawnSync(command, args, {
    cwd: NodePath.dirname(entry),
    input: '{"id":1,"type":"close"}\n',
    encoding: "utf8",
    timeout: 30_000,
    windowsHide: true,
    env: {
      ...process.env,
      CURSOR_API_KEY: "",
      T3CODE_CURSOR_SDK_WORKER: entry,
      HTTP_PROXY: "http://127.0.0.1:1",
      HTTPS_PROXY: "http://127.0.0.1:1",
    },
  });
  NodeAssert.ifError(result.error);
  NodeAssert.equal(result.status, 0, result.stderr || result.stdout);
  return result.stdout.trim();
}

const response = JSON.parse(
  run(isScript ? process.execPath : entry, [...(isScript ? [entry] : []), "__cursor-sdk-worker"]),
);
NodeAssert.deepEqual(response, { type: "response", id: 1, ok: true, result: null });
if (probe) {
  const output = run(NodePath.resolve(probe), [
    "--ignored",
    "--exact",
    "provider_run::cursor::tests::real_sdk_worker_closes_without_a_session",
    "--nocapture",
  ]);
  const frame = output.split(/\r?\n/).find((line) => line.startsWith("SDK_FRAME="));
  NodeAssert.ok(frame, output);
  NodeAssert.deepEqual(JSON.parse(frame.slice("SDK_FRAME=".length)), response);
}
console.log(JSON.stringify(response));
