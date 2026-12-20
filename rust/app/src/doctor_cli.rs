use rusqlite::{Connection, OpenFlags};
use std::{
    ffi::OsString,
    fs,
    io::{self, IsTerminal, Write},
    path::Path,
    process::ExitCode,
    time::{Duration, Instant},
};
#[path = "doctor_store.rs"]
pub(crate) mod store;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
pub(crate) const BUSY: &str = "Stop the Appz Studio server and desktop app, including any version before 0.1.0, before repairing the database.";
fn bytes(n: u64) -> String {
    let kib = n.div_ceil(1024);
    let mib = n as f64 / 1048576.0;
    if (mib * 10.0).round() >= 10240.0 {
        format!("{:.2} GiB", n as f64 / 1073741824.0)
    } else if kib >= 1024 {
        format!("{mib:.1} MiB")
    } else {
        format!("{kib} KiB")
    }
}
fn time(start: Instant) -> String {
    let n = start.elapsed().as_secs();
    format!("{}:{:02}", n / 60, n % 60)
}
fn db(path: &Path, write: bool) -> Result<Connection> {
    if !path.is_file() {
        return Err("No existing Appz Studio database was found in this data directory.".into());
    }
    let flags = if write {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    Ok(Connection::open_with_flags(
        path,
        flags | OpenFlags::SQLITE_OPEN_URI,
    )?)
}
fn exclusive(c: &Connection) -> Result<()> {
    c.busy_timeout(Duration::ZERO)?;
    c.execute_batch("PRAGMA main.locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE; COMMIT")
        .map_err(|e| {
            if matches!(
                e.sqlite_error_code(),
                Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
            ) {
                BUSY.into()
            } else {
                Box::new(e) as Box<dyn std::error::Error>
            }
        })
}
fn legacy_counts(c: &Connection, current: &Path) -> Result<(i64, i64)> {
    let mut uri = url::Url::from_file_path(current).map_err(|_| "Invalid database path")?;
    uri.set_query(Some("mode=ro"));
    c.execute("ATTACH DATABASE ? AS current_v2", [uri.as_str()])?;
    Ok(c.query_row("SELECT (SELECT count(*) FROM main.projection_projects old WHERE old.deleted_at IS NULL AND NOT EXISTS(SELECT 1 FROM current_v2.projection_projects c WHERE c.project_id=old.project_id)),(SELECT count(*) FROM main.projection_threads old WHERE old.deleted_at IS NULL AND NOT EXISTS(SELECT 1 FROM current_v2.orchestration_v2_projection_threads c WHERE c.thread_id=old.thread_id))",[],|r|Ok((r.get(0)?,r.get(1)?)))?)
}
fn missing(p: i64, t: i64) -> String {
    format!(
        "The current database is missing legacy records. Projects missing: {p}. Threads missing: {t}. Keep the old database for recovery."
    )
}
fn remove_legacy(path: &Path, old: &Path) -> Result<()> {
    let c = db(old, true)?;
    exclusive(&c)?;
    let (p, t) = legacy_counts(&c, path)?;
    if p > 0 || t > 0 {
        return Err(missing(p, t).into());
    }
    #[cfg(windows)]
    drop(c);
    for suffix in ["", "-wal", "-shm"] {
        let mut name = old.as_os_str().to_owned();
        name.push(suffix);
        if let Err(e) = fs::remove_file(name)
            && e.kind() != io::ErrorKind::NotFound
        {
            return Err(e.into());
        }
    }
    Ok(())
}
fn compact(path: &Path) -> Result<()> {
    let parent = path.parent().unwrap();
    let _owner = crate::serve::ownership(parent).map_err(|_| {
        fs::read(parent.join("server-runtime.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .and_then(|state| {
                let pid = u32::try_from(state["pid"].as_u64()?).ok()?;
                if !crate::policy_cli::alive(pid) {
                    return None;
                }
                Some(format!(
                    "Stop Appz Studio server process {pid}{} before repairing the database.",
                    if state["serviceManaged"] == true {
                        ""
                    } else {
                        ", which the background service did not start,"
                    }
                ))
            })
            .unwrap_or_else(|| BUSY.into())
    })?;
    repair(path)
}

/// The offline repair itself, for a caller that already owns the state directory.
pub(crate) fn repair(path: &Path) -> Result<()> {
    let before = fs::metadata(path)?.len();
    let started = Instant::now();
    let mut c = db(path, true)?;
    exclusive(&c)?;
    let step = |s: &str| println!("  [{}] {s}", time(started));
    step("Removing superseded events");
    let removed = store::prune(&mut c, &mut || true)?;
    step("Rewriting the database file");
    c.execute_batch("PRAGMA auto_vacuum=INCREMENTAL; VACUUM")?;
    step("Rebuilding the search index");
    store::rebuild(&mut c)?;
    step("Flushing the write-ahead log");
    c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
    drop(c);
    println!(
        "Done in {}: {} -> {}, {removed} superseded {} removed.",
        time(started),
        bytes(before),
        bytes(fs::metadata(path)?.len()),
        if removed == 1 { "event" } else { "events" }
    );
    Ok(())
}
fn choose(label: &str, selected: bool) -> Result<bool> {
    print!("{label} {} ", if selected { "[Y/n]" } else { "[y/N]" });
    io::stdout().flush()?;
    let mut answer = String::new();
    if io::stdin().read_line(&mut answer)? == 0 {
        return Ok(false);
    }
    Ok(match answer.trim().to_ascii_lowercase().as_str() {
        "" => selected,
        "y" | "yes" => true,
        _ => false,
    })
}
fn run(args: &[OsString]) -> Result<()> {
    let mut a = args.iter();
    let mut fix = false;
    let mut dry = false;
    let mut base = None;
    while let Some(s) = a.next() {
        match s.to_str() {
            Some("--fix") => fix = true,
            Some("--dry-run") => dry = true,
            Some("--base-dir") => {
                base = Some(
                    a.next()
                        .and_then(|v| v.to_str())
                        .ok_or("--base-dir requires a path")?,
                )
            }
            Some(value) if value.starts_with("--base-dir=") => base = Some(&value[11..]),
            _ => return Err(format!("Unexpected argument: {}", s.to_string_lossy()).into()),
        }
    }
    let dir = crate::policy_cli::state_directory(base);
    let path = dir.join("statev2.sqlite");
    let old = dir.join("state.sqlite");
    let c = db(&path, false)?;
    let pragma = |name: &str| {
        c.pragma_query_value(None, name, |r| r.get::<_, i64>(0).map(|v| v.max(0) as u64))
    };
    let size = pragma("page_size")?;
    let used = pragma("page_count")? * size;
    let free = pragma("freelist_count")? * size;
    let incremental = pragma("auto_vacuum")? == 2;
    drop(c);
    println!("Database: {}, {} reclaimable.", bytes(used), bytes(free));
    let mut legacy = false;
    let mut old_size = 0;
    if old.try_exists()? {
        old_size = fs::metadata(&old)?.len();
        println!(
            "Database from before 0.1.0: {}, kept for rolling back.",
            bytes(old_size)
        );
        match db(&old, false).and_then(|c| legacy_counts(&c, &path)) {
            Ok((0, 0)) => legacy = true,
            Ok((p, t)) => println!("  {}", missing(p, t)),
            Err(_) => println!(
                "  Could not check for missing projects or threads. Keep the old database."
            ),
        }
    }
    let repair = !incremental || free > 0;
    let recommended = !incremental || free >= 1073741824;
    if !repair && !legacy {
        println!("Nothing to repair.");
        return Ok(());
    }
    if repair {
        println!(
            "\nReclaim database space{}\n  {}\n  Rewrites the whole {} database, which can take more than an hour on a large database or slow disk.\n  Pauses the background service, if installed, while it runs and may need temporary disk space.",
            if recommended { " (recommended)" } else { "" },
            if incremental {
                "Returns unused space to disk."
            } else {
                "Returns unused space to disk and turns on automatic shrinking."
            },
            bytes(used)
        );
    }
    if legacy {
        println!(
            "\nDelete the database from before 0.1.0\n  Frees {}.\n  Warning: after this, a Appz Studio version before 0.1.0 starts with no threads or settings, so you can no longer roll back.",
            bytes(old_size)
        );
    }
    if dry {
        println!("\nDry run: nothing changed.");
        return Ok(());
    }
    if !fix && !(io::stdin().is_terminal() && io::stdout().is_terminal()) {
        println!("\nRun in a terminal to choose repairs, or pass --fix for the recommended ones.");
        return Ok(());
    }
    let do_db = repair
        && if fix {
            recommended
        } else {
            choose("Reclaim database space?", recommended)?
        };
    let do_old = legacy && !fix && choose("Delete the database from before 0.1.0?", false)?;
    if !do_db && !do_old {
        println!(
            "{}",
            if fix {
                "No recommended repairs; nothing changed."
            } else {
                "No repairs selected; nothing changed."
            }
        );
        return Ok(());
    }
    if do_db {
        if let Ok(Some(shortfall)) =
            crate::service_cli::reclaim_space_shortfall(&path, used.saturating_sub(free))
        {
            return Err(format!(
                "Reclaiming needs {} of free disk space in {}. {} is free.",
                bytes(shortfall.needed),
                shortfall.directory.display(),
                bytes(shortfall.available)
            ).into());
        }
        println!("\nReclaiming database space. Each step is shown as it starts.");
        crate::service_cli::with_stopped(dir.parent().ok_or("Missing T3 home")?, || {
            compact(&path).map_err(|e| e.to_string())
        })?
    }
    if do_old {
        remove_legacy(&path, &old)?;
        println!("\nDeleted the database from before 0.1.0.");
    }
    Ok(())
}
pub fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    if args.first()? != "doctor" {
        return None;
    }
    Some(match run(&args[1..]) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    })
}
