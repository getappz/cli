use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};
use serde::Serialize;

#[derive(Serialize)]
struct Migration {
    id: i64,
    name: String,
}

fn recorded(path: &Path) -> rusqlite::Result<Vec<Migration>> {
    let db = match Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
        Ok(db) => db,
        Err(_) if matches!(path.try_exists(), Ok(false)) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    db.busy_timeout(Duration::ZERO)?;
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

pub fn print(path: &Path) -> ExitCode {
    let rows = match recorded(path) {
        Ok(rows) if rows.iter().all(|row| row.id.unsigned_abs() < (1_u64 << 53)) => Some(rows),
        // Node accepts some nonstandard column types through JavaScript coercion.
        Err(rusqlite::Error::InvalidColumnType(..) | rusqlite::Error::Utf8Error(..)) => {
            return ExitCode::from(2);
        }
        _ => None,
    };
    if serde_json::to_writer(std::io::stdout().lock(), &rows).is_err() {
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
