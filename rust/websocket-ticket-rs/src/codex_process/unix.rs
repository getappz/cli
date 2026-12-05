use super::*;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::Mutex as StdMutex;
use std::time::Duration;
use tokio::process::Child;
use tokio::sync::OnceCell;

pub struct Tree {
    pid: i32,
    child: StdMutex<Option<Child>>,
    status: OnceCell<Result<i32, String>>,
    stopping: Mutex<()>,
}

pub struct ClaudePipes {
    // The guard in the child sees EOF if the entire server is killed.
    _watch: UnixStream,
    gate: StdMutex<Option<UnixStream>>,
}

impl ClaudePipes {
    pub fn attach(command: &mut Command) -> io::Result<Self> {
        let pair = || -> io::Result<(UnixStream, OwnedFd)> {
            let (parent, child) = UnixStream::pair()?;
            // Keep sources above both targets, even when fd 3 or 4 was free.
            let fd = unsafe { libc::fcntl(child.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 5) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok((parent, unsafe { OwnedFd::from_raw_fd(fd) }))
        };
        let (watch, watch_child) = pair()?;
        let (gate, gate_child) = pair()?;
        unsafe {
            command.pre_exec(move || {
                if libc::dup2(watch_child.as_raw_fd(), 3) < 0
                    || libc::dup2(gate_child.as_raw_fd(), 4) < 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Ok(Self {
            _watch: watch,
            gate: StdMutex::new(Some(gate)),
        })
    }

    pub fn release(&self) -> io::Result<()> {
        if let Some(mut gate) = self.gate.lock().unwrap().take() {
            gate.write_all(b"ready\n")?;
        }
        Ok(())
    }
}

pub fn spawn(mut command: Command) -> napi::Result<Child> {
    // Node's detached POSIX spawner starts a new session and process group.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.spawn().map_err(error)
}

pub fn own(child: Child) -> napi::Result<Tree> {
    Ok(Tree {
        pid: child.id().unwrap() as i32,
        child: StdMutex::new(Some(child)),
        status: OnceCell::new(),
        stopping: Mutex::new(()),
    })
}

// Keep the leader waitable until the final group signal has been sent. Its PID
// cannot be reused as another session's PGID, even if the leader exited first.
fn observe(pid: i32, flags: i32) -> io::Result<Option<i32>> {
    loop {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT | flags,
            )
        };
        if rc == 0 {
            return Ok(if unsafe { info.si_pid() } == 0 {
                None
            } else {
                let code = unsafe { info.si_status() };
                Some(if info.si_code == libc::CLD_EXITED {
                    code
                } else {
                    -code
                })
            });
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

#[cfg(target_os = "linux")]
fn has_live_members(group: i32) -> Option<bool> {
    for entry in std::fs::read_dir("/proc").ok()?.flatten() {
        if entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<i32>().ok())
            .is_none()
        {
            continue;
        }
        let Ok(stat) = std::fs::read(entry.path().join("stat")) else {
            continue;
        };
        // The comm field in parentheses may itself contain spaces, ')' or non-UTF8.
        let Some(end) = stat.iter().rposition(|&b| b == b')') else {
            continue;
        };
        let mut fields = stat[end + 1..]
            .split(|b| b.is_ascii_whitespace())
            .filter(|s| !s.is_empty());
        let state = fields.next();
        let pgid = fields
            .nth(1)
            .and_then(|s| std::str::from_utf8(s).ok())
            .and_then(|s| s.parse::<i32>().ok());
        if pgid == Some(group) && !matches!(state, Some(b"Z" | b"X")) {
            return Some(true);
        }
    }
    Some(false)
}

#[cfg(target_os = "macos")]
fn has_live_members(group: i32) -> Option<bool> {
    // The unreaped leader occupies at most one slot. Any other member keeps
    // its graceful shutdown window, even if more than two members exist.
    let mut members = [0_i32; 2];
    let n = unsafe {
        libc::proc_listpgrppids(
            group,
            members.as_mut_ptr().cast(),
            std::mem::size_of_val(&members) as i32,
        )
    };
    (n > 0).then(|| members.iter().any(|&pid| pid != 0 && pid != group))
}

impl Tree {
    pub fn signal_leader(&self, signal: i32) -> io::Result<bool> {
        let child = self.child.lock().unwrap();
        if child.is_none() || observe(self.pid, libc::WNOHANG)?.is_some() {
            return Ok(false);
        }
        if unsafe { libc::kill(self.pid, signal) } == 0 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            Ok(false)
        } else {
            Err(err)
        }
    }
    pub async fn wait(&self) -> napi::Result<i32> {
        let pid = self.pid;
        self.status
            .get_or_init(|| async move {
                tokio::task::spawn_blocking(move || {
                    observe(pid, 0)
                        .and_then(|s| s.ok_or_else(|| io::Error::other("Missing exit status")))
                })
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())
            })
            .await
            .clone()
            .map_err(napi::Error::from_reason)
    }

    pub async fn stop(&self, milliseconds: u32) -> napi::Result<()> {
        let _guard = self.stopping.lock().await;
        if self.child.lock().unwrap().is_none() {
            return Ok(());
        }
        // Losing ownership of the leader also loses authority to signal this PGID.
        if observe(self.pid, libc::WNOHANG).is_ok() {
            unsafe {
                libc::kill(-self.pid, libc::SIGTERM);
            }
            let deadline = tokio::time::Instant::now() + Duration::from_millis(milliseconds.into());
            while tokio::time::Instant::now() < deadline {
                if matches!(observe(self.pid, libc::WNOHANG), Ok(Some(_))) {
                    let pid = self.pid;
                    if let Ok(Some(false)) =
                        tokio::task::spawn_blocking(move || has_live_members(pid)).await
                    {
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            if unsafe { libc::kill(-self.pid, libc::SIGKILL) } < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::ESRCH) {
                    return Err(error(err));
                }
            }
        }
        let _ = self.wait().await;
        let child = self.child.lock().unwrap().take();
        if let Some(mut child) = child {
            let _ = child.wait().await;
        }
        Ok(())
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        if self.child.get_mut().unwrap().is_some() && observe(self.pid, libc::WNOHANG).is_ok() {
            unsafe {
                libc::kill(-self.pid, libc::SIGKILL);
            }
        }
    }
}
