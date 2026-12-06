use std::io::{BufRead, Write};
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde::Serialize;

mod pull_requests;
pub(crate) use pull_requests::canonical_repository_key;
mod search;
pub(crate) use search::rebuild as rebuild_message_search;
mod settlements;
mod tool_images;
pub(crate) mod startup;
mod v2;

#[derive(Serialize)]
pub(crate) struct Migration {
    pub id: i64,
    pub name: String,
}

fn recorded(path: &Path) -> rusqlite::Result<Vec<Migration>> {
    let db = match Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
        Ok(db) => db,
        Err(_) if matches!(path.try_exists(), Ok(false)) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    db.busy_timeout(Duration::ZERO)?;
    recorded_connection(&db)
}

fn recorded_connection(db: &Connection) -> rusqlite::Result<Vec<Migration>> {
    if !db
        .prepare(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'effect_sql_migrations'",
        )?
        .exists([])?
    {
        return Ok(Vec::new());
    }
    let mut stmt =
        db.prepare("SELECT migration_id, name FROM effect_sql_migrations ORDER BY migration_id")?;
    stmt.query_map([], |row| {
        Ok(Migration {
            id: row.get(0)?,
            name: row.get(1)?,
        })
    })?
    .collect()
}

pub enum History {
    Recorded(Vec<Migration>),
    Unreadable,
    NonstandardColumns,
}

pub fn history(path: &Path) -> History {
    match recorded(path) {
        Ok(rows) if rows.iter().all(|row| row.id.unsigned_abs() < (1_u64 << 53)) => {
            History::Recorded(rows)
        }
        // Node accepts some nonstandard column types through JavaScript coercion.
        Err(rusqlite::Error::InvalidColumnType(..) | rusqlite::Error::Utf8Error(..)) => {
            History::NonstandardColumns
        }
        _ => History::Unreadable,
    }
}

pub fn print(path: &Path) -> ExitCode {
    let rows = match history(path) {
        History::Recorded(rows) => Some(rows),
        History::Unreadable => None,
        History::NonstandardColumns => return ExitCode::from(2),
    };
    if serde_json::to_writer(std::io::stdout().lock(), &rows).is_err() {
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

pub fn snapshot(source: &Path, destination: &Path) -> ExitCode {
    let Some(destination) = destination.to_str() else {
        eprintln!("Snapshot path must be UTF-8");
        return ExitCode::FAILURE;
    };
    let result =
        Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY).and_then(|db| {
            db.busy_timeout(Duration::ZERO)?;
            db.execute_batch("PRAGMA auto_vacuum = INCREMENTAL")?;
            db.execute("VACUUM INTO ?1", [destination])
        });
    match result {
        Ok(_) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Could not snapshot the V1 database: {error}");
            ExitCode::FAILURE
        }
    }
}

enum Step {
    Custom(i64),
    Sql(&'static str),
    IgnoreError(&'static str),
    ReadColumns(&'static str),
    AddColumn(&'static str, &'static str),
}

const BATCHES: &[(i64, &str, &[Step])] = include!("../data/schema/migration_sql.rs");

#[cfg(test)]
#[test]
fn compiles_every_ported_migration() {
    let ids = BATCHES.iter().map(|entry| entry.0).collect::<Vec<_>>();
    assert_eq!(ids, (1..=133).collect::<Vec<_>>());
}

fn writer(path: &Path) -> rusqlite::Result<Connection> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    configure(&db)?;
    ensure_ledger(&db)?;
    Ok(db)
}

fn configure(db: &Connection) -> rusqlite::Result<()> {
    db.busy_timeout(Duration::from_secs(5))?;
    db.execute_batch(
        "PRAGMA foreign_keys = ON;
         PRAGMA synchronous = NORMAL;
         PRAGMA checkpoint_fullfsync = ON;
         PRAGMA temp_store = MEMORY;
         PRAGMA journal_size_limit = 134217728;",
    )?;
    Ok(())
}

fn ensure_ledger(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS \"effect_sql_migrations\" (
  migration_id integer PRIMARY KEY NOT NULL,
  created_at datetime NOT NULL DEFAULT current_timestamp,
  name VARCHAR(255) NOT NULL
)",
    )?;
    Ok(())
}

