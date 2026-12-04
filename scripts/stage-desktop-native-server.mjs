import * as NodeCrypto from "node:crypto";
import * as NodeFSP from "node:fs/promises";
import * as NodePath from "node:path";
import * as NodeURL from "node:url";
import * as HostProcess from "@t3tools/shared/HostProcess";
import * as NodeServices from "@effect/platform-node/NodeServices";
import * as Effect from "effect/Effect";
import { stageRuntimeExternals } from "./build-cli-archive.ts";
import server from "../apps/server/package.json" with { type: "json" };

const root = NodeURL.fileURLToPath(new URL("../", import.meta.url));
const cache = process.argv[3] ? NodePath.resolve(process.argv[3]) : NodePath.join(root, ".t3");
const resultFile = process.argv[2];
if (!resultFile) throw Error("Missing native server staging output path.");
const hostPlatform = Effect.runSync(HostProcess.Platform);
const platform = { win32: "win", linux: "linux", darwin: "mac" }[hostPlatform];
const arch = Effect.runSync(HostProcess.Architecture);
if (!platform || !["arm64", "x64"].includes(arch)) {
  throw Error("Unsupported desktop staging target " + hostPlatform + "/" + arch);
}
const fingerprint = NodeCrypto.createHash("sha256");
for (const file of [
  import.meta.filename,
  "apps/server/package.json",
  "package.json",
  "pnpm-lock.yaml",
  "pnpm-workspace.yaml",
  "scripts/build-cli-archive.ts",
  "scripts/build-desktop-artifact.ts",
  "scripts/lib/cli-external-packages.ts",
  "scripts/lib/resolve-catalog.ts",
  ...(await NodeFSP.readdir(NodePath.join(root, "patches")))
    .sort()
    .map((name) => NodePath.join("patches", name)),
]) {
  fingerprint.update(await NodeFSP.readFile(NodePath.resolve(root, file)));
}
const destination = NodePath.join(
  cache,
  `native-server-deps-${platform}-${arch}-${fingerprint.digest("hex").slice(0, 20)}`,
);
if (
  !(await NodeFSP.stat(destination).catch((error) => {
    if (error.code !== "ENOENT") throw error;
  }))
) {
  const stage = await NodeFSP.mkdtemp(NodePath.join(cache, "native-server-stage-"));
  try {
    await Effect.runPromise(
      stageRuntimeExternals({
        repoRoot: root,
        stageDir: stage,
        platform,
        arch,
        version: server.version,
      }).pipe(Effect.scoped, Effect.provide(NodeServices.layer)),
    );
    try {
      await NodeFSP.rename(stage, destination);
    } catch (error) {
      if (!(await NodeFSP.stat(destination).catch(() => null))?.isDirectory()) throw error;
    }
  } finally {
    if (NodePath.dirname(stage) === cache)
      await NodeFSP.rm(stage, { recursive: true, force: true });
  }
}
await NodeFSP.writeFile(resultFile, destination);
