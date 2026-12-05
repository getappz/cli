import * as NodeServices from "@effect/platform-node/NodeServices";
import * as HostProcess from "@t3tools/shared/HostProcess";
import { Effect, FileSystem, Layer, Path } from "effect";
import * as SqlitePersistence from "../Sqlite.ts";

const nativeCli = HostProcess.Environment.defaultValue().T3_TEST_NATIVE_REPLAY;

export const layerReplayDatabase = nativeCli
  ? Layer.unwrap(
      Effect.gen(function* () {
        const fs = yield* FileSystem.FileSystem;
        const path = yield* Path.Path;
        const directory = yield* fs.makeTempDirectoryScoped();
        return SqlitePersistence.layerFromPath(path.join(directory, "replay.sqlite"));
      }),
    ).pipe(
      Layer.provide(NodeServices.layer),
      Layer.provide(
        Layer.succeed(HostProcess.Environment)({
          ...HostProcess.Environment.defaultValue(),
          T3CODE_RUST_SQLITE_WORKER: nativeCli,
          T3CODE_RUST_MIGRATOR: nativeCli,
        }),
      ),
    )
  : SqlitePersistence.layerMemory;
