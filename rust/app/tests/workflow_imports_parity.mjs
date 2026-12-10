// Loads the same CommonJS, JSON and package-importing definitions with the Node server and with
// the embedded host, and compares what each one defined and computed while loading.
// node rust/app/tests/workflow_imports_parity.mjs [<workflow-host-probe>]
import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeFSP from "node:fs/promises";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeURL from "node:url";
import { bundleWorkflowHost } from "./build_workflow_host.mjs";

const server = NodeURL.fileURLToPath(new URL("../../../apps/server", import.meta.url));
const runtime = new URL("../../../apps/server/src/workflows/WorkflowRuntime.ts", import.meta.url);
const directory = await NodeFSP.mkdtemp(NodePath.join(NodeOS.tmpdir(), "t3-workflow-imports-"));
const write = async (name, text) => {
  const file = NodePath.join(directory, ...name.split("/"));
  await NodeFSP.mkdir(NodePath.dirname(file), { recursive: true });
  await NodeFSP.writeFile(file, typeof text === "string" ? text : JSON.stringify(text));
  return file;
};

// Each definition records what it saw while loading, and its workflow returns the same text.
const finish = (name, version, label) =>
  `globalThis.importsProbe = ${label};
const definition = T3.workflow(${JSON.stringify(name)}, {
  version: ${version},
  payload: Schema.Struct({ name: Schema.String }),
  returns: Schema.String,
}, () => Effect.succeed(globalThis.importsProbe));
`;

try {
  await write("_helper.cjs", 'exports.name = "helper";\nexports.version = 3;\n');
  await write("_data.json", { value: "data" });
  await write("_typed.cts", 'const tag: string = "typed";\nmodule.exports = { tag };\n');
  await write(
    "_cycle-a.js",
    'exports.early = "a";\nconst b = require("./_cycle-b.js");\nexports.seen = b.seen;\n',
  );
  await write("_cycle-b.js", 'exports.seen = require("./_cycle-a.js").early;\n');
  await write("node_modules/esm-pkg/package.json", {
    name: "esm-pkg",
    type: "module",
    exports: {
      ".": { import: "./index.js", require: "./index.cjs" },
      "./feature": "./lib/feature.js",
      "./parts/*": "./lib/parts/*.js",
    },
  });
  await write("node_modules/esm-pkg/index.js", 'export const kind = "esm";\n');
  await write("node_modules/esm-pkg/index.cjs", 'exports.kind = "esm-required";\n');
  await write("node_modules/esm-pkg/lib/feature.js", 'export default "feature";\n');
  await write("node_modules/esm-pkg/lib/parts/one.js", 'export const part = "one";\n');
  await write("node_modules/cjs-pkg/package.json", { name: "cjs-pkg", main: "lib/main" });
  await write(
    "node_modules/cjs-pkg/lib/main.js",
    'exports.kind = "cjs";\nexports.named = "named";\nexports.self = typeof module + ":" + (this === module.exports);\n',
  );
  await write("node_modules/@scope/pkg/package.json", {
    name: "@scope/pkg",
    exports: "./index.mjs",
  });
  await write("node_modules/@scope/pkg/index.mjs", 'export default "scoped";\n');

  const files = [
    await write(
      "commonjs.ts",
      `const helper = require("./_helper.cjs");
const data = require("./_data.json");
const typed = require("./_typed.cts");
const cycle = require("./_cycle-a.js");
const cjs = require("cjs-pkg");
const esm = require("esm-pkg");
${finish(
  "commonjs-probe",
  "helper.version",
  '[helper.name, data.value, typed.tag, cycle.seen, cjs.kind, cjs.self, esm.kind, typeof require.resolve, require("path".slice(0, 0) + "./_helper.cjs") === helper, __filename.split(/[\\\\/]/).pop()].join(",")',
)}module.exports = definition;
`,
    ),
    await write(
      "packages.ts",
      `import { kind } from "esm-pkg";
import feature from "esm-pkg/feature";
import { part } from "esm-pkg/parts/one";
import cjs, { named } from "cjs-pkg";
import scoped from "@scope/pkg";
import data from "./_data.json" with { type: "json" };
import helper, { version } from "./_helper.cjs";
${finish(
  "packages-probe",
  "version + 1",
  "[kind, feature, part, cjs.kind, named, scoped, data.value, helper.name].join(',')",
)}export default definition;
`,
    ),
    // Neither imports nor exports: Node runs it as CommonJS and it registers by its call alone.
    await write("bare.js", finish("bare-probe", "5", '"bare:" + typeof module')),
    // A file with top-level await and no exports runs as a module.
    await write(
      "awaiting.ts",
      finish("awaiting-probe", "6", '(await Promise.resolve("awaited")) + ":" + typeof module'),
    ),
  ];

  const node = NodeChildProcess.spawnSync(
    process.execPath,
    [
      "--input-type=module",
      "--eval",
      `
      // --eval defines a global \`module\`, which a definition loaded as a module would see.
      delete globalThis.module;
      import * as NodeServices from "@effect/platform-node/NodeServices";
      import * as Effect from "effect/Effect";
      import { loadDefinitions } from ${JSON.stringify(runtime.href)};
      const results = {};
      for (const file of ${JSON.stringify(files)}) {
        const loaded = await Effect.runPromise(Effect.provide(loadDefinitions(file), NodeServices.layer));
        results[file.split(/[\\\\/]/).pop()] = {
          tags: loaded.map((definition) => definition.name + "@" + definition.version),
          value: globalThis.importsProbe,
        };
      }
      console.log(JSON.stringify(results));
      `,
    ],
    { cwd: server, encoding: "utf8", timeout: 120_000 },
  );
  if (node.error) throw node.error;
  NodeAssert.equal(node.status, 0, node.stderr);
  const expected = JSON.parse(node.stdout);

  const probe = process.argv[2];
  if (probe === undefined) {
    console.log(`Node: ${JSON.stringify(expected)}`);
    process.exit(0);
  }
  const bundle = NodePath.join(directory, ".runtime.mjs");
  await NodeFSP.writeFile(
    bundle,
    await bundleWorkflowHost(
      NodeURL.fileURLToPath(new URL("./workflow_host/runtime.mjs", import.meta.url)),
      false,
    ),
  );
  const actual = {};
  for (const file of files) {
    const rust = NodeChildProcess.spawnSync(probe, [bundle, file], {
      encoding: "utf8",
      timeout: 120_000,
    });
    if (rust.error) throw rust.error;
    NodeAssert.equal(rust.status, 0, `${file}: ${rust.stderr}`);
    const { outcome, run } = JSON.parse(rust.stdout);
    NodeAssert.equal(outcome.outcome, "completed", rust.stdout);
    actual[NodePath.basename(file)] = { tags: [run.engine_tag], value: outcome.value };
  }
  NodeAssert.deepEqual(actual, expected);
  console.log(`Node and Rust: ${JSON.stringify(actual)}`);
} finally {
  await NodeFSP.rm(directory, { recursive: true, force: true });
}
