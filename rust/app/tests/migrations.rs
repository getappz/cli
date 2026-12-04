use std::{fs, path::Path, process::Command};

use rusqlite::Connection;
use serde_json::{Value, json};

fn read(path: &Path) -> Value {
    let result = Command::new(env!("CARGO_BIN_EXE_t3"))
        .arg("__recorded-migrations")
        .arg(path)
        .env("PATH", "")
        .output()
        .unwrap();
    assert!(result.status.success(), "{:?}", result.stderr);
    serde_json::from_slice(&result.stdout).unwrap()
}

#[test]
fn reads_committed_migrations_without_node_or_creating_a_missing_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state v2.sqlite");
    assert_eq!(read(&path), json!([]));
    assert!(!path.exists());

    let db = Connection::open(&path).unwrap();
    assert_eq!(read(&path), json!([]));
    db.execute_batch(
        "PRAGMA journal_mode=WAL;
        CREATE TABLE effect_sql_migrations (migration_id INTEGER PRIMARY KEY, name TEXT);
        INSERT INTO effect_sql_migrations VALUES (400, 'Newer'), (1, 'First');
        BEGIN; INSERT INTO effect_sql_migrations VALUES (401, 'Pending');",
    )
    .unwrap();
    assert_eq!(
        read(&path),
        json!([{"id":1,"name":"First"},{"id":400,"name":"Newer"}])
    );
    db.execute_batch("ROLLBACK").unwrap();
    drop(db);
    fs::write(&path, b"unreadable SQLite history").unwrap();
    assert_eq!(read(&path), Value::Null);
}
