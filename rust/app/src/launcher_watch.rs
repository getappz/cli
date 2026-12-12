//! Port of the Node server's `launcherWatch.ts`: a server started by an app (which passes its own
//! process id in `T3CODE_LAUNCHER_PID`) stops once that app is gone. Without this an orphaned
//! server keeps the T3 home's ownership lock and the app's next launch cannot start its own.
use std::time::Duration;

const VARIABLE: &str = "T3CODE_LAUNCHER_PID";
// The desktop's stop grace; a lost launcher cannot escalate, so the server exits on its own.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// Resolves when the launcher named in `T3CODE_LAUNCHER_PID` is gone; never without one.
pub(crate) async fn lost() {
    let Some(pid) = std::env::var(VARIABLE)
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|pid| *pid > 1)
    else {
        return std::future::pending().await;
    };
    wait(pid).await;
    eprintln!("server launcher (pid {pid}) is gone; shutting down the backend");
    // fire-and-forget: a stuck shutdown must not keep holding the ownership lock.
    std::thread::spawn(|| {
        std::thread::sleep(SHUTDOWN_GRACE);
        eprintln!("backend shutdown timed out after launcher loss");
        std::process::exit(1);
    });
}

#[cfg(windows)]
async fn wait(pid: u32) {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_FAILED};
    use windows_sys::Win32::System::Threading::{
        INFINITE, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };
    // A handle pins the launcher's identity, so a reused pid cannot pass for it.
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        return;
    }
    let handle = handle as usize;
    let _ = tokio::task::spawn_blocking(move || unsafe {
        let handle = handle as windows_sys::Win32::Foundation::HANDLE;
        let result = WaitForSingleObject(handle, INFINITE);
        CloseHandle(handle);
        result == WAIT_FAILED
    })
    .await;
}

#[cfg(unix)]
async fn wait(pid: u32) {
    let parent = unsafe { libc::getppid() };
    loop {
        let alive = unsafe { libc::kill(pid as libc::pid_t, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
        // Any parent change also signals loss when the launcher is the parent, as Node checks.
        let reparented = parent as u32 == pid && unsafe { libc::getppid() } != parent;
        if !alive || reparented {
            return;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}
