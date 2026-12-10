use crate::serve::terminal;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default)]
pub(super) struct Listener {
    pub(super) pid: Option<u32>,
    pub(super) name: Option<String>,
    pub(super) agent: Option<String>,
    pub(super) terminal: Option<terminal::Key>,
}

pub(super) fn discover(
    urls: &[url::Url],
    owners: &BTreeMap<u32, terminal::Key>,
) -> BTreeMap<u16, Listener> {
    if (cfg!(windows) && urls.is_empty() && owners.is_empty())
        || std::env::var("T3CODE_PORT_DISCOVERY").as_deref() == Ok("0")
    {
        return BTreeMap::new();
    }
    let ports = urls
        .iter()
        .filter_map(url::Url::port_or_known_default)
        .collect();
    let mut listeners = scan(&ports, owners);
    for listener in listeners.values_mut() {
        listener.terminal = listener.pid.and_then(|pid| owners.get(&pid)).cloned();
        if listener.terminal.is_some() {
            listener.agent = None;
        }
    }
    listeners
}

#[cfg(windows)]
fn scan(ports: &BTreeSet<u16>, owners: &BTreeMap<u32, terminal::Key>) -> BTreeMap<u16, Listener> {
    use std::os::windows::process::CommandExt;
    let Some(root) = std::env::var_os("SystemRoot") else {
        return BTreeMap::new();
    };
    let mut cmd =
        std::process::Command::new(std::path::PathBuf::from(root).join("System32/netstat.exe"));
    cmd.creation_flags(0x08000000).arg("-ano");
    let Some(raw) = command_output(&mut cmd) else {
        return BTreeMap::new();
    };
    let mut listeners = BTreeMap::new();
    for line in raw.lines() {
        let mut fields = line.split_whitespace();
        if !fields
            .next()
            .is_some_and(|field| field.eq_ignore_ascii_case("TCP"))
        {
            continue;
        }
        let Some(port) = fields.next().and_then(local_port) else {
            continue;
        };
        // The foreign port is zero for listeners independent of Windows' language.
        if !fields
            .next()
            .is_some_and(|endpoint| endpoint.ends_with(":0"))
        {
            continue;
        }
        let pid = fields
            .last()
            .and_then(|value| value.parse().ok())
            .filter(|pid| *pid != 0);
        if ports.contains(&port) || pid.is_some_and(|pid| owners.contains_key(&pid)) {
            listeners.entry(port).or_insert_with(|| Listener {
                pid,
                name: pid.and_then(windows_name),
                ..Listener::default()
            });
        }
    }
    listeners
}

#[cfg(windows)]
fn windows_name(pid: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let mut path = [0; 32768];
    let mut size = path.len() as u32;
    let result = unsafe { QueryFullProcessImageNameW(handle, 0, path.as_mut_ptr(), &mut size) };
    unsafe { CloseHandle(handle) };
    if result == 0 {
        return None;
    }
    let path = String::from_utf16_lossy(&path[..size as usize]);
    let path = std::path::Path::new(&path);
    let has_exe_suffix = path
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"));
    let name = if has_exe_suffix {
        path.file_stem()
    } else {
        path.file_name()
    }?;
    Some(name.to_string_lossy().into_owned())
}

#[cfg(target_os = "linux")]
fn scan(ports: &BTreeSet<u16>, owners: &BTreeMap<u32, terminal::Key>) -> BTreeMap<u16, Listener> {
    use std::fs;

    let mut sockets = BTreeMap::new();
    let mut listeners = BTreeMap::new();
    for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let Ok(raw) = fs::read_to_string(table) else {
            continue;
        };
        for line in raw.lines().skip(1) {
            let mut fields = line.split_whitespace();
            let Some((host, port)) = fields.nth(1).and_then(|local| local.split_once(':')) else {
                continue;
            };
            if !matches!(
                host,
                "00000000"
                    | "0100007F"
                    | "00000000000000000000000000000000"
                    | "00000000000000000000000001000000"
                    | "0000000000000000FFFF00000100007F"
            ) || fields.nth(1) != Some("0A")
            {
                continue;
            }
            let Ok(port) = u16::from_str_radix(port, 16) else {
                continue;
            };
            if let Some(inode) = fields.nth(5) {
                sockets.insert(format!("socket:[{inode}]"), port);
                listeners.entry(port).or_insert_with(Listener::default);
            }
        }
    }
    let Ok(processes) = fs::read_dir("/proc") else {
        return listeners;
    };
    let mut remaining = 50_000;
    let mut ambiguous = BTreeSet::new();
    for process in processes.flatten() {
        if sockets.is_empty() || remaining == 0 {
            break;
        }
        let Some(pid) = process
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let path = process.path();
        let Ok(fds) = fs::read_dir(path.join("fd")) else {
            continue;
        };
        for fd in fds.flatten().take(remaining) {
            remaining -= 1;
            let Ok(link) = fs::read_link(fd.path()) else {
                continue;
            };
            if let Some(port) = link.to_str().and_then(|link| sockets.remove(link)) {
                let listener = listeners.get_mut(&port).unwrap();
                if listener.pid.is_some_and(|known| known != pid) {
                    ambiguous.insert(port);
                }
                if listener.pid.is_none() {
                    listener.pid = Some(pid);
                    listener.agent = linux_agent(&path);
                    listener.name = fs::read_to_string(path.join("comm"))
                        .ok()
                        .map(|name| name.trim().to_owned())
                        .filter(|name| !name.is_empty());
                }
            }
        }
    }
    ambiguous.extend(sockets.into_values());
    for port in ambiguous {
        listeners.get_mut(&port).unwrap().agent = None;
    }
    listeners.retain(|port, listener| {
        ports.contains(port)
            || listener.agent.is_some()
            || listener.pid.is_some_and(|pid| owners.contains_key(&pid))
    });
    listeners
}

