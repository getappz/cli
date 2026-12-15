//! Node's storageCleanup: deleted threads' checkpoint refs, unused worktrees, browser artifacts
//! and rotated logs. The capability stays unadvertised until the Node differences are closed.

mod checkpoint_refs;
mod leftovers;
mod orphans;
mod runtime_guards;
mod task_folder_removal;
mod worktree_checks;
mod worktree_owner;
mod worktree_removal;
mod worktree_rules;
mod worktree_shipped;
mod worktree_sweep;

pub(crate) use worktree_sweep::managed_worktree_roots;

use super::{auth::Authority, git_pr, terminal::Manager};
use chrono::{SecondsFormat, Utc};
use serde_json::{Value, json};
use sha2::Digest;
use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

const REPORT_ENTRY_LIMIT: usize = 200;

static LATEST: Mutex<Value> = Mutex::new(Value::Null);
// Node runs sweeps one at a time on a single worker.
static SWEEPING: Mutex<()> = Mutex::new(());

pub(super) fn latest() -> Value {
    LATEST.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn retention(dir: &Path, key: &str) -> Option<u64> {
    let text = fs::read_to_string(dir.join("settings.json")).ok()?;
    serde_json::from_str::<Value>(&text).ok()?["storageCleanup"][key].as_u64()
}

/// The settings whose change asks for a sweep.
fn cleanup_settings(dir: &Path) -> Value {
    let settings: Value = fs::read_to_string(dir.join("settings.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    json!([
        settings["storageCleanup"],
        settings["worktreeCleanup"],
        settings["projectSettingsOverrides"],
    ])
}

/// Reads committed events in sequence so a delete from another process still wakes cleanup.
fn sweep_events(db: &rusqlite::Connection, after: Option<i64>) -> rusqlite::Result<(i64, bool)> {
    match after {
        None => db.query_row(
            "SELECT COALESCE(MAX(sequence),0) FROM orchestration_events
             WHERE application_event_version=2",
            [],
            |row| Ok((row.get(0)?, false)),
        ),
        Some(after) => db.query_row(
            "SELECT COALESCE(MAX(e.sequence),?1), COALESCE(MAX(CASE
                 WHEN e.aggregate_kind <> 'thread' THEN 0
                 WHEN e.event_type='thread.deleted' THEN 1
                 WHEN e.event_type IN ('run.updated','provider-session.updated')
                   AND json_extract(e.payload_json,'$.status') IN
                       ('stopped','error','completed','failed','cancelled','interrupted')
                   AND EXISTS (SELECT 1 FROM orchestration_v2_projection_threads t
                               WHERE t.thread_id=e.stream_id AND t.deleted_at IS NOT NULL)
                 THEN 1 ELSE 0 END),0)
             FROM orchestration_events e WHERE e.application_event_version=2 AND e.sequence>?1",
            [after],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ),
    }
}

