use serde_json::Value;
use std::cmp::Ordering;
use std::error::Error;
use std::ffi::OsString;
use std::fs;
use std::io::{self, ErrorKind};
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn available(port: u16) -> bool {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    // On macOS a wildcard listener can coexist with the loopback bind.
    #[cfg(target_os = "macos")]
    {
        use std::{net::TcpStream, time::Duration};
        if TcpListener::bind(address).is_err() {
            return false;
        }
        return match TcpStream::connect_timeout(&address, Duration::from_secs(1)) {
            Ok(_) => false,
            Err(error) => !matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock),
        };
    }
    #[cfg(not(target_os = "macos"))]
    TcpListener::bind(address).is_ok()
}

pub fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    let [helper, action, parameters @ ..] = args else {
        return None;
    };
    if helper != "__ssh-helper" {
        return None;
    }
    match (action.to_str()?, parameters) {
        ("pick-port", [file, default, window]) if !file.to_str()?.starts_with('-') => {
            pick_port(file.as_ref(), default, window)
        }
        ("runtime-port", [file]) if !file.to_str()?.starts_with('-') => {
            Some(match runtime_port(file.as_ref()) {
                Some((pid, port)) => {
                    print!("{pid} {port}");
                    ExitCode::SUCCESS
                }
                None => ExitCode::FAILURE,
            })
        }
        ("keep-server", [file, pid]) if !file.to_str()?.starts_with('-') => {
            let pid = pid.to_str()?.parse::<i64>().ok()?;
            Some(if keeps_server(file.as_ref(), pid) {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        ("update-remaining", [file]) if !file.to_str()?.starts_with('-') => {
            if let Some(remaining) = update_remaining(file.as_ref()) {
                print!("{remaining}");
            }
            Some(ExitCode::SUCCESS)
        }
        ("home-owned", [base]) if !base.to_str()?.starts_with('-') => {
            Some(if crate::ownership::home_owned(base.as_ref()) {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        ("wait-ready", [port, timeout, probe_timeout]) => Some(wait_ready(
            port.to_str()?.parse().ok()?,
            timeout.to_str()?.parse().ok()?,
            probe_timeout.to_str()?.parse().ok()?,
        )),
        _ => None,
    }
}

fn pick_port(file: &Path, default: &OsString, window: &OsString) -> Option<ExitCode> {
    let default: u16 = default.to_str()?.parse().ok()?;
    let window: u32 = window.to_str()?.parse().ok()?;
    let saved = match fs::read_to_string(file) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
        Err(_) => return None,
    };
    // Match the launcher's decimal parseInt for existing port files.
    let text = saved.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let digits = unsigned.bytes().take_while(u8::is_ascii_digit).count();
    let start = if digits == 0 {
        default
    } else {
        if text.starts_with('-') && unsigned[..digits].bytes().any(|b| b != b'0') {
            return None;
        }
        unsigned[..digits].parse().ok()?
    };
    let port = (start..=u16::MAX)
        .take(window as usize)
        .find(|port| available(*port));
    Some(match port {
        Some(port) => {
            print!("{port}");
            ExitCode::SUCCESS
        }
        None => ExitCode::FAILURE,
    })
}

fn load_runtime(file: &Path) -> Option<Value> {
    serde_json::from_slice(&fs::read(file).ok()?).ok()
}

fn update_remaining(file: &Path) -> Option<f64> {
    const TTL_MS: f64 = 60_000.0; // DESKTOP_UPDATE_IN_PROGRESS_TTL_MS

    let marker = load_runtime(file)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis() as f64;
    let start = marker["startedAt"].as_f64()?;
    let expires = marker["expiresAt"].as_f64()?;
    (start <= now && expires > now && expires > start).then(|| (expires - now).min(TTL_MS))
}

fn integer(value: &Value) -> Option<f64> {
    let number = match value {
        Value::String(text) if text.trim().is_empty() => 0.0,
        Value::String(text) => text.trim().parse().ok()?,
        Value::Bool(value) => u8::from(*value).into(),
        Value::Null => 0.0,
        _ => value.as_f64()?,
    };
    (number.is_finite() && number.fract() == 0.0).then_some(number)
}

fn runtime_port(file: &Path) -> Option<(u32, f64)> {
    let runtime = load_runtime(file)?;
    let pid = integer(runtime.get("pid")?)?;
    let port = integer(runtime.get("port")?)?;
    let origin = url::Url::parse(runtime["origin"].as_str()?).ok()?;
    if pid <= 0.0
        || pid > f64::from(u32::MAX)
        || origin.scheme() != "http"
        || !matches!(origin.host_str(), Some("127.0.0.1" | "localhost"))
    {
        return None;
    }
    let pid = pid as u32;
    crate::policy_cli::alive(pid).then_some((pid, port))
}

fn keeps_server(file: &Path, pid: i64) -> bool {
    let Some(runtime) = load_runtime(file) else {
        return false;
    };
    runtime["pid"].as_f64() == Some(pid as f64)
        && runtime["serverVersion"]
            .as_str()
            .is_some_and(|version| version_at_least(version, env!("CARGO_PKG_VERSION")))
}

fn version_at_least(version: &str, own_version: &str) -> bool {
    let number = r"(?:0|[1-9][0-9]*)";
    let identifier = format!(r"(?:{number}|[0-9]*[A-Za-z-][0-9A-Za-z-]*)");
    let exact = regex::Regex::new(&format!(
        r"^{number}\.{number}\.{number}(?:-{identifier}(?:\.{identifier})*)?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$"
    )).expect("valid service SemVer expression");
    if !exact.is_match(version) {
        return false;
    }
    fn parts(version: &str) -> (&str, Option<&str>) {
        let version = version.split('+').next().unwrap_or(version);
        version
            .split_once('-')
            .map_or((version, None), |(core, pre)| (core, Some(pre)))
    }
    let (core, pre) = parts(version);
    let (own_core, own_pre) = parts(own_version);
    let numeric = |left: &str, right: &str| (left.len(), left).cmp(&(right.len(), right));
    // Exact numeric components cannot contain leading zeros, so lengths compare arbitrary-size values.
    for (left, right) in core.split('.').zip(own_core.split('.')) {
        if let order @ (Ordering::Less | Ordering::Greater) = numeric(left, right) {
            return order.is_gt();
        }
    }
    let (Some(pre), Some(own_pre)) = (pre, own_pre) else {
        return pre.is_none();
    };
    for (left, right) in pre.split('.').zip(own_pre.split('.')) {
        let order = match (
            left.bytes().all(|b| b.is_ascii_digit()),
            right.bytes().all(|b| b.is_ascii_digit()),
        ) {
            (true, true) => numeric(left, right),
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => left.cmp(right),
        };
        if order != Ordering::Equal {
            return order.is_gt();
        }
    }
    pre.split('.').count() >= own_pre.split('.').count()
}

fn wait_ready(port: u16, timeout_ms: u64, probe_timeout_ms: u64) -> ExitCode {
    let started = Instant::now();
    let timeout = Duration::from_millis(timeout_ms);
    let mut builder = ureq::AgentBuilder::new()
        .try_proxy_from_env(false)
        .redirects(0);
    if probe_timeout_ms > 0 {
        // Node's request timeout starts on a connected socket. On Windows a
        // refused connect can take longer than the response timeout.
        builder = builder.timeout_read(Duration::from_millis(probe_timeout_ms));
    }
    let agent = builder.build();
    let path = format!("http://127.0.0.1:{port}/");
    let mut refused_only = true;
    while started.elapsed() < timeout {
        match agent.get(&path).call() {
            Ok(response) if (200..300).contains(&response.status()) => {
                if io::copy(&mut response.into_reader(), &mut io::sink()).is_ok() {
                    return ExitCode::SUCCESS;
                }
                refused_only = false;
            }
            Err(ureq::Error::Transport(error))
                if error
                    .source()
                    .and_then(|source| source.downcast_ref::<io::Error>())
                    .is_some_and(|source| source.kind() == ErrorKind::ConnectionRefused) => {}
            _ => refused_only = false,
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if refused_only {
        ExitCode::from(2)
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_occupied_only_candidate_fails() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(!available(port));
    }
}
