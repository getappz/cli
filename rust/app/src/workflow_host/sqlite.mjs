import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Semaphore from "effect/Semaphore";
import * as Stream from "effect/Stream";
import * as Reactivity from "effect/reactivity/Reactivity";
import * as SqlClient from "effect/sql/SqlClient";
import { SqlError, UnknownError } from "effect/sql/SqlError";
import * as Statement from "effect/sql/Statement";
const hostSql = globalThis.workflowHostSql;
const inTransaction = globalThis.workflowHostInTransaction;
delete globalThis.workflowHostSql;
delete globalThis.workflowHostInTransaction;

const query = (sql, params, values) =>
  Effect.flatMap(SqlClient.SafeIntegers, (safe) =>
    Effect.try({
      try: () => {
        const [columns, rows] = JSON.parse(
          hostSql(
            sql,
            JSON.stringify(
              params.map((value) => {
                if (typeof value === "bigint") return { integer: String(value) };
                if (value instanceof Uint8Array) return { blob: [...value] };
                if (typeof value === "boolean") return Number(value);
                if (typeof value === "number" && !Number.isFinite(value)) {
                  throw new Error("Non-finite SQLite parameter");
                }
                return value;
              }),
            ),
            safe,
          ),
          (_, value) => {
            if (typeof value?.integer === "string") return BigInt(value.integer);
            if (Array.isArray(value?.blob)) return Uint8Array.from(value.blob);
            return value;
          },
        );
        return values
          ? rows
          : rows.map((row) => Object.fromEntries(columns.map((name, index) => [name, row[index]])));
      },
      catch: (cause) =>
        new SqlError({ reason: new UnknownError({ cause, message: String(cause) }) }),
    }),
  );

const execute = (sql, params, transform) =>
  Effect.map(query(sql, params, false), (rows) => transform?.(rows) ?? rows);
const executeValues = (sql, params) => query(sql, params, true);
const connection = {
  execute,
  executeRaw: (sql, params) => execute(sql, params),
  executeStream: (sql, params, transform) =>
    Stream.flatMap(Stream.fromEffect(execute(sql, params, transform)), Stream.fromIterable),
  executeUnprepared: execute,
  executeValues,
  executeValuesUnprepared: executeValues,
};
export const database = Layer.effect(
  SqlClient.SqlClient,
  SqlClient.make({
    ...SqlClient.makeSqliteAcquirers({
      connection: Effect.succeed(connection),
      isTransaction: inTransaction,
      semaphore: Semaphore.makeUnsafe(1),
    }),
    compiler: Statement.makeCompilerSqlite(),
    driver: "sqlite",
    // As with the Node writer, reserve the write lock before reading in a transaction.
    beginTransaction: "BEGIN IMMEDIATE",
    spanAttributes: [["db.system.name", "sqlite"]],
    releaseSavepoint: (name) => `RELEASE SAVEPOINT ${name}`,
  }),
).pipe(Layer.provide(Reactivity.layer));
