use std::ffi::OsString;
use std::io::{self, Read};
use std::os::fd::FromRawFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitCode};

fn socket(fd: i32) -> bool {
    let mut kind = 0i32;
    let mut size = size_of::<i32>() as libc::socklen_t;
    unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_TYPE,
            (&raw mut kind).cast(),
            &mut size,
        ) == 0
            && kind == libc::SOCK_STREAM
    }
}

// After fork only use async-signal-safe operations. The kernel closes the server's peer even on
// SIGKILL. The watcher ignores its own group's TERM so uncooperative members get KILL five seconds later.
fn watch() -> ! {
    unsafe {
        libc::close(0);
        libc::close(1);
        libc::close(2);
        libc::signal(libc::SIGTERM, libc::SIG_IGN);
        let mut byte = 0u8;
        loop {
            let read = libc::read(3, (&raw mut byte).cast(), 1);
            if read == 0 || (read < 0 && *libc::__errno_location() != libc::EINTR) {
                break;
            }
        }
        libc::close(3);
        libc::kill(0, libc::SIGTERM);
        let mut wait = libc::timespec {
            tv_sec: 5,
            tv_nsec: 0,
        };
        while libc::nanosleep(&raw const wait, &raw mut wait) < 0
            && *libc::__errno_location() == libc::EINTR
        {}
        libc::kill(0, libc::SIGKILL);
        libc::_exit(0);
    }
}

pub fn run(cwd: &OsString, program: &OsString, args: &[OsString]) -> ExitCode {
    // Only a dedicated session leader with the launcher's two control sockets may signal its group.
    if unsafe { libc::getsid(0) != libc::getpid() } || !socket(3) || !socket(4) {
        return ExitCode::from(125);
    }
    let mut gate = unsafe { std::fs::File::from_raw_fd(4) };
    let mut ready = [0; 6];
    if gate.read_exact(&mut ready).is_err() || &ready != b"ready\n" {
        return ExitCode::FAILURE;
    }
    drop(gate);
    match unsafe { libc::fork() } {
        -1 => return ExitCode::FAILURE,
        0 => watch(),
        _ => unsafe {
            libc::close(3);
        },
    }
    // Match the shell's physical cd and its exported PWD/OLDPWD.
    let old = std::env::var_os("PWD")
        .filter(|p| {
            Path::new(p).is_absolute()
                && std::fs::metadata(p)
                    .ok()
                    .zip(std::fs::metadata(".").ok())
                    .is_some_and(|(a, b)| a.dev() == b.dev() && a.ino() == b.ino())
        })
        .or_else(|| std::env::current_dir().ok().map(|p| p.into_os_string()));
    if let Err(err) = std::env::set_current_dir(cwd) {
        eprintln!("cd: {err}");
        return ExitCode::from(125);
    }
    let mut cmd = Command::new(program);
    if let Some(old) = old {
        cmd.env("OLDPWD", old);
    }
    if let Ok(current) = std::env::current_dir() {
        cmd.env("PWD", current);
    }
    let err = cmd.args(args).exec();
    eprintln!("{}: {err}", Path::new(program).display());
    ExitCode::from(if err.kind() == io::ErrorKind::NotFound {
        127
    } else {
        126
    })
}
