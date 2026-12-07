import * as NodeAssert from "node:assert/strict";
import * as NodeFS from "node:fs";
import * as NodeModule from "node:module";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeURL from "node:url";
import "./forbid-node-sqlite.mjs";
import * as Sqlite from "../../../packages/shared/src/nodeSqliteClient.ts";
import { readProviderDatabase } from "../../../packages/shared/src/providerDatabase.ts";

const require = NodeModule.createRequire(
  new URL("../../../packages/shared/package.json", import.meta.url),
);
const { Effect } = await import(NodeURL.pathToFileURL(require.resolve("effect")).href);
const SqlClient = await import(NodeURL.pathToFileURL(require.resolve("effect/sql/SqlClient")).href);

process.env.T3CODE_RUST_SQLITE_WORKER = NodePath.resolve(process.argv[2]);
const root = NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "t3-provider-db-"));
const filename = NodePath.join(root, "provider.sqlite");
const run = (effect, path) =>
  Effect.runPromise(effect.pipe(Effect.provide(Sqlite.layer({ filename: path }))));
try {
  for (const path of [filename, ":memory:", ""]) {
    await run(
      Effect.gen(function* () {
        const sql = yield* SqlClient.SqlClient;
        NodeAssert.default.equal(sql.driver, "rusqlite");
        yield* sql`CREATE TABLE steps(id INTEGER PRIMARY KEY,payload BLOB)`;
        yield* sql`INSERT INTO steps VALUES (1, ${Uint8Array.of(0, 255)})`;
        NodeAssert.default.deepEqual(yield* sql`SELECT payload FROM steps`, [
          { payload: Uint8Array.of(0, 255) },
        ]);
      }),
      path,
    );
  }
  await Effect.runPromise(
    readProviderDatabase(filename, 100, (sql) =>
      Effect.gen(function* () {
        NodeAssert.default.equal(sql.driver, "rusqlite");
        NodeAssert.default.equal((yield* sql`PRAGMA journal_mode`)[0].journal_mode, "delete");
        NodeAssert.default.equal((yield* sql`PRAGMA busy_timeout`)[0].timeout, 100);
        NodeAssert.default.deepEqual(yield* sql`SELECT payload FROM steps`, [
          { payload: Uint8Array.of(0, 255) },
        ]);
        const denied = yield* Effect.result(sql`DELETE FROM steps`);
        NodeAssert.default.equal(denied._tag, "Failure");
      }),
    ),
  );
} finally {
  NodeFS.rmSync(root, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 });
}
