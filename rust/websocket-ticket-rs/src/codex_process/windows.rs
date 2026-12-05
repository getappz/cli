use super::*;
use std::mem::{size_of, zeroed};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::null;
use tokio::sync::watch;
use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
use windows_sys::Win32::System::JobObjects::*;
use windows_sys::Win32::System::Threading::*;
// Win32 transfers ownership of each successful creation/open handle to this caller.
fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

fn job() -> io::Result<OwnedHandle> {
    unsafe {
        let job = owned(CreateJobObjectW(null(), null()))?;
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(job)
    }
}

// Tokio exposes the process handle but not its initial thread handle. Before
// the first resume, the suspended child has not run any user code.
fn resume(pid: u32) -> io::Result<()> {
    unsafe {
        let snapshot = owned(CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0))?;
        let mut entry: THREADENTRY32 = zeroed();
        entry.dwSize = size_of::<THREADENTRY32>() as u32;
        let mut found = Thread32First(snapshot.as_raw_handle(), &mut entry);
        while found != 0 {
            if entry.th32OwnerProcessID == pid {
                let thread = owned(OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID))?;
                if ResumeThread(thread.as_raw_handle()) == u32::MAX {
                    return Err(io::Error::last_os_error());
                }
                return Ok(());
            }
            found = Thread32Next(snapshot.as_raw_handle(), &mut entry);
        }
        Err(io::Error::last_os_error())
    }
}

pub struct Tree {
    job: std::sync::Mutex<Option<OwnedHandle>>,
    status: watch::Receiver<Option<Result<i32, String>>>,
}
impl Tree {
    pub async fn wait(&self) -> napi::Result<i32> {
        let mut status = self.status.clone();
        loop {
            if let Some(result) = status.borrow_and_update().as_ref() {
                return result.clone().map_err(napi::Error::from_reason);
            }
            status
                .changed()
                .await
                .map_err(|e| napi::Error::from_reason(e.to_string()))?;
        }
    }

    pub async fn stop(&self, milliseconds: u32) -> napi::Result<()> {
        let job = self.job.lock().unwrap().take();
        if let Some(job) = job {
            // Terminating the job includes descendants after the direct child exits.
            // Dropping its only handle is the backstop if Windows rejects a query.
            unsafe {
                TerminateJobObject(job.as_raw_handle(), 1);
            }
            let deadline =
                tokio::time::Instant::now() + std::time::Duration::from_millis(milliseconds.into());
            loop {
                let mut accounting: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { zeroed() };
                let ok = unsafe {
                    QueryInformationJobObject(
                        job.as_raw_handle(),
                        JobObjectBasicAccountingInformation,
                        (&raw mut accounting).cast(),
                        size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                        std::ptr::null_mut(),
                    )
                };
                if ok == 0
                    || accounting.ActiveProcesses == 0
                    || tokio::time::Instant::now() >= deadline
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }
        Ok(())
    }
}

pub fn spawn(mut command: Command) -> napi::Result<tokio::process::Child> {
    command
        .creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW)
        .spawn()
        .map_err(error)
}

pub fn own(mut child: tokio::process::Child) -> napi::Result<Tree> {
    let job = job().map_err(error)?;
    let assigned =
        unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.raw_handle().unwrap()) };
    if assigned == 0 {
        return Err(error(io::Error::last_os_error()));
    }
    resume(child.id().unwrap()).map_err(error)?;
    let (tx, status) = watch::channel(None);
    tokio::spawn(async move {
        tx.send_replace(Some(
            child
                .wait()
                .await
                .map(|s| s.code().unwrap_or(1))
                .map_err(|e| e.to_string()),
        ));
    });
    Ok(Tree {
        job: std::sync::Mutex::new(Some(job)),
        status,
    })
}
