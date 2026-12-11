//! Node's storageCleanup for its two file categories, browser artifacts and rotated logs.
//! The worktree rules are not served yet, so the capability stays unadvertised.

use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant, SystemTime},
};

pub(super) fn latest() -> Value {
    Value::Null
}

/// The `server.runStorageCleanup` result for one sweep.
pub(super) fn sweep(_dir: &Path, _trigger: &str) -> Value {
    Value::Null
}

#[cfg(test)]
mod tests {
    use super::*;

    use sha2::Digest;

    const SENTINEL_AGE: Duration = Duration::from_secs(30 * 86_400);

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

        let report = sweep(dir.path(), "manual");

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
        assert_eq!(latest(), report);
    }

    #[test]
    fn only_categories_with_a_rule_are_reported() {
        let dir = state(json!({"logsAfterDays": 7}), &[]);
        let artifact = file(&dir.path().join("browser-artifacts"), "old.webm", true);
        let report = sweep(dir.path(), "automatic");
        assert!(artifact.exists());
        assert_eq!(
            report["entries"],
            json!([{"kind":"logs","outcome":"kept","reason":"No expired files",
                    "path":null,"projectPath":null,"threadId":null,"threadTitle":null,"bytes":null,"files":null}])
        );
        assert_eq!(report["counts"], json!({"removed":0,"kept":1,"failed":0}));

        let unruled = state(json!({}), &[]);
        let log = file(&unruled.path().join("logs"), "server.trace.ndjson.1", true);
        assert_eq!(sweep(unruled.path(), "manual")["entries"], json!([]));
        assert!(log.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_folder_or_file_is_never_followed() {
        use std::os::unix::fs::symlink;
        let outside = tempfile::tempdir().unwrap();
        let precious = file(outside.path(), "precious.log.1", true);
        let dir = state(json!({"browserArtifactsAfterDays": 7, "logsAfterDays": 7}), &[]);
        symlink(outside.path(), dir.path().join("browser-artifacts")).unwrap();
        let logs = dir.path().join("logs");
        fs::create_dir(&logs).unwrap();
        symlink(outside.path(), logs.join("linked")).unwrap();
        symlink(&precious, logs.join("linked.log.1")).unwrap();
        sweep(dir.path(), "manual");
        assert!(precious.exists());
    }
}