#[cfg(target_os = "linux")]
fn linux_agent(path: &std::path::Path) -> Option<String> {
    let stat = std::fs::read_to_string(path.join("stat")).ok()?;
    let parent: u32 = stat
        .rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()?;
    let cmdline = std::fs::read(path.join("cmdline")).ok()?;
    let environ = std::fs::read(path.join("environ")).ok()?;
    if parent == std::process::id()
        || cmdline
            .split(|byte| *byte == 0)
            .any(|arg| arg.starts_with(b"--remote-debugging-port="))
    {
        return None;
    }
    environ
        .split(|byte| *byte == 0)
        .find_map(|entry| entry.strip_prefix(b"T3CODE_THREAD_ID="))
        .and_then(|owner| agent_id(std::str::from_utf8(owner).ok()?))
}

#[cfg(unix)]
fn agent_id(owner: &str) -> Option<String> {
    let owner = owner.trim();
    (!owner.is_empty() && !owner.chars().any(char::is_control)).then(|| owner.to_owned())
}

#[cfg(not(any(windows, target_os = "linux")))]
fn scan(ports: &BTreeSet<u16>, owners: &BTreeMap<u32, terminal::Key>) -> BTreeMap<u16, Listener> {
    let Some(raw) = command_output(std::process::Command::new("lsof").args([
        "-iTCP",
        "-sTCP:LISTEN",
        "-P",
        "-n",
        "-F",
        "pcn",
    ])) else {
        return BTreeMap::new();
    };
    let (mut pid, mut name) = (None, None);
    let mut listeners = BTreeMap::new();
    for line in raw.lines() {
        if let Some(value) = line.strip_prefix('p') {
            pid = value.parse().ok();
            name = None;
        } else if let Some(value) = line.strip_prefix('c') {
            name = Some(value.to_owned());
        } else if let Some(port) = line.strip_prefix('n').and_then(local_port) {
            listeners.entry(port).or_insert_with(|| Listener {
                pid,
                name: name.clone(),
                ..Listener::default()
            });
        }
    }
    #[cfg(target_os = "macos")]
    if !listeners.is_empty() {
        let pids: BTreeSet<_> = listeners
            .values()
            .filter_map(|listener| listener.pid)
            .collect();
        let pids = pids
            .into_iter()
            .map(|pid| pid.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let owners = command_output(std::process::Command::new("/bin/ps").args([
            "-E",
            "-ww",
            "-o",
            "pid=,ppid=,command=",
            "-p",
            &pids,
        ]))
        .map(|output| macos_agents(&output, std::process::id()))
        .unwrap_or_default();
        for listener in listeners.values_mut() {
            listener.agent = listener.pid.and_then(|pid| owners.get(&pid)).cloned();
        }
    }
    listeners.retain(|port, listener| {
        ports.contains(port)
            || listener.agent.is_some()
            || listener.pid.is_some_and(|pid| owners.contains_key(&pid))
    });
    listeners
}

#[cfg(any(target_os = "macos", all(test, unix)))]
fn macos_agents(output: &str, server_pid: u32) -> BTreeMap<u32, String> {
    output
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse().ok()?;
            let parent: u32 = fields.next()?.parse().ok()?;
            let args: Vec<_> = fields.collect();
            if parent == server_pid
                || args
                    .iter()
                    .any(|arg| arg.starts_with("--remote-debugging-port="))
            {
                return None;
            }
            let thread = args
                .iter()
                .find_map(|arg| arg.strip_prefix("T3CODE_THREAD_ID="))?;
            Some((pid, agent_id(thread)?))
        })
        .collect()
}

#[cfg(not(target_os = "linux"))]
fn local_port(endpoint: &str) -> Option<u16> {
    let (host, port) = endpoint.rsplit_once(':')?;
    if !matches!(
        host,
        "*" | "localhost"
            | "127.0.0.1"
            | "0.0.0.0"
            | "::"
            | "[::]"
            | "[::1]"
            | "[::ffff:127.0.0.1]"
    ) {
        return None;
    }
    port.parse().ok().filter(|port| *port != 0)
}

#[cfg(not(target_os = "linux"))]
fn command_output(cmd: &mut std::process::Command) -> Option<String> {
    use std::io::{Read, Seek};
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    const LIMIT: u64 = 16 * 1024 * 1024;
    let mut file = tempfile::tempfile().ok()?;
    let mut child = crate::provider_run::Tree::new(
        cmd.stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(file.try_clone().ok()?),
    )
    .ok()?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if Instant::now() >= deadline || file.metadata().ok()?.len() > LIMIT {
            return None;
        }
        if let Some(status) = child.try_wait().ok()? {
            if !status.success() {
                return None;
            }
            file.rewind().ok()?;
            let mut raw = Vec::new();
            file.take(LIMIT + 1).read_to_end(&mut raw).ok()?;
            return (raw.len() as u64 <= LIMIT).then(|| String::from_utf8_lossy(&raw).into_owned());
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}
