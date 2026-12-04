import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { runServicePreflight } from "../../../apps/server/src/cloud/servicePreflight.ts";
import { migrationManifest } from "../../../apps/server/src/persistence/Migrations.ts";

const binary = resolve(process.argv[2]);
const dir = mkdtempSync(join(tmpdir(), "t3-native-preflight-"));
const dbPath = join(dir, "state v2.sqlite");
const fallback = join(dir, "fallback.log");
delete process.env.T3CODE_RUST_CLI;
function compare(label, protocol = 4) {
  const expected = runServicePreflight({ databasePath: dbPath, launcherProtocol: protocol });
  const stdout = execFileSync(
    binary,
    ["__service-preflight", "--database-path", dbPath, "--launcher-protocol", String(protocol)],
    { encoding: "utf8", env: { ...process.env, PATH: "", RUST_ANYTHING_FALLBACK_LOG: fallback } },
  );
  assert.deepEqual(JSON.parse(stdout), expected, label);
  assert.equal(readFileSync(fallback, "utf8"), "", label);
}

try {
  for (const protocol of [1, 3, 4, 5]) compare("missing database", protocol);
  assert.equal(existsSync(dbPath), false);
  const db = new DatabaseSync(dbPath);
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
  writeFileSync(dbPath, "invalid SQLite");
  compare("unreadable database");
  console.log("Native preflight matched the server with no Node fallback.");
} finally {
  rmSync(dir, { recursive: true, force: true });
}
