// @effect-diagnostics nodeBuiltinImport:off -- The standalone driver opens SQLite synchronously.
import * as NodeModule from "node:module";
import type * as NodeSqlite from "node:sqlite";

const requireBuiltin = NodeModule.createRequire(import.meta.url);

export function openNodeSqlite(
  ...args: ConstructorParameters<typeof NodeSqlite.DatabaseSync>
): NodeSqlite.DatabaseSync {
  const sqlite: typeof import("node:sqlite") = requireBuiltin("node:sqlite");
  return new sqlite.DatabaseSync(...args);
}
