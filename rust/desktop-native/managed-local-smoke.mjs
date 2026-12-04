import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeEvents from "node:events";
import * as NodeFSP from "node:fs/promises";
import * as NodeNet from "node:net";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeReadline from "node:readline";
import * as NodeURL from "node:url";
const assert = NodeAssert;
const home = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-managed-native-"));
const args = process.argv.slice(2);
assert.ok(!args.length || (args.length === 2 && args[0] === "--bundled-runtime"));
const script = args.length
  ? NodePath.resolve(args[1])
  : NodeURL.fileURLToPath(new URL("./backend.mjs", import.meta.url));
const node = args.length
  // oxlint-disable-next-line t3code/no-global-process-runtime -- This relocation check launches the host-specific bundled interpreter.
  ? NodePath.join(NodePath.dirname(script), NodeOS.platform() === "win32" ? "node.exe" : "node")
  : process.execPath;
const env = { ...process.env, T3_NATIVE_PROFILE_DIR: home };
delete env.T3_NATIVE_SERVER_URL;
delete env.T3_NATIVE_SESSION_TOKEN;

const marker = "native-project-managed-smoke";
async function launch(firstLaunch) {
  const child = NodeChildProcess.spawn(node, [script], {
    cwd: NodePath.dirname(script),
    env,
    windowsHide: true,
    stdio: ["pipe", "pipe", "inherit"],
  });
  const exited = NodeEvents.once(child, "exit");
  const timeout = setTimeout(() => child.stdin.end(), 150000);
  let port, directory;
  try {
    for await (const line of NodeReadline.createInterface({ input: child.stdout })) {
      const event = JSON.parse(line);
      if (event.type === "error") throw Error(event.value);
      if (event.type === "ready") {
        assert.equal(event.value.mode, "local");
        assert.equal(event.value.canUpload, true);
        port = Number(new URL(event.value.origin).port);
        assert.ok(port > 0);
      }
      if (event.type === "workspace" && !directory) {
        directory = event.value;
        assert.deepEqual(directory.threads, []);
        assert.equal(directory.selectedThreadId, null);
        if (!firstLaunch) {
          assert.ok(
            directory.projects.some((project) => project.id === marker),
            "persisted project survived relaunch",
          );
          break;
        }
        assert.deepEqual(directory.projects, []);
        child.stdin.write(
          JSON.stringify({
            type: "openProject",
            value: { path: NodePath.join(home, "test-project"), requestId: "managed-smoke" },
          }) + "\n",
        );
      } else if (event.type === "projectOpened") {
        assert.equal(event.value.projectId, marker, event.value.error);
        break;
      }
    }
    assert.ok(directory, "managed server did not publish a workspace");
  } finally {
    clearTimeout(timeout);
    child.stdin.end();
    await exited;
  }
  assert.deepEqual(await exited, [0, null]);
  const socket = NodeNet.createConnection(port, "127.0.0.1");
  try {
    await assert.rejects(NodeEvents.once(socket, "connect"), { code: "ECONNREFUSED" });
  } finally {
    socket.destroy();
  }
}
await launch(true);
await launch(false);
console.log(
  "PASS: native launch, desktop owner proof and bearer, empty initial profile, persisted project, clean shutdown and relaunch.",
);
