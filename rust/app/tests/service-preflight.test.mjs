import * as NodeAssert from "node:assert/strict";
import * as NodeChildProcess from "node:child_process";
import * as NodeFS from "node:fs";
import * as NodeOS from "node:os";
import * as NodePath from "node:path";
import * as NodeSqlite from "node:sqlite";
import { runServicePreflight } from "../../../apps/server/src/cloud/servicePreflight.ts";
import { migrationManifest } from "../../../apps/server/src/persistence/Migrations.ts";

const binary = NodePath.resolve(process.argv[2]);
const dir = NodeFS.mkdtempSync(NodePath.join(NodeOS.tmpdir(), "t3-native-preflight-"));
const dbPath = NodePath.join(dir, "state v2.sqlite");
const fallback = NodePath.join(dir, "fallback.log");
delete process.env.T3CODE_RUST_CLI;
function compare(label, protocol = 4) {
  const expected = runServicePreflight({ databasePath: dbPath, launcherProtocol: protocol });
  const stdout = NodeChildProcess.execFileSync(
    binary,
    ["__service-preflight", "--database-path", dbPath, "--launcher-protocol", String(protocol)],
    { encoding: "utf8", env: { ...process.env, PATH: "", RUST_ANYTHING_FALLBACK_LOG: fallback } },
  );
  NodeAssert.default.deepEqual(JSON.parse(stdout), expected, label);
  NodeAssert.default.equal(NodeFS.readFileSync(fallback, "utf8"), "", label);
}

try {
  for (const protocol of [1, 3, 4, 5]) compare("missing database", protocol);
  NodeAssert.default.equal(NodeFS.existsSync(dbPath), false);
  const db = new NodeSqlite.DatabaseSync(dbPath);
  try {
    compare("no migration table");
    db.exec("CREATE TABLE effect_sql_migrations (migration_id INTEGER PRIMARY KEY, name TEXT)");
    const insert = db.prepare("INSERT INTO effect_sql_migrations VALUES (?, ?)");
    const head = migrationManifest.at(-1)[0];
    for (const [id, name] of migrationManifest) insert.run(id, name);
    compare("current build");
    db.prepare("UPDATE effect_sql_migrations SET name='Fork' WHERE migration_id=?").run(head);
    compare("forked migration");
    db.exec("DELETE FROM effect_sql_migrations WHERE migration_id=55");
    compare("missing V2 migration");
    insert.run(head + 1, "Newer");
    compare("future migration takes precedence");
    for (const history of [
      [[53, "OrchestrationV2"]],
      [
        [53, "PullRequestFilesViewed"],
        [54, "OrchestrationV2"],
        [55, "RemoveRedundantProjectionIndexes"],
      ],
      [
        [53, "OrchestrationV2"],
        [54, "Unexpected"],
      ],
    ]) {
      db.exec("DELETE FROM effect_sql_migrations");
      for (const [id, name] of history) insert.run(id, name);
      compare("preview history");
    }
  } finally {
    db.close();
  }
  NodeFS.writeFileSync(dbPath, "invalid SQLite");
  compare("unreadable database");
  console.log("Native preflight matched the server with no Node fallback.");
} finally {
  NodeFS.rmSync(dir, { recursive: true, force: true });
}