pub(super) async fn run(dir: PathBuf, authority: Option<Arc<Authority>>) {
    let Some(authority) = authority else {
        return;
    };
    let mut swept: Option<(Instant, Value)> = None;
    let mut sequence = None;
    loop {
        let (dir, authority) = (dir.clone(), authority.clone());
        let next = tokio::task::spawn_blocking(move || {
            let rules = cleanup_settings(&dir);
            let events = super::shell::open(&dir).and_then(|db| Ok(sweep_events(&db, sequence)?));
            let due = swept
                .as_ref()
                .is_none_or(|(at, before)| *before != rules || at.elapsed().as_secs() >= 3600);
            let swept = if due || events.as_ref().is_ok_and(|(_, relevant)| *relevant) {
                sweep(&dir, "automatic", &authority.terminals);
                Some((Instant::now(), rules))
            } else {
                swept
            };
            (
                swept,
                events.ok().map(|(sequence, _)| sequence).or(sequence),
            )
        })
        .await;
        (swept, sequence) = next.unwrap_or_default();
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

fn timestamp() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// The `server.runStorageCleanup` result for one sweep.
pub(super) fn sweep(dir: &Path, trigger: &str, terminals: &Manager) -> Value {
    let _running = SWEEPING.lock().unwrap_or_else(|e| e.into_inner());
    let started = timestamp();
    checkpoint_refs::clean(dir);
    let mut entries = Vec::new();
    let failed = |reason: String, path: Value| {
        json!({"kind":"worktree","outcome":"failed","reason":reason,"path":path,
            "projectPath":null,"threadId":null,"threadTitle":null,"bytes":null,"files":null})
    };
    if let Err(error) = leftovers::retry(dir, &mut entries) {
        entries.push(failed(
            format!("Could not read the record of leftover git metadata: {error}"),
            json!(leftovers::file(dir)),
        ));
    }
    let mut pull_request = |cwd: &Path, branch: &str, default: &str| {
        git_pr::branch_pull_request(cwd, branch, default)
    };
    let now = Utc::now().timestamp_millis();
    match worktree_sweep::worktrees(dir, terminals, &mut pull_request, now) {
        Ok(found) => entries.extend(found),
        Err(error) => entries.push(failed(error.to_string(), Value::Null)),
    }
    for (kind, folder, key, label, singular) in [
        (
            "browser-artifacts",
            "browser-artifacts",
            "browserArtifactsAfterDays",
            "browser artifacts",
            "browser artifact",
        ),
        (
            "logs",
            "logs",
            "logsAfterDays",
            "rotated logs",
            "rotated log",
        ),
    ] {
        let Some(days) = retention(dir, key) else {
            continue;
        };
        let mut removed = (0u64, 0u64);
        let result = clean_files(dir, folder, key, days, kind == "logs", &mut removed);
        let (files, bytes) = removed;
        let (outcome, reason) = match result {
            Err(error) => ("failed", error),
            Ok(()) if files == 0 => ("kept", "No expired files".into()),
            Ok(()) => (
                "removed",
                format!(
                    "Removed {files} {}",
                    if files == 1 { singular } else { label }
                ),
            ),
        };
        entries.push(json!({
            "kind": kind, "outcome": outcome, "reason": reason,
            "path": null, "projectPath": null, "threadId": null, "threadTitle": null,
            "bytes": (files > 0).then_some(bytes), "files": (files > 0).then_some(files),
        }));
    }
    // Last, so the passes above still find what a deleted thread left.
    if let Err(error) = purge_deleted_threads(dir) {
        eprintln!("Could not purge deleted threads: {error}");
    }
    let count = |outcome: &str| entries.iter().filter(|e| e["outcome"] == outcome).count();
    let counts =
        json!({"removed": count("removed"), "kept": count("kept"), "failed": count("failed")});
    let freed: u64 = entries
        .iter()
        .filter(|e| e["outcome"] != "kept")
        .filter_map(|e| e["bytes"].as_u64())
        .sum();
    entries.sort_by_key(|e| match e["outcome"].as_str() {
        Some("failed") => 0,
        Some("removed") => 1,
        _ if e["kind"] == "worktree" && e["threadId"].is_null() => 2,
        _ => 3,
    });
    let omitted = entries.len().saturating_sub(REPORT_ENTRY_LIMIT);
    entries.truncate(REPORT_ENTRY_LIMIT);
    let report = json!({
        "trigger": trigger, "startedAt": started, "finishedAt": timestamp(),
        "entries": entries, "counts": counts, "omittedCount": omitted, "bytesFreed": freed,
    });
    *LATEST.lock().unwrap_or_else(|e| e.into_inner()) = report.clone();
    report
}

fn purge_deleted_threads(dir: &Path) -> rusqlite::Result<()> {
    let mut db = rusqlite::Connection::open_with_flags(
        dir.join("statev2.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
    )?;
    db.busy_timeout(Duration::from_secs(5))?;
    crate::doctor_cli::store::purge(&mut db)
}

fn clean_files(
    dir: &Path,
    folder: &str,
    key: &str,
    days: u64,
    rotated_logs: bool,
    removed: &mut (u64, u64),
) -> Result<(), String> {
    let root = dir.join(folder);
    if !root.exists() {
        return Ok(());
    }
    let deleted_logs = if rotated_logs {
        deleted_thread_logs(dir).map_err(|e| e.to_string())?
    } else {
        HashSet::new()
    };
    // A symlinked parent (a linked T3 home) is fine; a symlinked folder is not.
    let real_root = fs::canonicalize(&root).map_err(|e| e.to_string())?;
    if real_root
        != fs::canonicalize(dir)
            .map_err(|e| e.to_string())?
            .join(folder)
    {
        return Ok(());
    }
    let Some(cutoff) = days
        .checked_mul(86_400)
        .and_then(|age| SystemTime::now().checked_sub(Duration::from_secs(age)))
    else {
        return Ok(());
    };
    let sweep = Sweep {
        dir,
        root: &real_root,
        key,
        days,
        cutoff,
        rotated_logs,
        deleted_logs,
    };
    sweep.visit(&real_root, removed).map_err(|e| e.to_string())
}

struct Sweep<'a> {
    dir: &'a Path,
    root: &'a Path,
    key: &'a str,
    days: u64,
    cutoff: SystemTime,
    rotated_logs: bool,
    deleted_logs: HashSet<PathBuf>,
}

impl Sweep<'_> {
    fn visit(&self, directory: &Path, removed: &mut (u64, u64)) -> io::Result<()> {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let target = entry.path();
            let metadata = fs::symlink_metadata(&target)?;
            if metadata.is_symlink() || fs::canonicalize(&target)? != target {
                continue;
            }
            if metadata.is_dir() {
                if self.rotated_logs {
                    self.visit(&target, removed)?;
                }
                continue;
            }
            let expendable = metadata.is_file()
                && (!self.rotated_logs
                    || is_rotated(&entry.file_name().to_string_lossy())
                    || target
                        .strip_prefix(self.root)
                        .is_ok_and(|relative| self.deleted_logs.contains(relative)));
            if expendable && metadata.modified()? < self.cutoff {
                // A rule changed mid-sweep must not delete under the old one.
                if retention(self.dir, self.key) != Some(self.days) {
                    return Ok(());
                }
                fs::remove_file(&target)?;
                removed.0 += 1;
                removed.1 += metadata.len();
            }
        }
        Ok(())
    }
}

