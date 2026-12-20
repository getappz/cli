//! Node's persistence/DatabaseStorage: what Settings shows about the database file, the pass
//! that prunes superseded events, and the one that returns free pages to disk.

use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

// The files Node's server uses, beside the database.
const REQUEST: &str = "reclaim-requested";
const FAILURE: &str = "reclaim-failed";

// Bound each reclaim pass to one minute of churn.
const RECLAIM_PAGES_PER_PASS: u32 = 1024;
const RECLAIM_INTERVAL: Duration = Duration::from_secs(60);

// Node's COMPACTION_INTERVAL, and the stamp both servers leave so a restart does not repeat a pass.
const COMPACTION_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
const STAMP: &str = "compacted-at-v2";
// The pass works a tenth of the time, as Node's does, in longer slices: any commit makes the
// sidebar and open threads read again, so its commits come in fewer bursts.
const SLICE: Duration = Duration::from_millis(250);

pub(super) async fn run(dir: PathBuf) {
    tokio::join!(compact_periodically(dir.clone()), reclaim_periodically(dir));
}

fn now_millis() -> u64 {
    SystemTime::UNIX_EPOCH
        .elapsed()
        .map_or(0, |since| since.as_millis() as u64)
}

/// A first pass waits at least a minute, and otherwise for what is left of the interval.
fn first_pass_delay(dir: &Path) -> Duration {
    let last: Option<u64> = fs::read_to_string(dir.join(STAMP))
        .ok()
        .and_then(|stamp| stamp.trim().parse().ok());
    let due = last.map_or(Duration::ZERO, |last| {
        Duration::from_millis(
            (last + COMPACTION_INTERVAL.as_millis() as u64).saturating_sub(now_millis()),
        )
    });
    due.clamp(Duration::from_secs(60), COMPACTION_INTERVAL)
}

/// Ends the pass's blocking thread when the server drops this task, so shutdown does not wait.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

async fn compact_periodically(dir: PathBuf) {
    let mut wait = first_pass_delay(&dir);
    loop {
        tokio::time::sleep(wait).await;
        wait = COMPACTION_INTERVAL;
        let guard = StopOnDrop(Arc::default());
        let (dir, stop) = (dir.clone(), guard.0.clone());
        let pass = tokio::task::spawn_blocking(move || compact(&dir, &stop)).await;
        let failure = match pass {
            Ok(result) => result.err().map(|error| error.to_string()),
            Err(panicked) => Some(panicked.to_string()),
        };
        if let Some(error) = failure {
            eprintln!("Orchestration history compaction failed: {error}");
        }
    }
}

/// Sleeps in steps, so a stop is noticed within one.
fn pause(mut time: Duration, stop: &AtomicBool) {
    while !time.is_zero() && !stop.load(Ordering::Relaxed) {
        let step = time.min(Duration::from_millis(50));
        std::thread::sleep(step);
        time -= step;
    }
}

fn compact(dir: &Path, stop: &AtomicBool) -> rusqlite::Result<()> {
    let mut db = open(
        &dir.join("statev2.sqlite"),
        OpenFlags::SQLITE_OPEN_READ_WRITE,
    )?;
    db.busy_timeout(Duration::from_secs(10))?;
    let mut slice = Instant::now();
    let deleted = crate::doctor_cli::store::prune(&mut db, &mut || {
        let elapsed = slice.elapsed();
        if elapsed >= SLICE {
            pause(elapsed * 9, stop);
            slice = Instant::now();
        }
        !stop.load(Ordering::Relaxed)
    })?;
    if stop.load(Ordering::Relaxed) {
        return Ok(());
    }
    // Only the schedule reads it, so a failed write just brings the next pass forward.
    let _ = fs::write(dir.join(STAMP), now_millis().to_string());
    if deleted > 0 {
        println!("Compacted orchestration history: {deleted} events removed.");
    }
    Ok(())
}

