use rusqlite::{Connection, OpenFlags};
use std::{
    path::Path,
    sync::mpsc::{self, RecvTimeoutError, SyncSender},
    thread::{self, JoinHandle},
    time::Duration,
};

const IDLE: Duration = Duration::from_millis(100);

pub struct Checkpointer {
    signal: Option<SyncSender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Checkpointer {
    pub fn start(writer: &Connection, file: &Path) -> Option<Self> {
        if rusqlite::version_number() < 3_051_000 {
            eprintln!(
                "SQLite {} has no NOOP checkpoint; using writer checkpoints",
                rusqlite::version()
            );
            return None;
        }
        match Self::open(writer, file) {
            Ok(worker) => Some(worker),
            Err(error) => {
                eprintln!("SQLite checkpoint worker unavailable: {error}");
                None
            }
        }
    }

    fn open(writer: &Connection, file: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let db = Connection::open_with_flags(file, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.pragma_update(None, "checkpoint_fullfsync", true)?;
        let (signal, receiver) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("sqlite-checkpoint".into())
            .spawn(move || {
                let mut pending = false;
                loop {
                    let force = if pending {
                        match receiver.recv_timeout(IDLE) {
                            Ok(()) => false,
                            Err(RecvTimeoutError::Timeout) => true,
                            Err(RecvTimeoutError::Disconnected) => break,
                        }
                    } else if receiver.recv().is_ok() {
                        false
                    } else {
                        break;
                    };
                    match check(&db, force) {
                        Ok(retry) => pending = retry,
                        Err(error) => {
                            eprintln!("SQLite checkpoint worker stopped: {error}");
                            break;
                        }
                    }
                }
            })?;
        let worker = Self {
            signal: Some(signal),
            thread: Some(thread),
        };
        writer.pragma_update(None, "wal_autocheckpoint", 10_000)?;
        Ok(worker)
    }

    pub fn notify(&self) {
        if let Some(signal) = &self.signal {
            let _ = signal.try_send(());
        }
    }
}

impl Drop for Checkpointer {
    fn drop(&mut self) {
        drop(self.signal.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn frames(db: &Connection) -> rusqlite::Result<(i64, i64)> {
    db.query_row("PRAGMA wal_checkpoint(NOOP)", [], |row| {
        Ok((row.get(1)?, row.get(2)?))
    })
}

fn check(db: &Connection, force: bool) -> rusqlite::Result<bool> {
    let (log, before) = frames(db)?;
    if log <= before {
        return Ok(false);
    }
    if !force && log - before < 1000 {
        // Idle catch-up exists for frames a checkpoint left behind. Before the first checkpoint,
        // wait for the threshold, as SQLite's own autocheckpoint does.
        return Ok(before > 0);
    }
    db.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()))?;
    let (log, after) = frames(db)?;
    if force && log <= after {
        let auto_vacuum: i64 = db.query_row("PRAGMA auto_vacuum", [], |row| row.get(0))?;
        if auto_vacuum == 2 {
            let freelist: i64 = db.query_row("PRAGMA freelist_count", [], |row| row.get(0))?;
            if freelist > 256 {
                db.execute_batch("PRAGMA incremental_vacuum(256)")?;
            }
        }
    }
    // A reader holding the WAL open gets one retry on the next write.
    Ok(log > after && (!force || after > before))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_reader_and_idle_catchup() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("wal.sqlite");
        let writer = Connection::open(&file).unwrap();
        writer
            .execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE messages(id);")
            .unwrap();
        let reader = Connection::open(&file).unwrap();
        reader
            .execute_batch("BEGIN; SELECT * FROM messages;")
            .unwrap();
        writer
            .execute_batch("INSERT INTO messages VALUES(1)")
            .unwrap();
        let db = Connection::open(&file).unwrap();
        assert!(!check(&db, false).unwrap());
        assert!(check(&db, true).unwrap());
        assert!(!check(&db, true).unwrap());
        let (log, checkpointed) = frames(&db).unwrap();
        assert!(log > checkpointed);
        reader.execute_batch("COMMIT").unwrap();
        let worker = Checkpointer::start(&writer, &file).unwrap();
        worker.notify();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let (log, checkpointed) = frames(&db).unwrap();
            if log == checkpointed {
                break;
            }
            assert!(std::time::Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn short_pause_before_the_first_checkpoint_does_not_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("wal.sqlite");
        let writer = Connection::open(&file).unwrap();
        writer
            .execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE messages(id);")
            .unwrap();
        let worker = Checkpointer::start(&writer, &file).unwrap();
        writer
            .execute_batch("INSERT INTO messages VALUES(1)")
            .unwrap();
        worker.notify();
        thread::sleep(IDLE * 5);
        let probe = Connection::open(&file).unwrap();
        let (log, checkpointed) = frames(&probe).unwrap();
        assert!(log > 0);
        assert_eq!(checkpointed, 0);
    }
}
