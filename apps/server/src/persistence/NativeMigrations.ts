import * as NodeChildProcessSpawner from "@effect/platform-node/NodeChildProcessSpawner";
import {
  DATABASE_MIGRATION_PROGRESS_MESSAGE,
  DATABASE_MIGRATIONS_FINISHED_MESSAGE,
  DATABASE_MIGRATIONS_STARTED_MESSAGE,
} from "@t3tools/shared/databaseMigrationLog";
import { Effect, Option, Queue, Schema, Stream, SubscriptionRef } from "effect";
import { ChildProcess, ChildProcessSpawner } from "effect/process";
import * as Migrator from "effect/sql/Migrator";
import * as SqlError from "effect/sql/SqlError";
import { DatabaseMigrationProgress } from "./DatabaseMigrationProgress.ts";

const event = Schema.decodeUnknownEffect(
  Schema.fromJsonString(
    Schema.Union([
      Schema.Struct({ type: Schema.Literal("ownership") }),
      Schema.Struct({ type: Schema.Literal("started") }),
      Schema.Struct({
        type: Schema.Literal("progress"),
        current: Schema.Int,
        total: Schema.Int,
        id: Schema.Int,
        name: Schema.String,
        log: Schema.Boolean,
      }),
      Schema.Struct({
        type: Schema.Literal("complete"),
        executed: Schema.Array(Schema.Tuple([Schema.Int, Schema.String])),
        divergent: Schema.Array(Schema.String),
      }),
      Schema.Struct({
        type: Schema.Literal("error"),
        kind: Schema.Literals(["Failed", "BadState"]),
        message: Schema.String,
        sqliteCode: Schema.NullOr(Schema.Int),
      }),
    ]),
  ),
);

const failed = (cause: unknown) =>
  new Migrator.MigrationError({
    kind: "Failed",
    message: "Database migration process failed",
    cause,
  });

export const run = Effect.fn("NativeMigrations.run")(
  function* <E = never, R = never>(
    cli: string,
    file: string,
    through: number | undefined,
    setup: boolean,
    ownership?: Effect.Effect<void, E, R>,
  ) {
    const progress = yield* Effect.serviceOption(DatabaseMigrationProgress);
    const spawner = yield* ChildProcessSpawner.ChildProcessSpawner;
    const input = yield* Queue.unbounded<string>();
    const child = yield* spawner
      .spawn(
        ChildProcess.make(
          cli,
          [
            "__migrate-database",
            file,
            String(through ?? Number.MAX_SAFE_INTEGER),
            ownership ? "cli" : setup ? "setup" : "migrate",
          ],
          {
            stdin: Stream.fromQueue(input).pipe(Stream.encodeText),
            stdout: "pipe",
            stderr: "inherit",
          },
        ),
      )
      .pipe(Effect.mapError(failed));
    let result: ReadonlyArray<readonly [number, string]> | undefined;
    yield* child.stdout.pipe(
      Stream.decodeText(),
      Stream.splitLines,
      Stream.mapError(failed),
      Stream.runForEach((line) =>
        Effect.gen(function* () {
          const frame = yield* event(line).pipe(Effect.mapError(failed));
          switch (frame.type) {
            case "ownership":
              if (!ownership) return yield* failed("Unexpected ownership request");
              yield* ownership;
              yield* Queue.offer(input, "proceed\n");
              break;
            case "started":
              yield* Effect.log(DATABASE_MIGRATIONS_STARTED_MESSAGE);
              break;
            case "progress": {
              if (Option.isSome(progress))
                yield* SubscriptionRef.set(progress.value.current, {
                  current: frame.current,
                  total: frame.total,
                });
              const position = `${frame.current} of ${frame.total}`;
              if (frame.log)
                yield* Effect.log(`${DATABASE_MIGRATION_PROGRESS_MESSAGE} (${position})`).pipe(
                  Effect.annotateLogs({
                    migration: `${frame.id}_${frame.name}`,
                    progress: position,
                  }),
                );
              break;
            }
            case "error": {
              if (frame.sqliteCode !== null && [11, 26].includes(frame.sqliteCode & 0xff)) {
                return yield* new SqlError.SqlError({
                  reason: new SqlError.UnknownError({
                    operation: "open",
                    message: frame.message,
                    cause: { errcode: frame.sqliteCode },
                  }),
                });
              }
              return yield* new Migrator.MigrationError({
                kind: frame.kind,
                message: frame.message,
              });
            }
            case "complete":
              if (Option.isSome(progress)) yield* SubscriptionRef.set(progress.value.current, null);
              result = frame.executed;
              if (result.length)
                yield* Effect.log(DATABASE_MIGRATIONS_FINISHED_MESSAGE).pipe(
                  Effect.annotateLogs({ migrations: result.map(([id, name]) => `${id}_${name}`) }),
                );
              else yield* Effect.logDebug("Database schema is current");
              if (frame.divergent.length)
                yield* Effect.logWarning(
                  "Database migration history diverges from this build; recorded migration ids are skipped, not reconciled by name.",
                ).pipe(Effect.annotateLogs({ divergent: frame.divergent }));
          }
        }),
      ),
      Effect.ensuring(
        Effect.suspend(() =>
          !result && Option.isSome(progress)
            ? SubscriptionRef.set(progress.value.current, null)
            : Effect.void,
        ),
      ),
    );
    const code = yield* child.exitCode.pipe(Effect.mapError(failed));
    if (code !== 0 || !result) return yield* failed(`Migration process exited with ${code}`);
    return result;
  },
  Effect.scoped,
  Effect.provide(NodeChildProcessSpawner.layer),
);
