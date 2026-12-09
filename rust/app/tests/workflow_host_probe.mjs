import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeFSP from "node:fs/promises";
import * as NodeModule from "node:module";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeURL from "node:url";
import { build } from "vite-plus";

const entry = NodeURL.fileURLToPath(new URL("./workflow_host/runtime.mjs", import.meta.url));
const app = NodeURL.fileURLToPath(
  new URL("../../../apps/server/src/workflows/api.ts", import.meta.url),
);
const result = await build({
  configFile: false,
  logLevel: "error",
  build: {
    target: "esnext",
    minify: false,
    write: false,
    lib: { entry, formats: ["es"] },
    rolldownOptions: { external: NodeModule.isBuiltin },
  },
  plugins: [
    {
      name: "resolve-pinned-effect-from-server",
      resolveId(id) {
        if (id.startsWith("effect/")) return this.resolve(id, app, { skipSelf: true });
      },
    },
  ],
});
const chunks = [result]
  .flat()
  .flatMap(({ output }) => output ?? [])
  .filter(({ type }) => type === "chunk");
const externals = [
  ...new Set(chunks.flatMap(({ imports, dynamicImports }) => [...imports, ...dynamicImports])),
].sort();
NodeAssert.deepEqual(externals, [], "The embedded workflow bundle needs host imports");
NodeAssert.deepEqual(chunks.length, 1);

const directory = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-workflow-host-"));
try {
  const bundle = NodePath.join(directory, "runtime.mjs");
  const definition = NodePath.join(directory, "definition.ts");
  await NodeFSP.writeFile(bundle, chunks[0].code);
  await NodeFSP.writeFile(
    NodePath.join(directory, "helper.ts"),
    'export const marker: string = "imported";\n',
  );
  await NodeFSP.writeFile(
    definition,
    `import { marker } from "./helper.ts";
const { suffix } = await import("./suffix.ts");
export default T3.workflow("probe", {
  version: 1,
  payload: Schema.Struct({ name: Schema.String }),
  returns: Schema.String,
  onEnd: (_input, end) => T3.store.entry("host/cleanup", Schema.String).set(end.outcome),
}, Effect.fn(function* (input: { name: string }) {
  return yield* T3.step("prepare", { returns: Schema.String },
    Effect.succeed(marker + ":" + input.name + suffix));
}));
`,
  );
  await NodeFSP.writeFile(
    NodePath.join(directory, "suffix.ts"),
    'export const suffix: string = ":dynamic";\n',
  );
  const args = process.argv[2]
    ? [bundle, definition]
    : [
        "run",
        "--quiet",
        "--locked",
        "--manifest-path",
        NodeURL.fileURLToPath(new URL("./workflow_host/Cargo.toml", import.meta.url)),
        "--target-dir",
        NodeURL.fileURLToPath(new URL("../target/workflow-host", import.meta.url)),
        "--",
        bundle,
        definition,
      ];
  const result = NodeChildProcess.spawnSync(process.argv[2] || "cargo", args, {
    encoding: "utf8",
    timeout: 300_000,
  });
  if (result.error) throw result.error;
  NodeAssert.deepEqual(result.status, 0, result.stderr);
  const { outcome, run, cleanup, steps, journal } = JSON.parse(result.stdout);
  NodeAssert.deepEqual(outcome, { outcome: "completed", value: "imported:embedded:dynamic" });
  NodeAssert.deepEqual(run, {
    status: "completed",
    engine_tag: "probe@1",
    result_json: '"imported:embedded:dynamic"',
  });
  NodeAssert.deepEqual(steps, [
    { name: "onEnd", status: "completed", attempts: 1 },
    { name: "prepare", status: "completed", attempts: 1 },
  ]);
  NodeAssert.deepEqual(cleanup, { value_json: '"completed"' });
  NodeAssert.ok(journal.messages > 0, "The pinned Effect engine did not persist messages");
  console.log(`Embedded workflow completed with ${journal.messages} journal messages`);
} finally {
  await NodeFSP.rm(directory, { recursive: true, force: true });
}