async fn reclaim_periodically(dir: PathBuf) {
    let database = dir.join("statev2.sqlite");
    loop {
        tokio::time::sleep(RECLAIM_INTERVAL).await;
        let database = database.clone();
        let pass = tokio::task::spawn_blocking(move || reclaim(&database)).await;
        if let Ok(Err(error)) = pass {
            eprintln!("Database space reclamation failed: {error}");
        }
    }
}

fn open(database: &Path, flags: OpenFlags) -> rusqlite::Result<Connection> {
    let db = Connection::open_with_flags(database, flags)?;
    db.busy_timeout(Duration::from_secs(2))?;
    Ok(db)
}

fn pragma(db: &Connection, name: &str) -> rusqlite::Result<i64> {
    db.pragma_query_value(None, name, |row| row.get(0))
}

/// The background service starts the server again after it exits.
pub(super) fn restartable() -> bool {
    std::env::var_os(crate::service_state::LAUNCHER_ENV).is_some_and(|value| value == "1")
}

/// `doctor --base-dir` repairs `<base>/userdata`, so only that state directory has a base here.
fn doctor_base(dir: &Path) -> Option<&Path> {
    dir.parent()
        .filter(|_| dir.file_name().is_some_and(|name| name == "userdata"))
}

/// The `server.getDatabaseStorage` value, or null where `doctor` would repair another database.
pub(super) fn status(dir: &Path) -> rusqlite::Result<Value> {
    let Some(base) = doctor_base(dir) else {
        return Ok(Value::Null);
    };
    let db = open(
        &dir.join("statev2.sqlite"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let page_size = pragma(&db, "page_size")?;
    let mut status = json!({
        "databaseBytes": pragma(&db, "page_count")? * page_size,
        "reclaimableBytes": pragma(&db, "freelist_count")? * page_size,
        "incrementalVacuumEnabled": pragma(&db, "auto_vacuum")? == 2,
        "compactCommand": compact_command(base),
        "canReclaim": restartable(),
    });
    if let Ok(failure) = fs::read_to_string(dir.join(FAILURE)) {
        status["reclaimFailure"] = failure.into();
    }
    Ok(status)
}

/// The offline repair for this server's own binary, quoted for the host shell as Node's is.
fn compact_command(base: &Path) -> String {
    let program = std::env::current_exe().unwrap_or_else(|_| "appz-code".into());
    let program = shell_word(&program.to_string_lossy());
    // PowerShell runs a quoted path only through the call operator.
    let call = if cfg!(windows) { "& " } else { "" };
    // Node quotes every argument, the flag included.
    format!(
        "{call}{program} doctor {} {}",
        shell_word("--base-dir"),
        shell_word(&base.to_string_lossy())
    )
}

fn shell_word(value: &str) -> String {
    if cfg!(windows) {
        let mut quoted = String::from("\"");
        for c in value.chars() {
            match c {
                '`' | '$' => quoted.push('`'),
                // PowerShell also treats typographic quotes as delimiters.
                '"' | '\u{201c}' | '\u{201d}' | '\u{201e}' => quoted.push(c),
                _ => {}
            }
            quoted.push(c);
        }
        quoted.push('"');
        quoted
    } else if !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c))
    {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', "'\"'\"'"))
    }
}

