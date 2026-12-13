use std::mem::{size_of, zeroed};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::ptr::null;
use std::{
    io,
    process::{Child, Command},
};
use windows_sys::Win32::Foundation::{
    HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
};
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

fn job(memory_limit: Option<usize>) -> io::Result<OwnedHandle> {
    unsafe {
        let job = owned(CreateJobObjectW(null(), null()))?;
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if let Some(memory_limit) = memory_limit {
            limits.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_PROCESS_MEMORY;
            limits.ProcessMemoryLimit = memory_limit;
        }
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

/// Terminates the job and waits, briefly, for its processes to be gone.
pub(super) fn end(job: &OwnedHandle) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    unsafe {
        TerminateJobObject(job.as_raw_handle(), 1);
        let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = zeroed();
        while QueryInformationJobObject(
            job.as_raw_handle(),
            JobObjectBasicAccountingInformation,
            (&raw mut info).cast(),
            size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
            std::ptr::null_mut(),
        ) != 0
            && info.ActiveProcesses > 0
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}

/// Killing a process while it creates a child can strand that child suspended, holding every
/// inheritable handle. Keeping our own pipes out lets whoever launched us still see them close.
pub(crate) fn keep_std_handles_private() {
    let handles = [
        io::stdin().as_raw_handle(),
        io::stdout().as_raw_handle(),
        io::stderr().as_raw_handle(),
    ];
    for handle in handles {
        // This fails only for a missing handle, which a child could not hold open anyway.
        unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
    }
}

pub(crate) fn own_process(handle: HANDLE) -> io::Result<OwnedHandle> {
    let job = job(None)?;
    if unsafe { AssignProcessToJobObject(job.as_raw_handle(), handle) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(job)
}

// std exposes the process handle but not its initial thread handle. Before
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
pub(super) fn spawn(
    command: &mut Command,
    memory_limit: Option<usize>,
) -> io::Result<(Child, OwnedHandle)> {
    let job = job(memory_limit)?;
    let mut child = command
        .creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW)
        .spawn()?;
    let attach = unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) };
    let result = if attach == 0 {
        Err(io::Error::last_os_error())
    } else {
        resume(child.id())
    };
    if let Err(error) = result {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    Ok((child, job))
}
