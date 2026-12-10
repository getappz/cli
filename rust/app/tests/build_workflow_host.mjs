import * as NodeAssert from "node:assert/strict";
import * as NodeFSP from "node:fs/promises";
import * as NodeModule from "node:module";
import * as NodeURL from "node:url";
import * as NodeZlib from "node:zlib";
import { build } from "vite-plus";

export async function bundleWorkflowHost(entry, minify) {
  const app = NodeURL.fileURLToPath(
    new URL("../../../apps/server/src/workflows/api.ts", import.meta.url),
  );
  const result = await build({
    configFile: false,
    logLevel: "error",
    build: {
      target: "esnext",
      minify,
      write: false,
      lib: { entry, formats: ["es"] },
      rolldownOptions: { external: NodeModule.isBuiltin },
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
  ].sort();
  NodeAssert.deepEqual(externals, [], "The embedded workflow bundle needs host imports");
  NodeAssert.deepEqual(chunks.length, 1);
  return chunks[0].code;
}

if (process.argv[1] && NodeURL.pathToFileURL(process.argv[1]).href === import.meta.url) {
  const runtime = new URL("../src/workflow_host/runtime.mjs", import.meta.url);
  const output = new URL("../src/workflow_host/runtime.js.zst", import.meta.url);
  const code = await bundleWorkflowHost(NodeURL.fileURLToPath(runtime), true);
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
