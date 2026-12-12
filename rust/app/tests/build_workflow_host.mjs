import * as NodeAssert from "node:assert/strict";
import * as NodeFSP from "node:fs/promises";
import * as NodeModule from "node:module";
import * as NodeURL from "node:url";
import * as NodeZlib from "node:zlib";
import { build } from "vite-plus";

export async function bundleWorkflowHost(entry, minify, { node = false } = {}) {
  const app = NodeURL.fileURLToPath(
    new URL("../../../apps/server/src/workflows/api.ts", import.meta.url),
  );
  const result = await build({
    configFile: false,
    // Without these the markdown packages resolve to builds that need a DOM.
    ...(node ? { resolve: { conditions: ["node"], mainFields: ["module", "main"] } } : {}),
    logLevel: "error",
    build: {
      target: "esnext",
      minify,
      write: false,
      lib: { entry, formats: ["es"] },
      rolldownOptions: {
        external: NodeModule.isBuiltin,
        ...(node ? { platform: "node", output: { codeSplitting: false } } : {}),
      },
    },
    plugins: [
      {
        name: "resolve-pinned-effect-from-server",
        resolveId(id) {
          if (id.startsWith("effect/") || id.startsWith("@t3tools/"))
            return this.resolve(id, app, { skipSelf: true });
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
  ]
    .filter(
      (id) =>
        !(node && NodeModule.isBuiltin(id)) && !chunks.some(({ fileName }) => fileName === id),
    )
    .sort();
  NodeAssert.deepEqual(externals, [], "The embedded workflow bundle needs host imports");
  NodeAssert.deepEqual(chunks.length, 1);
  return chunks[0].code;
}

if (process.argv[1] && NodeURL.pathToFileURL(process.argv[1]).href === import.meta.url) {
  const bundles = [
    ["../src/workflow_host/runtime.mjs", "../src/workflow_host/runtime.js.zst"],
    // Runs under Node, not the embedded engine, so it may import Node builtins.
    [
      "../../../apps/server/src/orchestration-v2/threadFindHelper.ts",
      "../src/serve/thread_find.mjs.zst",
      { node: true },
    ],
  ];
  for (const [entry, target, options] of bundles) {
    const output = new URL(target, import.meta.url);
    const code = await bundleWorkflowHost(
      NodeURL.fileURLToPath(new URL(entry, import.meta.url)),
      true,
      options,
    );
    const compressed = NodeZlib.zstdCompressSync(code, {
      params: { [NodeZlib.constants.ZSTD_c_compressionLevel]: 12 },
    });
    if (process.argv.includes("--check")) {
      NodeAssert.deepEqual(
        NodeZlib.zstdDecompressSync(await NodeFSP.readFile(output)).toString(),
        code,
      );
    } else {
      await NodeFSP.writeFile(output, compressed);
    }
  }
}
