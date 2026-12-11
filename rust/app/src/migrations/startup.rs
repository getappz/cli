use super::{
    BATCHES, Migration, apply_batch, configure, ensure_ledger, execute_steps, recorded,
    recorded_connection,
};
use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use serde_json::{Value, json};
use std::{
    error::Error,
    fmt,
    io::{self, BufRead, Write},
    path::Path,
    process::ExitCode,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Debug)]
struct BadState(String);
impl fmt::Display for BadState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl Error for BadState {}

pub(crate) fn preview(history: &[Migration]) -> std::result::Result<Option<i64>, ()> {
    let mut later = history.iter().filter(|r| r.id >= 53);
    let Some(legacy) = later
        .clone()
        .find(|r| matches!(r.id, 53 | 54) && r.name == "OrchestrationV2")
    else {
        return Ok(None);
    };
    if later.all(|r| {
        std::ptr::eq(r, legacy)
            || (legacy.id == 54
                && matches!(
                    (r.id, r.name.as_str()),
                    (53, "PullRequestFilesViewed") | (55, "RemoveRedundantProjectionIndexes")
                ))
    }) {
        Ok(Some(legacy.id))
    } else {
        Err(())
    }
}

pub(crate) fn conflicts(history: &[Migration], through: i64) -> Vec<String> {
    let latest = history.last().map_or(0, |r| r.id).min(through);
    BATCHES
        .iter()
        .filter(|(id, _, _)| (55..=latest).contains(id))
        .filter_map(|(id, name, _)| {
            let actual = history
                .iter()
                .find(|r| r.id == *id)
                .map(|r| r.name.as_str());
            (actual != Some(name))
                .then(|| format!("{id}_{name} (recorded: {})", actual.unwrap_or("nothing")))
        })
        .collect()
}

fn pending(history: &[Migration]) -> bool {
    history.last().map_or(0, |r| r.id) < BATCHES.last().unwrap().0
        || !matches!(preview(history), Ok(None))
}

fn reconcile(db: &mut Connection, executed: &mut Vec<(i64, &'static str)>) -> Result<()> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(legacy) = preview(&recorded_connection(&tx)?).map_err(|()| {
        BadState("Cannot upgrade V2 preview with unexpected later migrations.".into())
    })?
    else {
        return Ok(());
    };
    for &(id, name, steps) in BATCHES
        .iter()
        .filter(|(id, _, _)| *id == 54 || (*id == 53 && legacy == 53))
    {
        execute_steps(&tx, id, steps)?;
        executed.push((id, name));
    }
    tx.execute("UPDATE effect_sql_migrations SET migration_id=56 WHERE migration_id=55 AND name='RemoveRedundantProjectionIndexes'",[])?;
    tx.execute("UPDATE effect_sql_migrations SET migration_id=55 WHERE migration_id=?1 AND name='OrchestrationV2'",[legacy])?;
    for &(id, name) in executed.iter() {
        tx.execute(
            "INSERT INTO effect_sql_migrations (migration_id,name) VALUES (?1,?2)",
            rusqlite::params![id, name],
        )?;
    }
    tx.commit()?;
    Ok(())
}

fn frame(value: Value) -> io::Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "{value}")?;
    out.flush()
}

fn acquire() -> Result<()> {
    frame(json!({"type":"ownership"}))?;
    let mut line = String::new();
    io::stdin().lock().read_line(&mut line)?;
    if line.trim_end() != "proceed" {
        return Err("Database migration ownership was not acquired".into());
    }
    Ok(())
}

