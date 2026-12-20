//! Tells sockets the database changed, so the sidebar doesn't wait for their next tick.

use super::{Connection, Duration, Path, open};
use std::sync::{
    Arc, Mutex, PoisonError,
    atomic::{AtomicU64, Ordering},
};
use std::time::Instant;
use tokio::sync::watch;

/// How long the last sidebar rebuild took, which paces the signals.
pub(super) static REBUILD_MICROS: AtomicU64 = AtomicU64::new(0);
const POLL: Duration = Duration::from_millis(20);

pub(crate) type Commits = Arc<Mutex<Option<watch::Sender<Instant>>>>;

/// Signals commits by any process until no one listens, with the time each was seen. It reads
/// SQLite's change counter, because not every writer is in this process to announce itself.
/// Signals are at least 100 ms and nine rebuilds apart, which bounds what a busy database costs.
pub(crate) fn commits(slot: &Commits, dir: &Path) -> watch::Receiver<Instant> {
    let mut current = slot.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(sender) = &*current {
        return sender.subscribe();
    }
    let (sender, receiver) = watch::channel(Instant::now());
    *current = Some(sender.clone());
    let (slot, dir) = (slot.clone(), dir.to_owned());
    std::thread::spawn(move || {
        let mut db: Option<Connection> = None;
        let mut seen = None;
        loop {
            {
                let mut current = slot.lock().unwrap_or_else(PoisonError::into_inner);
                if sender.is_closed() {
                    *current = None;
                    return;
                }
            }
            if db.is_none() {
                db = open(&dir).ok();
            }
            let version = db.as_ref().and_then(|db| {
                db.query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))
                    .ok()
            });
            if version.is_none() {
                // Replace a connection that stops answering; a new one counts afresh.
                (db, seen) = (None, None);
            }
            // The first reading signals too: a commit may have landed before it.
            if version.is_some() && version != seen {
                seen = version;
                sender.send_replace(Instant::now());
                let rebuild = Duration::from_micros(REBUILD_MICROS.load(Ordering::Relaxed));
                let gap =
                    (rebuild * 9).clamp(Duration::from_millis(80), Duration::from_millis(500));
                std::thread::sleep(gap);
            }
            std::thread::sleep(POLL);
        }
    });
    receiver
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn another_connections_commit_is_signalled() {
        let dir = tempfile::tempdir().unwrap();
        let writer = Connection::open(dir.path().join("statev2.sqlite")).unwrap();
        writer
            .execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE t(x)")
            .unwrap();
        let slot = Commits::default();
        let mut signals = commits(&slot, dir.path());
        let mut also = commits(&slot, dir.path());
        let limit = Duration::from_secs(10);
        tokio::time::timeout(limit, signals.changed())
            .await
            .unwrap()
            .unwrap();
        also.mark_unchanged();
        writer.execute_batch("INSERT INTO t VALUES (1)").unwrap();
        tokio::time::timeout(limit, signals.changed())
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(limit, also.changed())
            .await
            .unwrap()
            .unwrap();
    }
}
