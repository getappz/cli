import * as NodeSqliteClient from "./nodeSqliteClient.ts";
import { Effect } from "effect";
import * as SqlClient from "effect/sql/SqlClient";

/** Provider databases may use rollback journals. Keep every read on one read-only handle. */
export const readProviderDatabase = Effect.fn("ProviderDatabase.read")(function* <A, E, R>(
  filename: string,
  busyTimeoutMs: 0 | 100,
  read: (sql: SqlClient.SqlClient) => Effect.Effect<A, E, R>,
) {
  return yield* Effect.gen(function* () {
    const sql = yield* SqlClient.SqlClient;
    yield* sql.unsafe("PRAGMA busy_timeout = " + busyTimeoutMs);
    return yield* sql.withTransaction(read(sql));
  }).pipe(Effect.provide(NodeSqliteClient.layer({ filename, readonly: true, busyTimeoutMs })));
});
