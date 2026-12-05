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

#[test]
fn snapshots_only_committed_v1_data_with_incremental_vacuum() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("state.sqlite");
    let destination = dir.path().join("snapshot 'one'.sqlite");
    let db = Connection::open(&source).unwrap();
    db.execute_batch(
        "PRAGMA journal_mode=WAL;
         CREATE TABLE messages(text);
         INSERT INTO messages VALUES ('committed');
         BEGIN; INSERT INTO messages VALUES ('pending');",
    )
    .unwrap();
    let snapshot = || {
        Command::new(env!("CARGO_BIN_EXE_t3"))
            .arg("__snapshot-v1-database")
            .arg(&source)
            .arg(&destination)
            .env("PATH", "")
            .output()
            .unwrap()
    };
    let result = snapshot();
    assert!(result.status.success(), "{:?}", result.stderr);
    assert!(!snapshot().status.success());
    let copy = Connection::open(&destination).unwrap();
    let messages: String = copy
        .query_row("SELECT group_concat(text) FROM messages", [], |r| r.get(0))
        .unwrap();
    assert_eq!(messages, "committed");
    for (database, mode) in [(&db, 0), (&copy, 2)] {
        assert_eq!(
            database
                .query_row("PRAGMA auto_vacuum", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            mode
        );
    }
}

#[test]
fn native_schema_resumes_from_history_and_rolls_back_failed_ddl() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state v2.sqlite");
    let db = Connection::open(&path).unwrap();
    let apply = |id: &str| {
        Command::new(env!("CARGO_BIN_EXE_t3"))
            .arg("__apply-schema-migration")
            .arg(&path)
            .arg(id)
            .env("PATH", "")
            .output()
            .unwrap()
    };
    assert!(apply("1").status.success());
    assert_eq!(apply("1").status.code(), Some(3));
    assert_eq!(apply("3").status.code(), Some(1));
    db.execute_batch("CREATE TABLE idx_orch_command_receipts_sequence(blocker);")
        .unwrap();
    assert_eq!(apply("2").status.code(), Some(1));
    assert_eq!(read(&path), json!([{"id":1,"name":"OrchestrationEvents"}]));
    assert!(
        !db.prepare("SELECT 1 FROM sqlite_schema WHERE name = 'orchestration_command_receipts'")
            .unwrap()
            .exists([])
            .unwrap()
    );
    db.execute_batch("DROP TABLE idx_orch_command_receipts_sequence;")
        .unwrap();
    for id in ["2", "3", "4", "5"] {
        let result = apply(id);
        assert!(result.status.success(), "{:?}", result.stderr);
    }
    assert_eq!(read(&path).as_array().unwrap().len(), 5);
    assert_eq!(apply("999").status.code(), Some(4));
}

#[test]
fn worker_preserves_existing_columns_and_continues_after_an_unsupported_request() {
    use std::{io::Write, process::Stdio};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite");
    let db = Connection::open(&path).unwrap();
    db.execute_batch(
        "CREATE TABLE effect_sql_migrations(migration_id INTEGER PRIMARY KEY, name TEXT, created_at TEXT);
         INSERT INTO effect_sql_migrations VALUES(32, 'Earlier', NULL);
         CREATE TABLE projection_threads(settled_override INTEGER);
         INSERT INTO projection_threads VALUES (42);"
    ).unwrap();
    let mut worker = Command::new(env!("CARGO_BIN_EXE_t3"))
        .arg("__schema-migration-worker")
        .arg(&path)
        .env("PATH", "")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    worker
        .stdin
        .take()
        .unwrap()
        .write_all(b"33\tOtherBuild\n33\tProjectionThreadsSettled\n")
        .unwrap();
    let result = worker.wait_with_output().unwrap();
    assert!(result.status.success());
    assert_eq!(
        String::from_utf8(result.stdout)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        ["unsupported", "applied"]
    );
    let row: (i64, Option<String>) = db
        .query_row(
            "SELECT settled_override, settled_at FROM projection_threads",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(row, (42, None));
}

#[test]
fn runs_all_130_migrations_and_rechecks_current_history_without_node() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("new.sqlite");
    let start = || {
        let result = Command::new(env!("CARGO_BIN_EXE_t3"))
            .arg("__migrate-database")
            .arg(&path)
            .args(["130", "setup"])
            .env("PATH", "")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
        String::from_utf8(result.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>()
    };
    let frames = start();
    assert_eq!(frames.len(), 132);
    assert_eq!(frames[0]["type"], "started");
    for (index, frame) in frames[1..131].iter().enumerate() {
        assert_eq!(frame["id"], index + 1);
        assert_eq!(frame["current"], index + 1);
        assert_eq!(frame["total"], 130);
    }
    assert_eq!(frames[131]["executed"].as_array().unwrap().len(), 130);
    assert_eq!(
        start(),
        [json!({"type":"complete","executed":[],"divergent":[]})]
    );
}
