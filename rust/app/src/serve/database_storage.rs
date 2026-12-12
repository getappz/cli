//! Node's persistence/DatabaseStorage: what Settings shows about the database file, and the
//! pass that returns its free pages to disk.

use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

// Bound each reclaim pass to one minute of churn.
const RECLAIM_PAGES_PER_PASS: u32 = 1024;
const RECLAIM_INTERVAL: Duration = Duration::from_secs(60);

pub(super) async fn run(dir: PathBuf) {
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

/// The `server.getDatabaseStorage` value, or null where `doctor` would repair another database.
pub(super) fn status(dir: &Path) -> rusqlite::Result<Value> {
    let Some(base) = dir
        .parent()
        .filter(|_| dir.file_name().is_some_and(|name| name == "userdata"))
    else {
        return Ok(Value::Null);
    };
    let db = open(
        &dir.join("statev2.sqlite"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let page_size = pragma(&db, "page_size")?;
    Ok(json!({
        "databaseBytes": pragma(&db, "page_count")? * page_size,
        "reclaimableBytes": pragma(&db, "freelist_count")? * page_size,
        "incrementalVacuumEnabled": pragma(&db, "auto_vacuum")? == 2,
        "compactCommand": compact_command(base),
        // The server cannot restart itself into the repair yet.
        "canReclaim": false,
    }))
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
