import * as NodeServices from "@effect/platform-node/NodeServices";
import * as NodeSqliteClient from "@t3tools/shared/nodeSqliteClient";
import { Context, Effect, FileSystem, Layer, Path } from "effect";

import * as NativeMigrations from "../NativeMigrations.ts";
import * as Original from "../Migrations.ts";
import type { RunMigrationsOptions } from "../Migrations.ts";
import { rustDatabaseEnvironment } from "./rustCli.ts";

const MigrationFile = Context.Reference<string>("t3/persistence/testkit/MigrationFile", {
  defaultValue: () => ":memory:",
});

export const layerMigrationDatabase = Layer.unwrap(
  Effect.gen(function* () {
    const fs = yield* FileSystem.FileSystem;
    const path = yield* Path.Path;
    const directory = yield* fs.makeTempDirectoryScoped();
    const filename = path.join(directory, "state.sqlite");
    return Layer.merge(
      NodeSqliteClient.layer({ filename }),
      Layer.succeed(MigrationFile)(filename),
    );
  }),
).pipe(Layer.provide(NodeServices.layer));

export const runMigrations = (options: RunMigrationsOptions = {}) =>
  Effect.gen(function* () {
    const file = yield* MigrationFile;
    const cli = rustDatabaseEnvironment.T3CODE_RUST_MIGRATOR;
    if (cli) return yield* NativeMigrations.run(cli, file, options.toMigrationInclusive, false);
    return yield* Original.runMigrations(options);
  }).pipe(Effect.provide(NodeServices.layer));