fn is_rotated(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(stem, number)| {
        !number.is_empty()
            && number.bytes().all(|b| b.is_ascii_digit())
            && (stem.ends_with(".log") || stem.ends_with(".ndjson"))
    })
}

fn provider_log(thread: &str) -> PathBuf {
    let mut segment =
        super::attachments::thread_segment(thread).unwrap_or_else(|_| "_global".into());
    if segment != "_global" && thread.encode_utf16().count() > 80 {
        let hash = format!("{:x}", sha2::Sha256::digest(thread.as_bytes()));
        segment = format!("{segment}-{}", &hash[..16]);
    }
    Path::new("provider").join(format!("events.{segment}.log"))
}

// A deleted thread's base provider log is never rotated, so only its tombstone marks it as expired.
fn deleted_thread_logs(dir: &Path) -> rusqlite::Result<HashSet<PathBuf>> {
    let db = rusqlite::Connection::open_with_flags(
        dir.join("statev2.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    db.busy_timeout(Duration::from_secs(5))?;
    let mut statement = db.prepare(
        "SELECT thread_id, deleted_at IS NOT NULL FROM orchestration_v2_projection_threads",
    )?;
    let mut live = HashSet::new();
    let mut deleted = HashSet::new();
    for row in statement.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get(1)?)))? {
        let (thread, gone): (String, bool) = row?;
        if gone { &mut deleted } else { &mut live }.insert(provider_log(&thread));
    }
    // Thread ids that share a file name keep it while any of them is live.
    Ok(&deleted - &live)
}

#[cfg(test)]
mod tests {
    use super::*;

    use sha2::Digest;

    const SENTINEL_AGE: Duration = Duration::from_secs(30 * 86_400);

