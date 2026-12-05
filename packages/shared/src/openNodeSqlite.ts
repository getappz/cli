// @effect-diagnostics nodeBuiltinImport:off -- The standalone driver opens SQLite synchronously.
import { createRequire } from "node:module";
import type { DatabaseSync } from "node:sqlite";

const requireBuiltin = createRequire(import.meta.url);

export function openNodeSqlite(...args: ConstructorParameters<typeof DatabaseSync>): DatabaseSync {
  const sqlite: typeof import("node:sqlite") = requireBuiltin("node:sqlite");
  return new sqlite.DatabaseSync(...args);
}
