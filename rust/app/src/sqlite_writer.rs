use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};

use crate::sqlite_checkpoint::Checkpointer;

pub(crate) type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

const BUSY_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_BATCH: usize = 64;
const QUEUE_CAPACITY: usize = 1024;

type TxOp = Box<dyn FnOnce(&Transaction<'_>) -> Result<()> + Send>;

struct QueuedTx {
    op: TxOp,
    reply: SyncSender<Result<()>>,
}

static WRITERS: OnceLock<Mutex<HashMap<PathBuf, Arc<SqliteWriter>>>> = OnceLock::new();

pub(crate) fn is_sqlite_busy(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(err) = current {
        if let Some(rusqlite::Error::SqliteFailure(failure, _)) =
            err.downcast_ref::<rusqlite::Error>()
        {
            return matches!(
                failure.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            );
        }
        current = err.source();
    }
    false
}

pub(crate) fn retry_busy<T>(stop: &AtomicBool, mut op: impl FnMut() -> Result<T>) -> Result<T> {
    const MAX_WAIT: Duration = Duration::from_secs(30);
    let started = Instant::now();
    let mut delay = Duration::from_millis(50);
    loop {
        match op() {
            Ok(value) => return Ok(value),
            Err(error)
                if is_sqlite_busy(error.as_ref())
                    && !stop.load(Ordering::Acquire)
                    && started.elapsed() < MAX_WAIT =>
            {
                thread::sleep(delay);
                delay = (delay * 2).min(Duration::from_millis(500));
            }
            Err(error) => return Err(error),
        }
    }
}

/// Single-writer actor for `statev2.sqlite` that serializes in-process writes in FIFO order,
/// micro-batches queued transactions into a single `BEGIN IMMEDIATE ... COMMIT`, and drives
/// passive background WAL checkpoints.
pub(crate) struct SqliteWriter {
    sender: SyncSender<QueuedTx>,
}

impl SqliteWriter {
    pub(crate) fn for_dir(dir: &Path) -> Result<Arc<Self>> {
        let file = dir.join("statev2.sqlite");
        let key = fs::canonicalize(&file).unwrap_or_else(|_| file.clone());
        let map = WRITERS.get_or_init(|| Mutex::new(HashMap::new()));
        let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.get(&key) {
            return Ok(Arc::clone(existing));
        }
        let writer = Arc::new(Self::spawn(&file)?);
        guard.insert(key, Arc::clone(&writer));
        Ok(writer)
    }

    fn spawn(file: &Path) -> Result<Self> {
        let path = file.to_owned();
        let (sender, receiver) = mpsc::sync_channel::<QueuedTx>(QUEUE_CAPACITY);
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<()>>(1);
        thread::Builder::new()
            .name("t3-sqlite-writer".into())
            .spawn(move || {
                let mut db = match open_writer(&path) {
                    Ok(db) => {
                        let _ = ready_tx.send(Ok(()));
                        db
                    }
                    Err(error) => {
                        let _ = ready_tx.send(Err(error));
                        return;
                    }
                };
                let checkpointer = Checkpointer::start(&db, &path);
                while let Ok(first) = receiver.recv() {
                    let mut batch = Vec::with_capacity(8);
                    batch.push(first);
                    while batch.len() < MAX_BATCH {
                        match receiver.try_recv() {
                            Ok(next) => batch.push(next),
                            Err(_) => break,
                        }
                    }
                    flush_batch(&mut db, batch);
                    if let Some(cp) = &checkpointer {
                        cp.notify();
                    }
                }
            })?;
        ready_rx
            .recv()
            .map_err(|_| -> Box<dyn std::error::Error + Send + Sync> {
                "SQLite writer thread exited during startup".into()
            })??;
        Ok(Self { sender })
    }

    /// Runs `f` inside an `IMMEDIATE` transaction on the serialized writer thread.
    pub(crate) fn write<T, F>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let (reply_tx, reply_rx) = mpsc::sync_channel::<Result<()>>(1);
        let slot: Arc<Mutex<Option<T>>> = Arc::new(Mutex::new(None));
        let slot_writer = Arc::clone(&slot);
        let op: TxOp = Box::new(move |tx| {
            let value = f(tx)?;
            *slot_writer.lock().unwrap_or_else(|e| e.into_inner()) = Some(value);
            Ok(())
        });
        self.sender
            .send(QueuedTx {
                op,
                reply: reply_tx,
            })
            .map_err(|_| "SQLite writer channel closed")?;
        reply_rx
            .recv()
            .map_err(|_| "SQLite writer dropped reply")??;
        let value = slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .ok_or("SQLite writer missing return value")?;
        Ok(value)
    }
}

