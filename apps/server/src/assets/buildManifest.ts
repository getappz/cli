import * as NodeServices from "@effect/platform-node/NodeServices";
import * as Effect from "effect/Effect";
import * as FileSystem from "effect/FileSystem";
import * as Mime from "effect/http/Mime";
import * as Option from "effect/Option";
import * as Path from "effect/Path";

import * as ServerConfig from "../config.ts";
import { immutableManifestAssets } from "./assetByteRangeNative.ts";

export const readImmutableBuildAssets = Effect.fnUntraced(function* (staticDir: string) {
  const fileSystem = yield* FileSystem.FileSystem;
  const path = yield* Path.Path;
  return yield* fileSystem.readFileString(path.join(staticDir, ".vite", "manifest.json")).pipe(
    Effect.map((source) => new Set(immutableManifestAssets(source) ?? [])),
    Effect.orElseSucceed(() => new Set<string>()),
  );
});

export const describeStaticBuild = Effect.fnUntraced(function* (root: string | undefined) {
  if (!root) return null;
  const paths = yield* readImmutableBuildAssets(root);
  const files = Array.from(paths, (path) => [path, Option.getOrNull(Mime.getType(path))]);
  const unlistedTypes = ["js", "css", "svg"].flatMap((extension) => {
    const mime = Option.getOrNull(Mime.getType(`asset.${extension}`));
    return mime === null ? [] : [[extension, mime]];
  });
  return { root, files: files.filter(([, mime]) => mime !== null), unlistedTypes };
});

export const describePackagedBuild = () =>
  Effect.runPromise(
    ServerConfig.resolveStaticDir().pipe(
      Effect.flatMap(describeStaticBuild),
      Effect.provide(NodeServices.layer),
    ),
  );
