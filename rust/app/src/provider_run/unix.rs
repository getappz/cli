use std::{
    io,
    os::{
        fd::AsRawFd,
        unix::{net::UnixStream, process::CommandExt},
    },
    process::{Child, Command},
};

// The watcher remains in the provider's process group until its controlling
// descriptor closes, even if the server dies without running Rust destructors.
// It owns no inherited database, listener or stdio descriptors.
pub(super) fn spawn(cmd: &mut Command) -> io::Result<(Child, UnixStream)> {
    let (parent, watch) = UnixStream::pair()?;
    let read_fd = watch.as_raw_fd();
    let max_fd = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) };
    if max_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // Only async-signal-safe system calls may execute between fork and exec.
    unsafe {
        cmd.process_group(0).pre_exec(move || {
            if libc::setpgid(0, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            match libc::fork() {
                -1 => Err(io::Error::last_os_error()),
                0 => {
                    if libc::dup2(read_fd, 0) < 0 {
                        libc::kill(0, libc::SIGKILL);
                        libc::_exit(1);
                    }
                    #[cfg(target_os = "linux")]
                    let closed = libc::syscall(libc::SYS_close_range, 1_u32, u32::MAX, 0_u32) == 0;
                    #[cfg(not(target_os = "linux"))]
                    let closed = false;
                    if !closed {
                        for fd in 1..max_fd {
                            libc::close(fd as libc::c_int);
                        }
                    }
                    let mut byte = 0u8;
                    loop {
                        let n = libc::read(0, (&raw mut byte).cast(), 1);
                        if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
                        {
                            continue;
                        }
                        break;
                    }
                    libc::kill(0, libc::SIGKILL);
                    libc::_exit(0);
                }
                _ => Ok(()),
            }
        });
    }
    // Keep read_fd live until the child has entered its pre_exec callback.
    // On Linux, concurrent fork+exec in another thread can briefly hold a freshly
    // copied executable's write descriptor open across fork, causing ETXTBSY.
    let mut attempt = 0;
    let child = loop {
        match cmd.spawn() {
            Ok(child) => break child,
            Err(error) if error.raw_os_error() == Some(libc::ETXTBSY) && attempt < 10 => {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Err(error) => return Err(error),
        }
    };
    drop(watch);
    Ok((child, parent))
}
