use rusqlite::Connection;
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
};
struct Fixture {
    root: tempfile::TempDir,
    dir: PathBuf,
    path: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("home/userdata");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("statev2.sqlite");
        Self { root, dir, path }
    }
    fn cmd(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_appz-code"));
        c.env("PATH", self.root.path().join("tools"))
            .env("T3CODE_HOME", self.dir.parent().unwrap())
            .env("HOME", self.root.path())
            .env("USERPROFILE", self.root.path())
            .env("XDG_CONFIG_HOME", self.root.path().join("cfg"))
            .env("LOCALAPPDATA", self.root.path().join("cfg"))
            .env("SystemRoot", self.root.path())
            .env("USERNAME", "fixture")
            .env("USERDOMAIN", "T3")
            .env("NO_COLOR", "1");
        c
    }
    fn init(&self) {
        let o = self
            .cmd()
            .arg("__migrate-database")
            .arg(&self.path)
            .args(["999", "setup"])
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stdout));
        let db = Connection::open(&self.path).unwrap();
        db.execute_batch("PRAGMA auto_vacuum=NONE; VACUUM;")
            .unwrap();
    }
    fn run(&self, flags: &[&str]) -> Output {
        self.cmd().arg("doctor").args(flags).output().unwrap()
    }
}
fn ok(o: Output) -> String {
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout).unwrap()
}
#[test]
fn missing_database_is_not_created_and_dry_run_does_not_change_the_database() {
    let f = Fixture::new();
    assert!(!f.run(&["--fix"]).status.success());
    assert!(!f.path.exists());
    f.init();
    let before = fs::read(&f.path).unwrap();
    assert!(ok(f.run(&["--dry-run", "--fix"])).contains("Dry run: nothing changed."));
    assert!(ok(f.run(&[])).contains("Run in a terminal"));
    assert_eq!(before, fs::read(&f.path).unwrap());
}
#[test]
fn compaction_keeps_heads_referenced_prompts_and_rollback_files() {
    let f = Fixture::new();
    f.init();
    let db = Connection::open(&f.path).unwrap();
    let legacy = f.dir.join("state.sqlite");
    let old = Connection::open(&legacy).unwrap();
    old.execute_batch("CREATE TABLE projection_threads(thread_id,deleted_at);CREATE TABLE projection_projects(project_id,deleted_at);INSERT INTO projection_threads VALUES('legacy-thread',NULL);").unwrap();
    drop(old);
    let rows = [
        ("thread.created", "{}"),
        ("turn-item.updated", "{}"),
        ("turn-item.updated", "{}"),
        ("run.updated", r#"{"status":"running"}"#),
        ("turn-item.updated", r#"{"promptSequence":2}"#),
    ];
    for (i, (kind, payload)) in rows.iter().enumerate() {
        let n = (i + 1) as i64;
        db.execute("INSERT INTO orchestration_events(sequence,event_id,aggregate_kind,stream_id,stream_version,event_type,occurred_at,actor_kind,payload_json,metadata_json,application_event_version) VALUES(?1,?1,'thread','T',?1,?2,'2000-01-01','server',?3,'{}',2)",rusqlite::params![n,kind,payload]).unwrap();
    }
    db.execute_batch("INSERT OR REPLACE INTO orchestration_v2_projection_metadata(projection_name,schema_version,last_sequence,updated_at) VALUES('thread-projections',2,5,'2000-01-01'),('event-log-prune-mark',2,4,'2000-01-01');
INSERT INTO orchestration_v2_projection_messages(message_id,thread_id,role,streaming,created_at,updated_at,payload_json) VALUES('M','T','assistant',0,'2000','2000','{\"text\":\"maintenance search sentinel\"}');").unwrap();
    drop(db);
    let text = ok(f.run(&["--fix"]));
    assert!(text.contains("Threads missing: 1"));
    assert!(text.contains("1 superseded event removed."), "{text}");
    assert!(text.contains("Rebuilding the search index"));
    assert!(legacy.exists());
    let db = Connection::open(&f.path).unwrap();
    assert_eq!(
        db.pragma_query_value(None, "auto_vacuum", |r| r.get::<_, i64>(0))
            .unwrap(),
        2
    );
    assert_eq!(db.query_row("SELECT group_concat(sequence) FROM (SELECT sequence FROM orchestration_events ORDER BY sequence)",[],|r|r.get::<_,String>(0)).unwrap(),"1,2,4,5");
    assert_eq!(db.query_row("SELECT count(*) FROM orchestration_v2_message_search WHERE orchestration_v2_message_search MATCH 'sentinel'",[],|r|r.get::<_,i64>(0)).unwrap(),1);
}
// The Rust server leaves Node's projection watermark behind. It pages too: 50 rows at a time.
#[test]
fn compaction_reaches_past_a_stale_watermark_and_keeps_anchors_across_pages() {
    let f = Fixture::new();
    f.init();
    let db = Connection::open(&f.path).unwrap();
    for n in 1..=130_i64 {
        let payload = if n == 130 {
            r#"{"promptSequence":2}"#
        } else {
            "{}"
        };
        db.execute("INSERT INTO orchestration_events(sequence,event_id,aggregate_kind,stream_id,stream_version,event_type,occurred_at,actor_kind,payload_json,metadata_json,application_event_version) VALUES(?1,?1,'thread','T',?1,'turn-item.updated','2000-01-01','server',?2,'{}',2)",rusqlite::params![n,payload]).unwrap();
    }
    db.execute_batch("INSERT OR REPLACE INTO orchestration_v2_projection_metadata(projection_name,schema_version,last_sequence,updated_at) VALUES('thread-projections',2,3,'2000-01-01'),('event-log-prune-mark',2,130,'2000-01-01');").unwrap();
    drop(db);
    let text = ok(f.run(&["--fix"]));
    assert!(text.contains("128 superseded events removed."), "{text}");
    let db = Connection::open(&f.path).unwrap();
    assert_eq!(db.query_row("SELECT group_concat(sequence) FROM (SELECT sequence FROM orchestration_events ORDER BY sequence)",[],|r|r.get::<_,String>(0)).unwrap(),"2,130");
    assert_eq!(db.query_row("SELECT last_sequence FROM orchestration_v2_projection_metadata WHERE projection_name='event-log-pruned-through'",[],|r|r.get::<_,i64>(0)).unwrap(),130);
}
#[test]
fn compaction_keeps_migration_events_of_pending_legacy_transcripts() {
    let f = Fixture::new();
    f.init();
    let old = Connection::open(f.dir.join("state.sqlite")).unwrap();
    old.execute_batch("CREATE TABLE projection_threads(thread_id,deleted_at);CREATE TABLE projection_projects(project_id,deleted_at);").unwrap();
    drop(old);
    let db = Connection::open(&f.path).unwrap();
    let rows = [
        ("P", "thread.created", "migration:v1:thread:P:created"),
        ("P", "message.updated", "migration:v1:message:a"),
        ("P", "turn-item.updated", "migration:v1:turn-item:a"),
        (
            "P",
            "thread.metadata-updated",
            "migration:v1:thread:P:shell",
        ),
        ("D", "thread.created", "migration:v1:thread:D:created"),
        ("D", "message.updated", "migration:v1:message:b"),
        (
            "D",
            "thread.metadata-updated",
            "migration:v1:thread:D:shell",
        ),
    ];
    for (i, (stream, kind, id)) in rows.iter().enumerate() {
        let n = (i + 1) as i64;
        db.execute("INSERT INTO orchestration_events(sequence,event_id,aggregate_kind,stream_id,stream_version,event_type,occurred_at,actor_kind,payload_json,metadata_json,application_event_version) VALUES(?1,?2,'thread',?3,?1,?4,'2000-01-01','server','{}','{}',2)",rusqlite::params![n,id,stream,kind]).unwrap();
    }
    db.execute_batch("INSERT OR REPLACE INTO orchestration_v2_projection_metadata(projection_name,schema_version,last_sequence,updated_at) VALUES('thread-projections',2,7,'2000-01-01'),('event-log-prune-mark',2,7,'2000-01-01');
INSERT INTO orchestration_v2_legacy_imports(thread_id,source_updated_at,shell_imported_at,transcript_imported_at,imported_message_count) VALUES('P','2000','2000',NULL,1),('D','2000','2000','2000',1);").unwrap();
    drop(db);
    let text = ok(f.run(&["--fix"]));
    assert!(text.contains("1 superseded event removed."), "{text}");
    let db = Connection::open(&f.path).unwrap();
    assert_eq!(db.query_row("SELECT group_concat(sequence) FROM (SELECT sequence FROM orchestration_events ORDER BY sequence)",[],|r|r.get::<_,String>(0)).unwrap(),"1,2,3,4,5,7");
}
#[test]
fn refuses_an_existing_home_owner_or_open_database() {
    let f = Fixture::new();
    f.init();
    let held = Connection::open(f.dir.join("server-owner.sqlite")).unwrap();
    held.execute_batch("BEGIN EXCLUSIVE").unwrap();
    fs::write(
        f.dir.join("server-runtime.json"),
        format!(r#"{{"pid":{},"serviceManaged":false}}"#, std::process::id()),
    )
    .unwrap();
    let o = f.run(&["--fix"]);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("background service did not start"));
    drop(held);
    let db = Connection::open(&f.path).unwrap();
    db.execute_batch("BEGIN;SELECT * FROM sqlite_schema")
        .unwrap();
    let o = f.run(&["--fix"]);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("Stop the Appz Studio server"));
    assert_eq!(
        db.pragma_query_value(None, "auto_vacuum", |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
}
#[cfg(target_os = "linux")]
#[test]
fn restores_owned_service_on_failed_repair_and_preserves_disabled_service() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new();
    f.init();
    let tools = f.root.path().join("tools");
    fs::create_dir(&tools).unwrap();
    let calls = f.root.path().join("calls");
    for (name, body) in [
        (
            "systemctl",
            format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\ncase \"$*\" in *is-active*|*is-enabled*) [ \"$DISABLED\" != yes ];; *) exit 0;; esac\n",
                calls.display()
            ),
        ),
        ("loginctl", "#!/bin/sh\necho yes\n".into()),
    ] {
        fs::write(tools.join(name), body).unwrap();
        fs::set_permissions(tools.join(name), fs::Permissions::from_mode(0o755)).unwrap();
    }
    ok(f.cmd().args(["service", "install"]).output().unwrap());
    let db = Connection::open(&f.path).unwrap();
    db.execute_batch("DROP TABLE orchestration_v2_projection_metadata")
        .unwrap();
    drop(db);
    fs::write(&calls, "").unwrap();
    let o = f.run(&["--fix"]);
    assert!(!o.status.success());
    let log = fs::read_to_string(&calls).unwrap();
    assert!(log.contains("--user stop t3code.service"));
    assert!(log.contains("--user start t3code.service"));
    fs::write(&calls, "").unwrap();
    let o = f
        .cmd()
        .args(["doctor", "--fix"])
        .env("DISABLED", "yes")
        .output()
        .unwrap();
    assert!(!o.status.success());
    let log = fs::read_to_string(calls).unwrap();
    assert!(log.contains("--user stop"));
    assert!(!log.contains("--user start"));
}
