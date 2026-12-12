use rusqlite::{Connection, OpenFlags};
use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

const STARTUP_DELAY: Duration = Duration::from_secs(30);
const GC_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
const SETTLE_LOG_KEEP: usize = 50;
const LOG_MAX_AGE: Duration = Duration::from_secs(14 * 24 * 60 * 60);
const LEGACY_PRUNE_BATCH: i64 = 500;
const LEGACY_PRUNE_MAX_BATCHES: usize = 4;

pub(super) async fn run(dir: PathBuf) {
    tokio::time::sleep(STARTUP_DELAY).await;
    loop {
        let state_dir = dir.clone();
        let _ = tokio::task::spawn_blocking(move || sweep(&state_dir)).await;
        tokio::time::sleep(GC_INTERVAL).await;
    }
}

fn sweep(dir: &Path) {
    remove_superseded_caches(dir);
    crate::connect_cli::relay::prune_replay_markers(dir);
    prune_settle_logs(
        &dir.join("logs").join("settle-scripts"),
        SETTLE_LOG_KEEP,
        LOG_MAX_AGE,
    );
    prune_old_files(&dir.join("logs").join("terminals"), LOG_MAX_AGE);
    prune_legacy_v1_events(&dir.join("statev2.sqlite"));
}

fn remove_superseded_caches(dir: &Path) {
    let pairs = [
        (
            "usage-scan-cache-rust-v1.json.zst",
            "usage-scan-cache-v18.json",
        ),
        (
            "usage-cursor-account-cache-rust-v1.json",
            "usage-cursor-account-cache-v2.json",
        ),
    ];
    for (rust_cache, legacy_cache) in pairs {
        if dir.join(rust_cache).is_file() {
            let legacy = dir.join(legacy_cache);
            if legacy.is_file() {
                let _ = fs::remove_file(legacy);
            }
        }
    }
}

fn prune_settle_logs(dir: &Path, keep: usize, max_age: Duration) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        files.push((modified, path));
    }
    files.sort_by(|a, b| b.0.cmp(&a.0));
    for (index, (modified, path)) in files.into_iter().enumerate() {
        let expired = now.duration_since(modified).is_ok_and(|age| age > max_age);
        if index >= keep || expired {
            let _ = fs::remove_file(path);
        }
    }
}

fn prune_old_files(dir: &Path, max_age: Duration) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if now.duration_since(modified).is_ok_and(|age| age > max_age) {
            let _ = fs::remove_file(path);
        }
    }
}

fn prune_legacy_v1_events(db_path: &Path) {
    if !db_path.is_file() {
        return;
    }
    let Ok(db) = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_WRITE) else {
        return;
    };
    if db.busy_timeout(Duration::from_secs(2)).is_err() {
        return;
    }
    for _ in 0..LEGACY_PRUNE_MAX_BATCHES {
        let deleted = db.execute(
            "DELETE FROM orchestration_events WHERE rowid IN (
                SELECT e.rowid FROM orchestration_events e
                JOIN orchestration_v2_legacy_imports i ON i.thread_id = e.stream_id
                WHERE e.application_event_version = 1
                  AND e.aggregate_kind = 'thread'
                  AND i.transcript_imported_at IS NOT NULL
                LIMIT ?1
            )",
            [LEGACY_PRUNE_BATCH],
        );
        match deleted {
            Ok(n) if (n as i64) < LEGACY_PRUNE_BATCH => break,
            Ok(_) => {}
            Err(_) => break,
        }
    }
    if let Ok(2) = db.query_row("PRAGMA auto_vacuum", [], |row| row.get::<_, i64>(0)) {
        if let Ok(freelist) = db.query_row("PRAGMA freelist_count", [], |row| row.get::<_, i64>(0))
        {
            if freelist > 256 {
                let _ = db.execute_batch("PRAGMA incremental_vacuum(256)");
            }
        }
    }
    let _ = io::ErrorKind::Other;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_legacy_caches_only_when_rust_cache_exists() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("usage-scan-cache-v18.json");
        fs::write(&legacy, b"legacy").unwrap();
        remove_superseded_caches(dir.path());
        assert!(legacy.is_file());

        fs::write(
            dir.path().join("usage-scan-cache-rust-v1.json.zst"),
            b"rust",
        )
        .unwrap();
        remove_superseded_caches(dir.path());
        assert!(!legacy.exists());
    }

    #[test]
    fn prunes_excess_settle_logs_keeping_newest() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("logs").join("settle-scripts");
        fs::create_dir_all(&logs).unwrap();
        for i in 0..5 {
            fs::write(logs.join(format!("settle-{i}.log")), b"ok").unwrap();
        }
        prune_settle_logs(&logs, 3, Duration::from_secs(3600));
        let remaining = fs::read_dir(&logs).unwrap().count();
        assert_eq!(remaining, 3);
    }
}