fn apply_batch(
    db: &mut Connection,
    id: i64,
    name: &str,
    batch: &[Step],
) -> Result<bool, Box<dyn std::error::Error>> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let latest: i64 = tx.query_row(
        "SELECT migration_id, name, created_at FROM effect_sql_migrations ORDER BY migration_id DESC LIMIT 1",
        [],
        |r| r.get(0),
    ).optional()?.unwrap_or(0);
    if latest >= id {
        return Ok(false);
    }
    if latest.max(0) != id - 1 {
        return Err(format!(
            "Migration {id} needs migration {} first (latest is {latest})",
            id - 1
        )
        .into());
    }
    tx.execute(
        "INSERT INTO effect_sql_migrations (migration_id, name) VALUES (?1, ?2)",
        rusqlite::params![id, name],
    )?;
    execute_steps(&tx, id, batch)?;
    tx.commit()?;
    Ok(true)
}

fn execute_steps(
    tx: &rusqlite::Transaction<'_>,
    id: i64,
    batch: &[Step],
) -> Result<(), Box<dyn std::error::Error>> {
    let mut columns = std::collections::HashSet::<String>::new();
    for step in batch {
        match step {
            Step::Custom(50 | 64) => pull_requests::apply(tx, id)?,
            Step::Custom(66) => settlements::apply(tx)?,
            Step::Custom(55) => v2::apply(tx)?,
            Step::Custom(69 | 74 | 81 | 130) => search::apply(tx, id)?,
            Step::Custom(133) => tool_images::apply(tx)?,
            Step::Custom(_) => return Err("Unknown custom migration".into()),
            Step::Sql(sql) => tx.execute_batch(sql)?,
            Step::IgnoreError(sql) => {
                let _ = tx.execute_batch(sql);
            }
            Step::ReadColumns(table) => {
                columns = tx
                    .prepare("SELECT name FROM pragma_table_info(?1)")?
                    .query_map([table], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
            }
            Step::AddColumn(column, sql) => {
                if !columns.contains(*column) {
                    tx.execute_batch(sql)?;
                }
            }
        }
    }
    Ok(())
}

pub fn apply(path: &Path, id: &std::ffi::OsStr) -> ExitCode {
    let id = id.to_str().and_then(|s| s.parse::<i64>().ok());
    let Some(&(id, name, batch)) = BATCHES.iter().find(|entry| Some(entry.0) == id) else {
        return ExitCode::from(4);
    };
    match writer(path)
        .map_err(Into::into)
        .and_then(|mut db| apply_batch(&mut db, id, name, batch))
    {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(3),
        Err(error) => {
            eprintln!("Migration {id}_{name} failed: {error}");
            ExitCode::FAILURE
        }
    }
}

pub fn worker(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let mut connection = None;
    let mut output = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        let (id, name) = line.split_once('\t').ok_or("Missing migration name")?;
        let id: i64 = id.parse()?;
        let response = match BATCHES
            .iter()
            .find(|entry| entry.0 == id && entry.1 == name)
        {
            Some(&(_, _, batch)) => {
                let db = match &mut connection {
                    Some(db) => db,
                    None => connection.insert(writer(path)?),
                };
                match apply_batch(db, id, name, batch) {
                    Ok(true) => "applied".to_owned(),
                    Ok(false) => "skipped".to_owned(),
                    Err(error) => {
                        format!("Migration {id}_{name} failed: {error}").replace(['\r', '\n'], " ")
                    }
                }
            }
            None => "unsupported".to_owned(),
        };
        writeln!(output, "{response}")?;
        output.flush()?;
    }
    Ok(())
}