fn open_writer(file: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(file, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    db.busy_timeout(BUSY_TIMEOUT)?;
    db.set_prepared_statement_cache_capacity(200);
    db.execute_batch(
        "PRAGMA synchronous = NORMAL;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -65536;
         PRAGMA mmap_size = 268435456;",
    )?;
    Ok(db)
}

fn flush_batch(db: &mut Connection, mut batch: Vec<QueuedTx>) {
    if batch.len() == 1 {
        let item = batch.pop().unwrap();
        let res = (|| -> Result<()> {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            (item.op)(&tx)?;
            tx.commit()?;
            Ok(())
        })();
        let _ = item.reply.send(res);
        return;
    }

    // Multiple queued writes: execute all inside one BEGIN IMMEDIATE ... COMMIT,
    // using savepoints so an individual application error does not abort siblings.
    let tx = match db.transaction_with_behavior(TransactionBehavior::Immediate) {
        Ok(tx) => tx,
        Err(error) => {
            let msg = error.to_string();
            for item in batch {
                let _ = item.reply.send(Err(msg.clone().into()));
            }
            return;
        }
    };

    let mut replies: Vec<(SyncSender<Result<()>>, Result<()>)> = Vec::with_capacity(batch.len());
    for item in batch {
        let res = (|| -> Result<()> {
            tx.execute_batch("SAVEPOINT t3_batch_item")?;
            match (item.op)(&tx) {
                Ok(()) => {
                    tx.execute_batch("RELEASE SAVEPOINT t3_batch_item")?;
                    Ok(())
                }
                Err(error) => {
                    let _ = tx.execute_batch(
                        "ROLLBACK TO SAVEPOINT t3_batch_item; RELEASE SAVEPOINT t3_batch_item;",
                    );
                    Err(error)
                }
            }
        })();
        replies.push((item.reply, res));
    }

    match tx.commit() {
        Ok(()) => {
            for (reply, res) in replies {
                let _ = reply.send(res);
            }
        }
        Err(error) => {
            let msg = error.to_string();
            for (reply, res) in replies {
                let _ = reply.send(match res {
                    Ok(()) => Err(msg.clone().into()),
                    Err(e) => Err(e),
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn writer_serializes_and_batches_concurrent_writes_without_busy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("statev2.sqlite");
        {
            let db = Connection::open(&path).unwrap();
            db.execute_batch(
                "PRAGMA journal_mode=WAL; CREATE TABLE items(id INTEGER PRIMARY KEY, val TEXT);",
            )
            .unwrap();
        }
        let writer = SqliteWriter::for_dir(dir.path()).unwrap();
        let ok_count = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for t in 0..8 {
            let writer = Arc::clone(&writer);
            let ok_count = Arc::clone(&ok_count);
            handles.push(thread::spawn(move || {
                for i in 0..25 {
                    let val = format!("t{t}-i{i}");
                    writer
                        .write(move |tx| {
                            tx.execute("INSERT INTO items(val) VALUES (?1)", [&val])?;
                            Ok(())
                        })
                        .unwrap();
                    ok_count.fetch_add(1, Ordering::Relaxed);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(ok_count.load(Ordering::Relaxed), 200);
        let db = Connection::open(&path).unwrap();
        let total: i64 = db
            .query_row("SELECT count(*) FROM items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(total, 200);
    }

    #[test]
    fn batch_isolates_failing_savepoint_from_siblings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("statev2.sqlite");
        {
            let db = Connection::open(&path).unwrap();
            db.execute_batch(
                "PRAGMA journal_mode=WAL; CREATE TABLE items(id INTEGER PRIMARY KEY, val TEXT);",
            )
            .unwrap();
        }
        let mut db = open_writer(&path).unwrap();
        let (tx1, rx1) = mpsc::sync_channel(1);
        let (tx2, rx2) = mpsc::sync_channel(1);
        let (tx3, rx3) = mpsc::sync_channel(1);
        flush_batch(
            &mut db,
            vec![
                QueuedTx {
                    op: Box::new(|tx| {
                        tx.execute("INSERT INTO items(val) VALUES ('first')", [])?;
                        Ok(())
                    }),
                    reply: tx1,
                },
                QueuedTx {
                    op: Box::new(|tx| {
                        tx.execute("INSERT INTO items(val) VALUES ('rolled_back')", [])?;
                        Err("boom".into())
                    }),
                    reply: tx2,
                },
                QueuedTx {
                    op: Box::new(|tx| {
                        tx.execute("INSERT INTO items(val) VALUES ('third')", [])?;
                        Ok(())
                    }),
                    reply: tx3,
                },
            ],
        );
        assert!(rx1.recv().unwrap().is_ok());
        assert!(rx2.recv().unwrap().is_err());
        assert!(rx3.recv().unwrap().is_ok());

        let vals: Vec<String> = db
            .prepare("SELECT val FROM items ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(vals, vec!["first", "third"]);
    }
}
