import * as NodeChildProcess from "node:child_process";
import * as NodeModule from "node:module";
import * as NodePath from "node:path";
import * as NodeURL from "node:url";

const nativeCli = NodePath.resolve(process.argv[2]);
const server = new URL("../../../apps/server/", import.meta.url);
const serverRequire = NodeModule.createRequire(new URL("package.json", server));
const viteRequire = NodeModule.createRequire(serverRequire.resolve("vite-plus/package.json"));
const vitest = NodePath.join(
  NodePath.dirname(viteRequire.resolve("vitest/package.json")),
  "vitest.mjs",
);
const guard = new URL("./forbid-node-sqlite.mjs", import.meta.url);

for (const native of [false, true]) {
  const env = { ...process.env };
  delete env.T3_TEST_NATIVE_REPLAY;
  if (native) {
    env.T3_TEST_NATIVE_REPLAY = nativeCli;
    env.NODE_OPTIONS = [env.NODE_OPTIONS, "--import=" + guard.href].filter(Boolean).join(" ");
  }
  const result = NodeChildProcess.spawnSync(
    process.execPath,
    [
      vitest,
      "run",
      "src/persistence/OrchestrationEventStore.test.ts",
      "src/persistence/OrchestrationEventStore.sequence.test.ts",
    ],
    { cwd: NodeURL.fileURLToPath(server), env, stdio: "inherit" },
  );
  if (result.error) throw result.error;
  if (result.status !== 0) process.exit(result.status ?? 1);
}
