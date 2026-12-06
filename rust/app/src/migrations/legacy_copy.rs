use rusqlite::{
    Connection, OpenFlags,
    backup::{Backup, StepResult},
};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
    process::ExitCode,
    time::Duration,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Debug, PartialEq)]
enum Copy {
    Current,
    Diverged,
    Stale,
}

fn open(path: &Path) -> rusqlite::Result<Connection> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::from_millis(250))?;
    Ok(db)
}

fn has_table(db: &Connection, table: &str) -> rusqlite::Result<bool> {
    db.prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1")?
        .exists([table])
}

fn ids(db: &Connection, table: &str, column: &str) -> rusqlite::Result<HashSet<String>> {
    if !has_table(db, table)? {
        return Ok(HashSet::new());
    }
    db.prepare(&format!("SELECT CAST({column} AS TEXT) FROM {table}"))?
        .query_map([], |row| row.get(0))?
        .collect()
}

// Compares shells rather than event sequences: compaction deletes copied V1 events from V2.
fn has_newer_shells(source: &Connection, copy: &Connection) -> rusqlite::Result<bool> {
    for (table, id) in [
        ("projection_projects", "project_id"),
        ("projection_threads", "thread_id"),
    ] {
        let query = format!(
            "SELECT CAST({id} AS TEXT), COALESCE(CAST(updated_at AS TEXT), '') FROM {table}"
        );
        let copied: HashMap<String, String> = copy
            .prepare(&query)?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut stmt = source.prepare(&query)?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let (id, updated): (String, String) = (row.get(0)?, row.get(1)?);
            if copied.get(&id).is_none_or(|old| updated > *old) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn has_row(db: &Connection, query: &str) -> rusqlite::Result<bool> {
    db.prepare(query)?.exists([])
}

fn has_ids_beyond(
    copy: &Connection,
    source: &Connection,
    table: &str,
    column: &str,
) -> rusqlite::Result<bool> {
    let known = ids(source, table, column)?;
    Ok(ids(copy, table, column)?
        .iter()
        .any(|id| !known.contains(id)))
}

// `t3 project` archives, renames and deletes imported projects in place.
fn has_edited_projects(source: &Connection, copy: &Connection) -> rusqlite::Result<bool> {
    let query =
        "SELECT CAST(project_id AS TEXT), COALESCE(CAST(updated_at AS TEXT), '') FROM projection_projects";
    let original: HashMap<String, String> = source
        .prepare(query)?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut stmt = copy.prepare(query)?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let (id, updated): (String, String) = (row.get(0)?, row.get(1)?);
        if original.get(&id).is_some_and(|old| updated > *old) {
            return Ok(true);
        }
    }
    Ok(false)
}

// A re-copy would restore V1's open row, letting a device revoked in V2 connect again.
fn has_revocations(source: &Connection, copy: &Connection) -> rusqlite::Result<bool> {
    for (table, id, closed) in [
        ("auth_sessions", "session_id", "revoked_at IS NOT NULL"),
        (
            "auth_pairing_links",
            "id",
            "revoked_at IS NOT NULL OR consumed_at IS NOT NULL",
        ),
    ] {
        if !has_table(source, table)? || !has_table(copy, table)? {
            continue;
        }
        let open: HashSet<String> = source
            .prepare(&format!(
                "SELECT CAST({id} AS TEXT) FROM {table} WHERE NOT ({closed})"
            ))?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut stmt = copy.prepare(&format!(
            "SELECT CAST({id} AS TEXT) FROM {table} WHERE {closed}"
        ))?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            if open.contains(&row.get::<_, String>(0)?) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

// Judged by content, not events: the server writes its own events within a minute of starting.
// Imported threads and messages keep their V1 ids, so rows beyond the copied legacy tables were
// created in V2.
fn has_v2_work(source: &Connection, copy: &Connection) -> rusqlite::Result<bool> {
    Ok((has_table(copy, "orchestration_v2_projection_threads")?
        && (has_row(
            copy,
            "SELECT 1 FROM orchestration_v2_projection_threads AS v2 WHERE NOT EXISTS (SELECT 1 FROM projection_threads AS v1 WHERE v1.thread_id = v2.thread_id) LIMIT 1",
        )? || has_row(
            copy,
            "SELECT 1 FROM orchestration_v2_projection_messages AS v2 WHERE NOT EXISTS (SELECT 1 FROM projection_thread_messages AS v1 WHERE v1.message_id = v2.message_id) LIMIT 1",
        )?))
        || has_ids_beyond(copy, source, "projection_projects", "project_id")?
        || has_edited_projects(source, copy)?
        || has_ids_beyond(copy, source, "scheduled_tasks", "task_id")?
        || has_revocations(source, copy)?)
}

fn inspect(source: &Path, destination: &Path) -> rusqlite::Result<Copy> {
    let (source, copy) = (open(source)?, open(destination)?);
    Ok(if !has_newer_shells(&source, &copy)? {
        Copy::Current
    } else if has_v2_work(&source, &copy)? {
        Copy::Diverged
    } else {
        Copy::Stale
    })
}

// Copies through SQLite instead of renaming files, so connections that CLI commands hold without
// server ownership keep writing to the live database. The first step takes the V2 write lock, so
// the inspection and backup below run where no CLI write can slip in.
fn recopy(dir: &Path, source: &Path, destination: &Path) -> Result<bool> {
    let temporary = tempfile::tempdir_in(dir)?;
    let snapshot = temporary.path().join("snapshot.sqlite");
    if super::snapshot(source, &snapshot) != ExitCode::SUCCESS {
        return Err("Legacy database snapshot failed".into());
    }
    let from = open(&snapshot)?;
    let mut to = Connection::open_with_flags(destination, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    to.busy_timeout(Duration::from_millis(250))?;
    let backup = Backup::new(&from, &mut to)?;
    match backup.step(1)? {
        StepResult::More => {}
        StepResult::Done => return Ok(true),
        _ => return Err("The V2 database is busy".into()),
    }
    if inspect(source, destination)? != Copy::Stale {
        return Ok(false);
    }
    // Written beside the old backup and renamed over it, so a failed copy never costs the old one.
    let (stale, pending) = (
        dir.join("statev2.sqlite.stale"),
        dir.join("statev2.sqlite.stale.new"),
    );
    match fs::remove_file(&pending) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    open(destination)?.execute("VACUUM INTO ?1", [pending.to_str().ok_or("Invalid path")?])?;
    fs::rename(&pending, &stale)?;
    backup.run_to_completion(1000, Duration::ZERO, None)?;
    Ok(true)
}

pub(crate) fn replace_stale(dir: &Path) {
    let (source, destination) = (dir.join("state.sqlite"), dir.join("statev2.sqlite"));
    if !source.is_file() || !destination.is_file() {
        return;
    }
    match inspect(&source, &destination) {
        Ok(Copy::Diverged) => eprintln!(
            "The V1 database has newer projects or threads, but they are not imported because the V2 database already holds V2 work"
        ),
        Ok(Copy::Stale) => match recopy(dir, &source, &destination) {
            Ok(true) => eprintln!(
                "The V2 database predates newer V1 data and holds no V2 work; backed it up and copied V1 again"
            ),
            Ok(false) => {}
            Err(error) => eprintln!(
                "The V2 database predates newer V1 data, but it could not be copied again; keeping it: {error}"
            ),
        },
        Ok(Copy::Current) | Err(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::super::{BATCHES, apply_batch, writer};
    use super::*;

    fn legacy(dir: &Path) -> Connection {
        let file = dir.join("state.sqlite");
        Connection::open(&file).unwrap();
        let mut db = writer(&file).unwrap();
        for &(id, name, batch) in BATCHES.iter().filter(|entry| entry.0 <= 54) {
            assert!(apply_batch(&mut db, id, name, batch).unwrap());
        }
        db
    }

    fn add(db: &Connection, name: &str, at: &str) {
        db.execute(
            "INSERT INTO projection_projects (project_id,title,workspace_root,scripts_json,created_at,updated_at) VALUES (?1,?1,'/w','[]',?2,?2)",
            [name, at],
        )
        .unwrap();
        db.execute(
            "INSERT INTO projection_threads (thread_id,project_id,title,created_at,updated_at) VALUES (?1,?1,?1,?2,?2)",
            [name, at],
        )
        .unwrap();
    }

    fn copied(dir: &Path) -> Vec<String> {
        let db = Connection::open(dir.join("statev2.sqlite")).unwrap();
        let mut stmt = db
            .prepare("SELECT thread_id FROM projection_threads ORDER BY thread_id")
            .unwrap();
        stmt.query_map([], |row| row.get(0))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap()
    }

    #[test]
    fn copies_v1_again_when_it_gained_threads_and_v2_holds_no_work() {
        let dir = tempfile::tempdir().unwrap();
        let v1 = legacy(dir.path());
        add(&v1, "a", "2026-01-01T00:00:00.000Z");
        crate::serve::bootstrap(dir.path()).unwrap();
        assert_eq!(copied(dir.path()), ["a"]);
        add(&v1, "b", "2026-01-02T00:00:00.000Z");
        replace_stale(dir.path());
        assert_eq!(copied(dir.path()), ["a", "b"]);
        assert!(dir.path().join("statev2.sqlite.stale").is_file());
        crate::serve::bootstrap(dir.path()).unwrap();
        assert_eq!(copied(dir.path()), ["a", "b"]);
    }

    #[test]
    fn keeps_a_copy_that_holds_v2_work() {
        let dir = tempfile::tempdir().unwrap();
        let v1 = legacy(dir.path());
        add(&v1, "a", "2026-01-01T00:00:00.000Z");
        crate::serve::bootstrap(dir.path()).unwrap();
        Connection::open(dir.path().join("statev2.sqlite"))
            .unwrap()
            .execute(
                "INSERT INTO projection_projects (project_id,title,workspace_root,scripts_json,created_at,updated_at) VALUES ('v2-only','v2-only','/w','[]','2026-01-03T00:00:00.000Z','2026-01-03T00:00:00.000Z')",
                [],
            )
            .unwrap();
        add(&v1, "b", "2026-01-02T00:00:00.000Z");
        replace_stale(dir.path());
        assert_eq!(copied(dir.path()), ["a"]);
        assert!(!dir.path().join("statev2.sqlite.stale").exists());
    }

    #[test]
    fn keeps_a_copy_when_v1_has_nothing_newer() {
        let dir = tempfile::tempdir().unwrap();
        let v1 = legacy(dir.path());
        add(&v1, "a", "2026-01-01T00:00:00.000Z");
        crate::serve::bootstrap(dir.path()).unwrap();
        replace_stale(dir.path());
        assert!(!dir.path().join("statev2.sqlite.stale").exists());
    }

    #[test]
    fn keeps_a_copy_where_a_session_was_revoked_in_v2() {
        let dir = tempfile::tempdir().unwrap();
        let v1 = legacy(dir.path());
        add(&v1, "a", "2026-01-01T00:00:00.000Z");
        v1.execute(
            "INSERT INTO auth_sessions (session_id,subject,scopes,method,issued_at,expires_at) VALUES ('s','u','[]','m','2026-01-01T00:00:00.000Z','2027-01-01T00:00:00.000Z')",
            [],
        )
        .unwrap();
        crate::serve::bootstrap(dir.path()).unwrap();
        Connection::open(dir.path().join("statev2.sqlite"))
            .unwrap()
            .execute(
                "UPDATE auth_sessions SET revoked_at = '2026-01-03T00:00:00.000Z' WHERE session_id = 's'",
                [],
            )
            .unwrap();
        add(&v1, "b", "2026-01-02T00:00:00.000Z");
        replace_stale(dir.path());
        assert_eq!(copied(dir.path()), ["a"]);
        assert!(!dir.path().join("statev2.sqlite.stale").exists());
    }

    #[test]
    fn keeps_a_copy_where_an_imported_project_was_edited_in_v2() {
        let dir = tempfile::tempdir().unwrap();
        let v1 = legacy(dir.path());
        add(&v1, "a", "2026-01-01T00:00:00.000Z");
        crate::serve::bootstrap(dir.path()).unwrap();
        Connection::open(dir.path().join("statev2.sqlite"))
            .unwrap()
            .execute(
                "UPDATE projection_projects SET deleted_at = '2026-01-03T00:00:00.000Z', updated_at = '2026-01-03T00:00:00.000Z' WHERE project_id = 'a'",
                [],
            )
            .unwrap();
        add(&v1, "b", "2026-01-02T00:00:00.000Z");
        replace_stale(dir.path());
        assert_eq!(copied(dir.path()), ["a"]);
        assert!(!dir.path().join("statev2.sqlite.stale").exists());
    }

    #[test]
    fn does_not_report_a_copy_it_could_not_make_while_the_database_is_busy() {
        let dir = tempfile::tempdir().unwrap();
        let v1 = legacy(dir.path());
        add(&v1, "a", "2026-01-01T00:00:00.000Z");
        crate::serve::bootstrap(dir.path()).unwrap();
        add(&v1, "b", "2026-01-02T00:00:00.000Z");
        let writer = Connection::open(dir.path().join("statev2.sqlite")).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let (source, destination) = (
            dir.path().join("state.sqlite"),
            dir.path().join("statev2.sqlite"),
        );
        assert!(recopy(dir.path(), &source, &destination).is_err());
        writer.execute_batch("COMMIT").unwrap();
        assert_eq!(copied(dir.path()), ["a"]);
        assert!(!dir.path().join("statev2.sqlite.stale").exists());
    }
}