/// Settings' Reclaim: checks that the offline repair can run and leaves it for the next start.
pub(super) fn request_reclaim(dir: &Path, restartable: bool) -> Result<(), String> {
    let Some(base) = doctor_base(dir).filter(|_| restartable) else {
        let base = dir.parent().unwrap_or(dir);
        return Err(format!(
            "Stop Appz Studio on this machine, then run: {}",
            compact_command(base)
        ));
    };
    let unprepared = |_| "Could not prepare the repair. Try again.".to_owned();
    let database = dir.join("statev2.sqlite");
    let db = open(&database, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(unprepared)?;
    // A stale dialog can ask after another client's repair.
    if pragma(&db, "auto_vacuum").map_err(unprepared)? != 0 {
        return Err("This database already shrinks on its own. Nothing to reclaim.".into());
    }
    let live_pages = pragma(&db, "page_count").map_err(unprepared)?
        - pragma(&db, "freelist_count").map_err(unprepared)?;
    let live_bytes = live_pages * pragma(&db, "page_size").map_err(unprepared)?;
    drop(db);
    let unprepared = |_: std::io::Error| "Could not prepare the repair. Try again.".to_owned();
    if let Some(shortfall) =
        crate::service_cli::reclaim_space_shortfall(&database, live_bytes.max(0) as u64)
            .map_err(unprepared)?
    {
        let gib = |bytes: u64| format!("{:.1} GiB", bytes as f64 / 1_073_741_824.0);
        return Err(format!(
            "Reclaiming needs {} of free disk space on this machine. {} is free.",
            gib(shortfall.needed),
            gib(shortfall.available)
        ));
    }
    match fs::remove_file(dir.join(FAILURE)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(unprepared(error)),
        _ => {}
    }
    let requested_at = std::time::SystemTime::UNIX_EPOCH
        .elapsed()
        .map_or(0, |since| since.as_millis());
    fs::write(dir.join(REQUEST), requested_at.to_string()).map_err(unprepared)
}

/// Stops the server into the requested repair, once the reply that closes with it has gone out.
pub(super) fn restart_soon() {
    // fire-and-forget: the process exits when the stop it sends is handled.
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_millis(500));
        crate::service_update::stop();
    });
}

/// Runs a requested repair. The server calls this before it opens its database, because it keeps
/// writer connections open until it exits; Node repairs on the way out instead.
pub(super) fn run_requested_reclaim(dir: &Path) {
    let request = dir.join(REQUEST);
    // One attempt per request, so a repair killed midway (it rolls back) cannot delay later starts.
    if fs::remove_file(&request).is_err() {
        return;
    }
    println!("Reclaiming database space before starting. This can take minutes.");
    let database = dir.join("statev2.sqlite");
    let mut attempts = 0;
    let failure = loop {
        match crate::doctor_cli::repair(&database) {
            Ok(()) => break None,
            // Agent processes can hold the file for a moment after the last server stopped.
            Err(error) if error.to_string() == crate::doctor_cli::BUSY => {
                if attempts == 10 {
                    break Some(
                        "Another program kept the database open. Close other Appz Studio apps and commands on this machine, then try again.",
                    );
                }
                attempts += 1;
                std::thread::sleep(Duration::from_secs(1));
            }
            Err(error) => {
                eprintln!("Database space reclamation failed: {error}");
                break Some(
                    "Database compaction failed. Check that no other process has the database open and enough disk space is available.",
                );
            }
        }
    };
    let kept = match failure {
        Some(failure) => fs::write(dir.join(FAILURE), failure),
        None => fs::remove_file(dir.join(FAILURE)).or(Ok(())),
    };
    if let Err(error) = kept {
        eprintln!("Could not record the database repair result: {error}");
    }
}

