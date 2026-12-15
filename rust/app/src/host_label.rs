//! The environment's label, as Node's `resolveServerEnvironmentLabel` picks it: the override,
//! the machine's friendly name, its hostname (qualified under WSL), then the cwd's name.
use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

fn normalize(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

pub(crate) fn label(cwd: &Path) -> String {
    std::env::var("T3CODE_ENVIRONMENT_LABEL")
        .ok()
        .and_then(|label| normalize(&label))
        .or_else(friendly)
        .or_else(|| {
            let hostname = normalize(&hostname()?)?;
            if !wsl() {
                return Some(hostname);
            }
            // WSL inherits the Windows hostname, so qualify it to tell the two apart.
            Some(
                match std::env::var("WSL_DISTRO_NAME")
                    .ok()
                    .and_then(|d| normalize(&d))
                {
                    Some(distro) => format!("{hostname} WSL ({distro})"),
                    None => format!("{hostname} WSL"),
                },
            )
        })
        .or_else(|| normalize(cwd.file_name()?.to_str()?))
        .unwrap_or_else(|| "Appz Studio".into())
}

#[cfg(target_os = "macos")]
fn friendly() -> Option<String> {
    probe("scutil", &["--get", "ComputerName"])
}

#[cfg(target_os = "linux")]
fn friendly() -> Option<String> {
    fs::read_to_string("/etc/machine-info")
        .ok()
        .and_then(|raw| pretty_hostname(&raw))
        .or_else(|| probe("hostnamectl", &["--pretty"]))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn friendly() -> Option<String> {
    None
}

/// Node's `parseMachineInfoValue(raw, "PRETTY_HOSTNAME")`: the first assignment decides.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn pretty_hostname(raw: &str) -> Option<String> {
    let line = raw
        .lines()
        .map(str::trim)
        .find(|line| !line.starts_with('#') && line.starts_with("PRETTY_HOSTNAME="))?;
    let value = line["PRETTY_HOSTNAME=".len()..].trim();
    let quoted = value.len() >= 2
        && (value.starts_with('"') && value.ends_with('"')
            || value.starts_with('\'') && value.ends_with('\''));
    normalize(if quoted {
        &value[1..value.len() - 1]
    } else {
        value
    })
}

/// Startup waits on this, and `hostnamectl` can block on D-Bus, so it gets Node's 5 s.
#[cfg_attr(not(unix), allow(dead_code))]
fn probe(command: &str, args: &[&str]) -> Option<String> {
    let mut child = Command::new(command)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait().ok()? {
            Some(status) if status.success() => break,
            Some(_) => return None,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    let mut stdout = String::new();
    std::io::Read::read_to_string(child.stdout.as_mut()?, &mut stdout).ok()?;
    normalize(&stdout)
}

fn wsl() -> bool {
    cfg!(target_os = "linux")
        && fs::read_to_string("/proc/sys/kernel/osrelease")
            .is_ok_and(|release| release.to_lowercase().contains("microsoft"))
}

/// Node's `os.hostname()`.
#[cfg(unix)]
pub(crate) fn hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer outlives the call and its length is passed.
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return None;
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    Some(String::from_utf8_lossy(&buf[..end]).into_owned())
}

/// Node's `os.hostname()`: libuv's `GetHostNameW`, the DNS host name in its own case.
#[cfg(windows)]
pub(crate) fn hostname() -> Option<String> {
    use windows_sys::Win32::System::SystemInformation::{
        ComputerNameDnsHostname, GetComputerNameExW,
    };
    let mut buf = [0u16; 256];
    let mut size = buf.len() as u32;
    // SAFETY: the buffer outlives the call and `size` holds its length in characters.
    if unsafe { GetComputerNameExW(ComputerNameDnsHostname, buf.as_mut_ptr(), &mut size) } == 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..size as usize]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_pretty_hostname_as_node_does() {
        assert_eq!(
            pretty_hostname("# c\nPRETTY_HOSTNAME=\"Ada's box\"\n"),
            Some("Ada's box".into())
        );
        assert_eq!(
            pretty_hostname("  PRETTY_HOSTNAME= 'Desk' "),
            Some("Desk".into())
        );
        assert_eq!(
            pretty_hostname("PRETTY_HOSTNAME=plain\nPRETTY_HOSTNAME=later"),
            Some("plain".into())
        );
        // The first assignment decides, even when it is empty.
        assert_eq!(
            pretty_hostname("PRETTY_HOSTNAME=\"\"\nPRETTY_HOSTNAME=later"),
            None
        );
        assert_eq!(pretty_hostname("ICON_NAME=computer"), None);
    }

    #[test]
    fn uses_the_hostname_in_its_own_case() {
        let hostname = hostname().unwrap();
        assert!(!hostname.is_empty());
        if cfg!(windows) && std::env::var("T3CODE_ENVIRONMENT_LABEL").is_err() {
            assert_eq!(label(Path::new("/w/project")), hostname);
        }
    }
}
