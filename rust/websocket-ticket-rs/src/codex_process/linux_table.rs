use napi_derive::napi;
use std::{fs, io, path::Path};

#[napi(object)]
pub struct ClaudeProcessIdentity {
    pub pid: i32,
    pub ppid: i32,
    pub pgid: i32,
    pub start_time_seconds: i64,
    pub start_time_micros: i64,
}

#[derive(Clone, Copy)]
struct ProcessClock {
    boot: i64,
    hz: i64,
}

impl ProcessClock {
    fn read() -> io::Result<Self> {
        let stat = fs::read_to_string("/proc/stat")?;
        let boot = stat
            .lines()
            .find_map(|s| s.strip_prefix("btime ")?.parse().ok())
            .ok_or_else(|| io::Error::other("missing Linux boot time"))?;
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        if hz <= 0 {
            return Err(io::Error::other("invalid Linux clock tick rate"));
        }
        Ok(Self {
            boot,
            hz: hz as i64,
        })
    }
}

fn identity(bytes: &[u8], pid: i32, clock: ProcessClock) -> Option<ClaudeProcessIdentity> {
    // comm is arbitrary bytes and can contain spaces, newlines and right parentheses.
    let end = bytes.iter().rposition(|&b| b == b')')?;
    let fields = std::str::from_utf8(&bytes[end + 1..]).ok()?;
    let mut fields = fields.split_ascii_whitespace();
    fields.next()?; // state, field 3
    let ppid = fields.next()?.parse().ok()?;
    let pgid = fields.next()?.parse().ok()?;
    let ticks: i64 = fields.nth(16)?.parse().ok()?; // starttime, field 22
    let secs = clock.boot.checked_add(ticks / clock.hz)?;
    Some(ClaudeProcessIdentity {
        pid,
        ppid,
        pgid,
        start_time_seconds: secs,
        start_time_micros: secs
            .checked_mul(1_000_000)?
            .checked_add((ticks % clock.hz) * 1_000_000 / clock.hz)?,
    })
}

fn table() -> io::Result<Vec<ClaudeProcessIdentity>> {
    let clock = ProcessClock::read()?;
    let mut rows = Vec::new();
    for entry in fs::read_dir(Path::new("/proc"))? {
        let entry = entry?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<i32>().ok())
        else {
            continue;
        };
        // A process may exit or be inaccessible between readdir and read.
        let Ok(bytes) = fs::read(entry.path().join("stat")) else {
            continue;
        };
        if let Some(row) = identity(&bytes, pid, clock) {
            rows.push(row);
        }
    }
    if rows.is_empty() { return Err(io::Error::other("empty Linux process table")); }
    Ok(rows)
}

#[napi]
pub async fn claude_linux_process_table() -> napi::Result<Vec<ClaudeProcessIdentity>> {
    tokio::task::spawn_blocking(table)
        .await
        .map_err(|e| napi::Error::from_reason(e.to_string()))?
        .map_err(super::error)
}