/// Returns free pages to the filesystem on databases with incremental auto_vacuum.
fn reclaim(database: &Path) -> rusqlite::Result<u32> {
    let db = open(database, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    if pragma(&db, "auto_vacuum")? != 2 {
        return Ok(0);
    }
    let mut pages = 0;
    // `execute_batch` steps once, which frees one page and releases the writer lock between pages.
    while pages < RECLAIM_PAGES_PER_PASS && pragma(&db, "freelist_count")? > 0 {
        db.execute_batch("PRAGMA incremental_vacuum(1)")?;
        pages += 1;
    }
    Ok(pages)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A database with `rows` pages' worth of deleted rows, as pruned history leaves behind.
    fn fragmented(directory: &Path, auto_vacuum: &str) -> std::path::PathBuf {
        let path = directory.join("statev2.sqlite");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(&format!(
            "PRAGMA auto_vacuum={auto_vacuum}; PRAGMA journal_mode=WAL; CREATE TABLE history(body BLOB);
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<1500)
             INSERT INTO history SELECT zeroblob(4000) FROM n;
             DELETE FROM history;"
        ))
        .unwrap();
        path
    }

    fn free_pages(database: &Path) -> i64 {
        let db = Connection::open(database).unwrap();
        db.query_row("PRAGMA freelist_count", [], |row| row.get(0))
            .unwrap()
    }

    /// A migrated database holding `events` updates of one thread, marked long enough ago.
    fn history(directory: &Path, events: i64) -> Connection {
        let path = directory.join("statev2.sqlite");
        crate::migrations::startup::standalone(&path, |_| Ok(())).unwrap();
        let db = Connection::open(&path).unwrap();
        for sequence in 1..=events {
            db.execute(
                "INSERT INTO orchestration_events(sequence,event_id,aggregate_kind,stream_id,stream_version,event_type,occurred_at,actor_kind,payload_json,metadata_json,application_event_version)
                 VALUES(?1,?1,'thread','T',?1,'turn-item.updated','2000-01-01','server','{}','{}',2)",
                [sequence],
            )
            .unwrap();
        }
        db.execute(
            "INSERT OR REPLACE INTO orchestration_v2_projection_metadata(projection_name,schema_version,last_sequence,updated_at)
             VALUES('event-log-prune-mark',2,?1,'2000-01-01')",
            [events],
        )
        .unwrap();
        db
    }

    fn event_count(db: &Connection) -> i64 {
        db.query_row("SELECT count(*) FROM orchestration_events", [], |row| {
            row.get(0)
        })
        .unwrap()
    }

    #[test]
    fn a_server_pass_prunes_superseded_events_and_delays_the_next_one() {
        let directory = tempfile::tempdir().unwrap();
        let db = history(directory.path(), 120);
        assert_eq!(first_pass_delay(directory.path()), Duration::from_secs(60));
        compact(directory.path(), &AtomicBool::new(false)).unwrap();
        assert_eq!(event_count(&db), 1);
        assert!(first_pass_delay(directory.path()) > COMPACTION_INTERVAL - Duration::from_secs(60));
    }

    #[test]
    fn a_stopped_pass_ends_after_its_page_and_the_next_one_finishes() {
        let directory = tempfile::tempdir().unwrap();
        let db = history(directory.path(), 120);
        compact(directory.path(), &AtomicBool::new(true)).unwrap();
        assert_eq!(event_count(&db), 70);
        assert!(!directory.path().join(STAMP).exists());
        compact(directory.path(), &AtomicBool::new(false)).unwrap();
        assert_eq!(event_count(&db), 1);
    }

    #[test]
    fn one_pass_returns_up_to_1024_free_pages_as_node_does() {
        let directory = tempfile::tempdir().unwrap();
        let database = fragmented(directory.path(), "INCREMENTAL");
        let before = free_pages(&database);
        assert!(before > 1024);
        assert_eq!(reclaim(&database).unwrap(), 1024);
        assert_eq!(free_pages(&database), before - 1024);
        assert_eq!(i64::from(reclaim(&database).unwrap()), before - 1024);
        assert_eq!(free_pages(&database), 0);
    }

    #[test]
    fn a_database_without_incremental_auto_vacuum_is_left_for_the_offline_repair() {
        let directory = tempfile::tempdir().unwrap();
        let database = fragmented(directory.path(), "NONE");
        let before = free_pages(&database);
        assert_eq!(reclaim(&database).unwrap(), 0);
        assert_eq!(free_pages(&database), before);
    }

    /// A migrated state directory whose database predates incremental auto_vacuum.
    fn predates_auto_vacuum() -> (tempfile::TempDir, PathBuf) {
        let base = tempfile::tempdir().unwrap();
        let userdata = base.path().join("userdata");
        std::fs::create_dir(&userdata).unwrap();
        crate::serve::bootstrap(&userdata).unwrap();
        let db = Connection::open(userdata.join("statev2.sqlite")).unwrap();
        db.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA auto_vacuum=NONE; VACUUM; PRAGMA journal_mode=WAL")
            .unwrap();
        (base, userdata)
    }

    fn auto_vacuum(userdata: &Path) -> i64 {
        let db = Connection::open(userdata.join("statev2.sqlite")).unwrap();
        pragma(&db, "auto_vacuum").unwrap()
    }

    #[test]
    fn reclaim_is_refused_without_a_supervisor_to_start_the_server_again() {
        let (_base, userdata) = predates_auto_vacuum();
        let reason = request_reclaim(&userdata, false).unwrap_err();
        assert!(reason.starts_with("Stop Appz Studio on this machine, then run: "), "{reason}");
        assert!(reason.contains(" doctor "), "{reason}");
        assert!(!userdata.join("reclaim-requested").exists());
    }

    #[test]
    fn reclaim_is_refused_when_the_database_already_shrinks() {
        let base = tempfile::tempdir().unwrap();
        let userdata = base.path().join("userdata");
        std::fs::create_dir(&userdata).unwrap();
        fragmented(&userdata, "INCREMENTAL");
        assert_eq!(
            request_reclaim(&userdata, true).unwrap_err(),
            "This database already shrinks on its own. Nothing to reclaim."
        );
        assert!(!userdata.join("reclaim-requested").exists());
    }

    #[test]
    fn a_requested_reclaim_repairs_the_database_once() {
        let (_base, userdata) = predates_auto_vacuum();
        std::fs::write(userdata.join("reclaim-failed"), "earlier").unwrap();
        assert_eq!(status(&userdata).unwrap()["reclaimFailure"], "earlier");

        request_reclaim(&userdata, true).unwrap();
        assert!(!userdata.join("reclaim-failed").exists());
        assert!(userdata.join("reclaim-requested").is_file());
        assert_eq!(auto_vacuum(&userdata), 0);

        run_requested_reclaim(&userdata);
        assert_eq!(auto_vacuum(&userdata), 2);
        assert!(!userdata.join("reclaim-requested").exists());
        assert!(!userdata.join("reclaim-failed").exists());
        assert_eq!(status(&userdata).unwrap().get("reclaimFailure"), None);
    }

    #[test]
    fn a_failed_reclaim_is_kept_for_settings() {
        let (_base, userdata) = predates_auto_vacuum();
        request_reclaim(&userdata, true).unwrap();
        // An open connection is what another Appz Studio process looks like to the repair.
        let other = Connection::open(userdata.join("statev2.sqlite")).unwrap();
        pragma(&other, "page_count").unwrap();
        run_requested_reclaim(&userdata);
        assert_eq!(
            std::fs::read_to_string(userdata.join("reclaim-failed")).unwrap(),
            "Another program kept the database open. Close other Appz Studio apps and commands on this machine, then try again."
        );
        // One attempt per request.
        assert!(!userdata.join("reclaim-requested").exists());
        assert_eq!(auto_vacuum(&userdata), 0);
    }

    #[test]
    fn reports_the_file_only_where_the_doctor_command_would_repair_it() {
        let base = tempfile::tempdir().unwrap();
        let userdata = base.path().join("userdata");
        std::fs::create_dir(&userdata).unwrap();
        let database = fragmented(&userdata, "NONE");
        let status = status(&userdata).unwrap();
        let db = Connection::open(&database).unwrap();
        let pages = pragma(&db, "page_count").unwrap();
        assert_eq!(status["databaseBytes"], pages * 4096);
        assert_eq!(status["reclaimableBytes"], free_pages(&database) * 4096);
        assert_eq!(status["incrementalVacuumEnabled"], false);
        assert_eq!(status["canReclaim"], false);
        let command = status["compactCommand"].as_str().unwrap();
        let flag = if cfg!(windows) {
            "\"--base-dir\""
        } else {
            "--base-dir"
        };
        assert!(command.contains(&format!(" doctor {flag} ")), "{command}");
        assert!(command.contains(base.path().to_str().unwrap()), "{command}");

        // `doctor --base-dir` opens <base>/userdata, never a dev state directory.
        let dev = base.path().join("dev");
        std::fs::create_dir(&dev).unwrap();
        fragmented(&dev, "NONE");
        assert_eq!(super::status(&dev).unwrap(), Value::Null);
    }
}