    #[test]
    fn only_relevant_new_events_wake_cleanup() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE orchestration_events(sequence INTEGER PRIMARY KEY, application_event_version,
                aggregate_kind, event_type, stream_id, payload_json);
             CREATE TABLE orchestration_v2_projection_threads(thread_id, deleted_at);
             INSERT INTO orchestration_v2_projection_threads VALUES ('gone','gone'),('live',NULL);
             INSERT INTO orchestration_events VALUES (1,2,'thread','thread.deleted','gone','{}');",
        )
        .unwrap();
        assert_eq!(sweep_events(&db, None).unwrap(), (1, false));
        db.execute_batch(
            r#"INSERT INTO orchestration_events VALUES
                (2,2,'thread','run.updated','live','{"status":"completed"}'),
                (3,1,'thread','thread.deleted','legacy','{}'),
                (4,2,'thread','thread.deleted','gone','{}'),
                (5,2,'thread','run.updated','gone','{"status":"cancelled"}');"#,
        )
        .unwrap();
        assert_eq!(sweep_events(&db, Some(1)).unwrap(), (5, true));
        assert_eq!(sweep_events(&db, Some(4)).unwrap(), (5, true));
        assert_eq!(sweep_events(&db, Some(5)).unwrap(), (5, false));
        db.execute_batch(
            r#"INSERT INTO orchestration_events VALUES
                (6,2,'thread','run.updated','live','{"status":"completed"}');"#,
        )
        .unwrap();
        assert_eq!(sweep_events(&db, Some(5)).unwrap(), (6, false));
    }

    fn file(root: &Path, name: &str, old: bool) -> PathBuf {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"1234").unwrap();
        if old {
            let file = fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(SystemTime::now() - SENTINEL_AGE).unwrap();
        }
        path
    }

    fn state(rules: Value, threads: &[(&str, bool)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("settings.json"),
            json!({"storageCleanup": rules}).to_string(),
        )
        .unwrap();
        let db = rusqlite::Connection::open(dir.path().join("statev2.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE orchestration_v2_projection_threads(thread_id TEXT, deleted_at TEXT)",
        )
        .unwrap();
        for (thread, deleted) in threads {
            db.execute(
                "INSERT INTO orchestration_v2_projection_threads VALUES(?1, ?2)",
                (thread, deleted.then_some("2026-01-01T00:00:00.000Z")),
            )
            .unwrap();
        }
        dir
    }

    #[test]
    fn removes_expired_artifacts_rotated_logs_and_deleted_thread_logs_only() {
        // A delegated id is longer than the 80-character segment, so Node adds a hash to it.
        let delegated = format!("Delegated:{}", "a".repeat(90));
        let hashed = format!(
            "provider/events.delegated-{}-{}.log",
            "a".repeat(70),
            &format!("{:x}", &sha2::Sha256::digest(delegated.as_bytes()))[..16]
        );
        let dir = state(
            json!({"browserArtifactsAfterDays": 7, "logsAfterDays": 7}),
            &[
                ("Gone Thread", true),
                ("live", false),
                (&delegated, true),
                // Two ids that share a file name keep it while either is live.
                ("shared", true),
                ("Shared", false),
            ],
        );
        let artifacts = dir.path().join("browser-artifacts");
        let logs = dir.path().join("logs");
        let removed = [
            file(&artifacts, "old.webm", true),
            file(&logs, "server.trace.ndjson.1", true),
            file(&logs, "provider/events.live.log.12", true),
            file(&logs, "provider/events.gone-thread.log", true),
            file(&logs, &hashed, true),
        ];
        let kept = [
            file(&artifacts, "new.webm", false),
            file(&artifacts, "nested/old.webm", true),
            file(&logs, "server.trace.ndjson", true),
            file(&logs, "server.trace.ndjson.2", false),
            file(&logs, "notes.txt.1", true),
            file(&logs, "provider/events.live.log", true),
            file(&logs, "provider/events.shared.log", true),
            file(&logs, "provider/events.unknown.log", true),
        ];

        let report = sweep(dir.path(), "manual", &Manager::new(dir.path()));

        for path in removed {
            assert!(!path.exists(), "{}", path.display());
        }
        for path in kept {
            assert!(path.exists(), "{}", path.display());
        }
        assert_eq!(report["trigger"], "manual");
        assert_eq!(report["counts"], json!({"removed":2,"kept":0,"failed":0}));
        assert_eq!(report["bytesFreed"], 20);
        assert_eq!(report["omittedCount"], 0);
        assert_eq!(
            report["entries"],
            json!([
                {"kind":"browser-artifacts","outcome":"removed","reason":"Removed 1 browser artifact",
                 "path":null,"projectPath":null,"threadId":null,"threadTitle":null,"bytes":4,"files":1},
                {"kind":"logs","outcome":"removed","reason":"Removed 4 rotated logs",
                 "path":null,"projectPath":null,"threadId":null,"threadTitle":null,"bytes":16,"files":4},
            ])
        );
    }

    #[test]
    fn only_categories_with_a_rule_are_reported() {
        let dir = state(json!({"logsAfterDays": 7}), &[]);
        let artifact = file(&dir.path().join("browser-artifacts"), "old.webm", true);
        let report = sweep(dir.path(), "automatic", &Manager::new(dir.path()));
        assert!(artifact.exists());
        assert_eq!(
            report["entries"],
            json!([{"kind":"logs","outcome":"kept","reason":"No expired files",
                    "path":null,"projectPath":null,"threadId":null,"threadTitle":null,"bytes":null,"files":null}])
        );
        assert_eq!(report["counts"], json!({"removed":0,"kept":1,"failed":0}));

        let unruled = state(json!({}), &[]);
        let log = file(&unruled.path().join("logs"), "server.trace.ndjson.1", true);
        assert_eq!(sweep(unruled.path(), "manual", &Manager::new(unruled.path()))["entries"], json!([]));
        assert!(log.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_folder_or_file_is_never_followed() {
        use std::os::unix::fs::symlink;
        let outside = tempfile::tempdir().unwrap();
        let precious = file(outside.path(), "precious.log.1", true);
        let dir = state(
            json!({"browserArtifactsAfterDays": 7, "logsAfterDays": 7}),
            &[],
        );
        symlink(outside.path(), dir.path().join("browser-artifacts")).unwrap();
        let logs = dir.path().join("logs");
        fs::create_dir(&logs).unwrap();
        symlink(outside.path(), logs.join("linked")).unwrap();
        symlink(&precious, logs.join("linked.log.1")).unwrap();
        sweep(dir.path(), "manual", &Manager::new(dir.path()));
        assert!(precious.exists());
    }
}
