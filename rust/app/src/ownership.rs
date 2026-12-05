use rusqlite::{Connection, Error, ErrorCode, OpenFlags};
use serde_json::Value;
#[cfg(unix)]
use std::time::Instant;
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

pub(crate) const NODE_OWNER_ATTEMPT: &str = "T3_STANDALONE_NODE_OWNER_ATTEMPT";

pub(crate) fn busy(error: &Error) -> bool {
    error.sqlite_error_code() == Some(ErrorCode::DatabaseBusy)
}

pub(crate) fn acquire(file: &Path, timeout: Duration) -> rusqlite::Result<Connection> {
    let db = Connection::open(file)?;
    db.busy_timeout(timeout)?;
    db.execute_batch("BEGIN EXCLUSIVE")?;
    Ok(db)
}

pub(crate) const STATE_DIR_OWNED_EXIT_CODE: u8 = 78;

pub(crate) fn serving_lock_path(base: &Path) -> PathBuf {
    base.join("runtime/service-serving.lock")
}

pub(crate) fn home_owned(base: &Path) -> bool {
    let serving = serving_lock_path(base);
    (serving.exists() && acquire(&serving, Duration::ZERO).is_err_and(|error| busy(&error)))
        || state_dir_owned(&base.join("userdata"))
}

pub(crate) fn state_dir_owned(dir: &Path) -> bool {
    match acquire(&dir.join("server-owner.sqlite"), Duration::ZERO) {
        Ok(lock) => drop(lock),
        Err(error) => return busy(&error),
    }
    legacy_owner_running(dir)
}

pub(crate) fn legacy_owner_running(dir: &Path) -> bool {
    runtime_record(dir).is_some_and(|record| legacy_process_running(&record))
}

pub(crate) fn legacy_server_running(dir: &Path) -> bool {
    let Some(record) = runtime_record(dir) else {
        return false;
    };
    // Server startup requires a persisted runtime record. SSH and the idle
    // launcher also recognize the loose PID records accepted by Node's probe.
    record["version"].as_f64() == Some(1.0)
        && record["port"]
            .as_f64()
            .is_some_and(|port| port.fract() == 0.0)
        && record["origin"].is_string()
        && record["startedAt"].is_string()
        && ["host", "devUrl", "serverVersion"]
            .iter()
            .all(|key| record.get(*key).is_none_or(Value::is_string))
        && ["privateNetworkOnly", "serviceManaged"]
            .iter()
            .all(|key| record.get(*key).is_none_or(Value::is_boolean))
        && record.get("managedPolicy").is_none_or(|policy| {
            policy.is_null()
                || ["source", "organization", "fingerprint"]
                    .iter()
                    .all(|key| policy[*key].is_string())
        })
        && legacy_process_running(&record)
}

fn runtime_record(dir: &Path) -> Option<Value> {
    serde_json::from_slice(&fs::read(dir.join("server-runtime.json")).ok()?).ok()
}

fn legacy_process_running(record: &Value) -> bool {
    if record.get("ownerId").is_some() {
        return false;
    }
    let Some(pid) = record["pid"].as_f64() else {
        return false;
    };
    if pid <= 0.0 || pid > f64::from(i32::MAX) || pid.fract() != 0.0 {
        return false;
    }
    let recorded_at = record["startedAt"].as_str().and_then(|text| {
        chrono::DateTime::parse_from_rfc3339(text)
            .ok()
            .map(|date| date.timestamp_millis())
    });
    legacy_owner_live(pid as u32, recorded_at)
}

#[cfg(unix)]
fn legacy_owner_live(pid: u32, recorded_at: Option<i64>) -> bool {
    crate::policy_cli::alive(pid)
        && recorded_at.is_none_or(|recorded| {
            unix_process_start(pid).is_none_or(|started| started <= recorded + 1000)
        })
}

#[cfg(unix)]
fn unix_process_start(pid: u32) -> Option<i64> {
    use std::process::{Command, Stdio};

    let mut child = Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "lstart="])
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) => return None,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let output = child.wait_with_output().ok()?;
    let text = std::str::from_utf8(&output.stdout).ok()?;
    chrono::NaiveDateTime::parse_from_str(text.trim(), "%a %b %e %T %Y")
        .ok()
        .map(|date| date.and_utc().timestamp_millis())
}

#[cfg(windows)]
fn legacy_owner_live(pid: u32, recorded_at: Option<i64>) -> bool {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, FILETIME, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        WaitForSingleObject,
    };

    // A denied liveness check, or missing start time, cannot establish PID reuse.
    let raw = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        )
    };
    if raw.is_null() {
        return io::Error::last_os_error().raw_os_error() == Some(ERROR_ACCESS_DENIED as i32);
    }
    let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
    if unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) } != WAIT_TIMEOUT {
        return false;
    }
    let Some(recorded) = recorded_at else {
        return true;
    };
    let [mut created, mut exited, mut kernel, mut user] = [FILETIME::default(); 4];
    if unsafe {
        GetProcessTimes(
            handle.as_raw_handle(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    } == 0
    {
        return true;
    }
    let ticks = (i64::from(created.dwHighDateTime) << 32) | i64::from(created.dwLowDateTime);
    let started = ticks / 10_000 - 11_644_473_600_000;
    started <= recorded + 1000
}

pub fn run(file: &Path, probe: bool) -> ExitCode {
    if probe {
        let result =
            Connection::open_with_flags(file, OpenFlags::SQLITE_OPEN_READ_ONLY).and_then(|db| {
                db.busy_timeout(Duration::ZERO)?;
                db.query_row("SELECT 1 FROM sqlite_schema LIMIT 1", [], |_| Ok(()))
            });
        println!("{}", result.is_err_and(|error| busy(&error)));
        return ExitCode::SUCCESS;
    }
    let lock = acquire(file, Duration::from_millis(250));
    let _lock = match lock {
        Ok(db) => db,
        Err(error) => {
            if busy(&error) {
                println!("busy");
            } else {
                eprintln!("Could not acquire server ownership: {error}");
            }
            return ExitCode::FAILURE;
        }
    };
    let _node_attempt = match std::env::var_os(NODE_OWNER_ATTEMPT) {
        None => None,
        Some(attempt) => match crate::service_cli::authorize_node_ownership(file, &attempt) {
            Ok(Some(guard)) => Some(guard),
            Ok(None) => {
                println!("busy");
                return ExitCode::FAILURE;
            }
            Err(error) => {
                eprintln!("Could not admit staged Node runtime: {error}");
                return ExitCode::FAILURE;
            }
        },
    };
    let mut output = io::stdout().lock();
    if writeln!(output, "held")
        .and_then(|_| output.flush())
        .is_err()
    {
        return ExitCode::FAILURE;
    }
    // EOF releases the exclusive transaction both on orderly shutdown and when the host dies.
    let _ = io::copy(&mut io::stdin().lock(), &mut io::sink());
    ExitCode::SUCCESS
}