fn run_with(
    path: &Path,
    through: i64,
    mode: &str,
    report: impl Fn(Value) -> io::Result<()>,
) -> Result<()> {
    let setup = matches!(mode, "setup" | "cli");
    if !setup && mode != "migrate" {
        return Err("Unknown database startup mode".into());
    }
    let mut locked = false;
    if mode == "cli" && pending(&recorded(path)?) {
        acquire()?;
        locked = true;
    }
    let mut db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
    )?;
    configure(&db)?;
    let mut history = recorded_connection(&db)?;
    let has_pending = pending(&history);
    if has_pending && mode == "cli" && !locked {
        acquire()?;
    }
    if setup {
        if !db
            .prepare("SELECT 1 FROM sqlite_schema WHERE type='table' LIMIT 1")?
            .exists([])?
        {
            db.execute_batch("PRAGMA auto_vacuum=INCREMENTAL")?;
        }
        db.execute_batch("PRAGMA journal_mode=WAL")?;
    }
    if has_pending {
        report(json!({"type":"started"}))?;
    }
    let mut executed = Vec::new();
    if through >= 55 {
        if !matches!(preview(&history), Ok(None)) {
            reconcile(&mut db, &mut executed)?;
            history = recorded_connection(&db)?;
        }
        let skipped = conflicts(&history, through);
        if !skipped.is_empty() {
            let latest = history.last().map_or(0, |r| r.id);
            return Err(BadState(format!("This database's migration history would skip required schema migrations: {}. The migrator skips every id up to the highest recorded id ({latest}), regardless of name. It was probably written by a different build. Start the build that wrote it, or report this migration history so an upgrade path can be added.",skipped.join(", "))).into());
        }
    }
    let latest = history.last().map_or(0, |r| r.id);
    let remaining: Vec<_> = BATCHES
        .iter()
        .filter(|(id, _, _)| *id > latest && *id <= through)
        .collect();
    if !remaining.is_empty() {
        ensure_ledger(&db)?;
    }
    let total = remaining.len();
    for (index, &(id, name, steps)) in remaining.into_iter().enumerate() {
        report(
            json!({"type":"progress","current":index+1,"total":total,"id":id,"name":name,"log":latest>0}),
        )?;
        if apply_batch(&mut db, id, name, steps)
            .map_err(|cause| format!("Migration \"{id}_{name}\" failed: {cause}"))?
        {
            executed.push((id, name));
        }
    }
    let divergent = recorded_connection(&db)?
        .into_iter()
        .filter_map(|r| match BATCHES.iter().find(|entry| entry.0 == r.id) {
            None => Some(format!("{}:{} (unknown to this build)", r.id, r.name)),
            Some(&(_, name, _)) if r.name != name => {
                Some(format!("{}:{} (this build: {name})", r.id, r.name))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    if setup
        && !executed.is_empty()
        && db
            .prepare("SELECT 1 FROM sqlite_schema WHERE name='sqlite_stat1'")?
            .exists([])?
    {
        db.execute_batch("DELETE FROM sqlite_stat1; ANALYZE sqlite_schema;")?;
    }
    report(json!({"type":"complete","executed":executed,"divergent":divergent}))?;
    Ok(())
}

pub fn standalone(path: &Path, report: impl Fn(Value) -> io::Result<()>) -> Result<i64> {
    run_with(path, i64::MAX, "setup", report)?;
    Ok(recorded(path)?.last().map_or(0, |row| row.id))
}

fn run(path: &Path, through: i64, mode: &str) -> Result<()> {
    run_with(path, through, mode, frame)
}

pub fn dispatch(path: &Path, through: &std::ffi::OsStr, mode: &std::ffi::OsStr) -> ExitCode {
    let Some(limit) = through.to_str().and_then(|v| v.parse::<i64>().ok()) else {
        return ExitCode::FAILURE;
    };
    if let Err(error) = run(path, limit, mode.to_str().unwrap_or("")) {
        let code = error
            .downcast_ref::<rusqlite::Error>()
            .and_then(|e| e.sqlite_error())
            .map(|e| e.extended_code);
        let _ = frame(
            json!({"type":"error","kind":if error.is::<BadState>() {"BadState"} else {"Failed"},"message":error.to_string(),"sqliteCode":code}),
        );
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
