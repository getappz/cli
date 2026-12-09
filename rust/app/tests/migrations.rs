use std::{fs, path::Path, process::Command};

use rusqlite::Connection;
use serde_json::{Value, json};

fn read(path: &Path) -> Value {
    let result = Command::new(env!("CARGO_BIN_EXE_appz-code"))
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
        Command::new(env!("CARGO_BIN_EXE_appz-code"))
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
        Command::new(env!("CARGO_BIN_EXE_appz-code"))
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
    let mut worker = Command::new(env!("CARGO_BIN_EXE_appz-code"))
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
fn runs_all_133_migrations_and_rechecks_current_history_without_node() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("new.sqlite");
    let start = || {
        let result = Command::new(env!("CARGO_BIN_EXE_appz-code"))
            .arg("__migrate-database")
            .arg(&path)
            .args(["133", "setup"])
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
    assert_eq!(frames.len(), 135);
    assert_eq!(frames[0]["type"], "started");
    for (index, frame) in frames[1..134].iter().enumerate() {
        assert_eq!(frame["id"], index + 1);
        assert_eq!(frame["current"], index + 1);
        assert_eq!(frame["total"], 133);
    }
    assert_eq!(frames[134]["executed"].as_array().unwrap().len(), 133);
    assert_eq!(
        start(),
        [json!({"type":"complete","executed":[],"divergent":[]})]
    );
}

#[test]
fn current_migrations_strip_unserved_images_from_projections_and_events() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.sqlite");
    let migrate = |through: &str| {
        let result = Command::new(env!("CARGO_BIN_EXE_appz-code"))
            .arg("__migrate-database")
            .arg(&path)
            .args([through, "setup"])
            .env("PATH", "")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
    };
    migrate("130");
    let db = Connection::open(&path).unwrap();
    db.execute_batch("CREATE INDEX IF NOT EXISTS idx_orch_command_receipts_sequence ON orchestration_command_receipts(result_sequence)").unwrap();
    let data = "A".repeat(128);
    let image =
        json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":data}});
    let item = json!({"type":"dynamic_tool","viewedImagePath":"/repo/shot.png","output":{"content":[image]}});
    let served = json!({"type":"dynamic_tool","output":[image]});
    for ordinal in 1..=201 {
        let id = format!("{ordinal:03}");
        let item = if ordinal == 2 { &served } else { &item };
        let payload = item.to_string();
        db.execute("INSERT INTO orchestration_v2_projection_turn_items (turn_item_id, thread_id, ordinal, type, status, updated_at, payload_json) VALUES (?1, 'thread', ?2, 'dynamic_tool', 'completed', '2026-12-01T00:00:00Z', ?3)", rusqlite::params![id, ordinal, payload]).unwrap();
        db.execute("INSERT INTO orchestration_events (event_id, aggregate_kind, stream_id, stream_version, event_type, occurred_at, actor_kind, payload_json, metadata_json, application_event_version) VALUES (?1, 'thread', 'thread', ?2, 'turn-item.updated', '2026-12-01T00:00:00Z', 'provider', ?3, '{}', 2)", rusqlite::params![id, ordinal, payload]).unwrap();
    }
    drop(db);
    migrate("133");
    let db = Connection::open(&path).unwrap();
    assert!(
        db.prepare("SELECT preview_json FROM workflow_run_result_previews")
            .is_ok()
    );
    assert!(
        !db.prepare(
            "SELECT 1 FROM sqlite_master WHERE name = 'idx_orch_command_receipts_sequence'"
        )
        .unwrap()
        .exists([])
        .unwrap()
    );
    let load = |sql: &str, id: &str| -> Value {
        let payload: String = db.query_row(sql, [id], |r| r.get(0)).unwrap();
        serde_json::from_str(&payload).unwrap()
    };
    let projection =
        "SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE turn_item_id = ?1";
    let event = "SELECT payload_json FROM orchestration_events WHERE event_id = ?1";
    let row = load(projection, "001");
    assert_eq!(
        row["output"]["content"][0]["source"],
        json!({"type":"base64","media_type":"image/png","sizeBytes":96})
    );
    assert_eq!(load(event, "001"), row);
    assert_eq!(load(projection, "201"), row);
    assert_eq!(load(event, "201"), row);
    assert_eq!(load(projection, "002"), served);
    assert_eq!(load(event, "002"), served);
}
