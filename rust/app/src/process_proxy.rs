use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    ffi::CString,
    fs::{File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{net::UnixStream, process::ExitStatusExt},
    },
    process::ExitStatus,
    sync::Mutex,
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Init {
    socket_path: String,
    token: String,
}
#[derive(Deserialize)]
struct Request {
    id: u32,
    command: String,
    args: Vec<String>,
    options: Options,
}
#[derive(Deserialize)]
struct Options {
    cwd: String,
    env: HashMap<String, String>,
    stdio: Vec<String>,
    #[serde(default)]
    detached: bool,
    shell: Option<Value>,
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn send(pipe: &Mutex<File>, value: Value) {
    let mut bytes = value.to_string().into_bytes();
    bytes.push(b'\n');
    let _ = pipe.lock().unwrap().write_all(&bytes);
}

fn signal_name(signal: i32) -> Option<&'static str> {
    macro_rules! names { ($($s:ident),+) => { match signal { $(libc::$s => Some(stringify!($s)),)+ _ => None } }; }
    names!(
        SIGHUP, SIGINT, SIGQUIT, SIGILL, SIGTRAP, SIGABRT, SIGBUS, SIGFPE, SIGKILL, SIGUSR1,
        SIGSEGV, SIGUSR2, SIGPIPE, SIGALRM, SIGTERM, SIGSTKFLT, SIGCHLD, SIGCONT, SIGSTOP, SIGTSTP,
        SIGTTIN, SIGTTOU, SIGURG, SIGXCPU, SIGXFSZ, SIGVTALRM, SIGPROF, SIGWINCH, SIGIO, SIGPWR,
        SIGSYS
    )
}

fn errno_name(code: i32) -> &'static str {
    macro_rules! names { ($($s:ident),+) => { match code { $(libc::$s => stringify!($s),)+ _ => "UNKNOWN" } }; }
    names!(
        ENOENT,
        EACCES,
        ENOTDIR,
        ENOEXEC,
        EAGAIN,
        ENOMEM,
        EMFILE,
        ENFILE,
        E2BIG,
        EINVAL,
        EPERM,
        ELOOP,
        ENAMETOOLONG,
        ETXTBSY,
        EIO,
        ECONNREFUSED,
        ECONNRESET,
        EPIPE,
        EBADF,
        ENOSPC
    )
}

fn wait(pid: i32) -> io::Result<ExitStatus> {
    let mut status = 0;
    loop {
        if unsafe { libc::waitpid(pid, &mut status, 0) } == pid {
            return Ok(ExitStatus::from_raw(status));
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

fn high_fd(fd: OwnedFd, lower_bound: i32) -> io::Result<OwnedFd> {
    if fd.as_raw_fd() >= lower_bound {
        return Ok(fd);
    }
    let copy = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, lower_bound) };
    if copy < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { OwnedFd::from_raw_fd(copy) })
    }
}

fn launch(socket: &str, token: &[u8; 16], request: &Request) -> io::Result<i32> {
    let options = &request.options;
    let shell = match options.shell.as_ref() {
        Some(Value::Bool(true)) => Some("/bin/sh"),
        Some(Value::String(shell)) => Some(shell.as_str()),
        _ => None,
    };
    let program = shell.unwrap_or(&request.command);
    let strings = if shell.is_some() {
        let instruction = std::iter::once(request.command.as_str())
            .chain(request.args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ");
        vec![
            CString::new(program)?,
            CString::new("-c")?,
            CString::new(instruction)?,
        ]
    } else {
        std::iter::once(&request.command)
            .chain(&request.args)
            .map(|s| CString::new(s.as_str()))
            .collect::<Result<Vec<_>, _>>()?
    };
    let env = options
        .env
        .iter()
        .map(|(k, v)| CString::new(format!("{k}={v}")))
        .collect::<Result<Vec<_>, _>>()?;
    let pointers = |list: &[CString]| {
        list.iter()
            .map(|s| s.as_ptr())
            .chain(std::iter::once(std::ptr::null()))
            .collect::<Vec<_>>()
    };
    let argv = pointers(&strings);
    let envp = pointers(&env);
    let cwd = CString::new(options.cwd.as_bytes())?;
    let paths = if program.contains('/') {
        vec![CString::new(program)?]
    } else {
        options
            .env
            .get("PATH")
            .map(String::as_str)
            .unwrap_or("/usr/bin:/bin")
            .split(':')
            .map(|dir| {
                CString::new(if dir.is_empty() {
                    program.to_owned()
                } else {
                    format!("{dir}/{program}")
                })
            })
            .collect::<Result<Vec<_>, _>>()?
    };
    let mut shell_argv = vec![c"/bin/sh".as_ptr(), std::ptr::null()];
    shell_argv.extend_from_slice(&argv[1..]);
    let min_fd =
        i32::try_from(options.stdio.len().max(3)).map_err(|_| invalid("Too many descriptors"))?;
    let mut descriptors = Vec::new();
    for (fd, mode) in options.stdio.iter().enumerate() {
        let socket_fd = match mode.as_str() {
            "pipe" => {
                let mut stream = UnixStream::connect(socket)?;
                let mut header = [0; 24];
                header[..16].copy_from_slice(token);
                header[16..20].copy_from_slice(&request.id.to_be_bytes());
                header[20..].copy_from_slice(&(fd as u32).to_be_bytes());
                stream.write_all(&header)?;
                Some(OwnedFd::from(stream))
            }
            "ignore" if fd < 3 => Some(OwnedFd::from(
                OpenOptions::new()
                    .read(fd == 0)
                    .write(fd != 0)
                    .open("/dev/null")?,
            )),
            "inherit" if fd < 3 => None,
            "ignore" | "inherit" => None,
            _ => return Err(invalid("Unsupported stdio mode")),
        };
        if let Some(socket) = socket_fd {
            descriptors.push((high_fd(socket, min_fd)?, fd as i32));
        } else if fd >= 3 && mode == "inherit" {
            return Err(invalid("Private launcher descriptors cannot be inherited"));
        }
    }
    // A child waiting in chdir must not inherit another spawn's exec-status socket.
    static SPAWNING: Mutex<()> = Mutex::new(());
    let _creating = SPAWNING.lock().unwrap();
    let (mut result, errors) = UnixStream::pair()?;
    let errors = high_fd(errors.into(), min_fd)?;
    let pid = unsafe { libc::fork() };
    if pid == -1 {
        return Err(io::Error::last_os_error());
    }
    if pid == 0 {
        // All strings, fd mappings and pointer arrays are built before fork. exec success closes the error socket.
        // The child uses only async-signal-safe syscalls and exits without running parent destructors.
        let errno = || unsafe { *libc::__errno_location() };
        let execute = || -> i32 {
            unsafe {
                for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGPIPE] {
                    libc::signal(signal, libc::SIG_DFL);
                }
                if options.detached && libc::setsid() == -1 {
                    return errno();
                }
                if libc::chdir(cwd.as_ptr()) == -1 {
                    return errno();
                }
                for (source, dst) in &descriptors {
                    if libc::dup2(source.as_raw_fd(), *dst) == -1 {
                        return errno();
                    }
                }
                let mut failure = libc::ENOENT;
                for path in &paths {
                    libc::execve(path.as_ptr(), argv.as_ptr(), envp.as_ptr());
                    match errno() {
                        libc::ENOEXEC => {
                            shell_argv[1] = path.as_ptr();
                            libc::execve(c"/bin/sh".as_ptr(), shell_argv.as_ptr(), envp.as_ptr());
                            return errno();
                        }
                        libc::ENOENT | libc::ENOTDIR => (),
                        libc::EACCES => failure = libc::EACCES,
                        other => return other,
                    }
                }
                failure
            }
        };
        let mut execute = execute;
        let code = execute();
        let bytes = code.to_ne_bytes();
        let mut sent = 0;
        while sent < bytes.len() {
            let n = unsafe {
                libc::write(
                    errors.as_raw_fd(),
                    bytes[sent..].as_ptr().cast(),
                    bytes.len() - sent,
                )
            };
            if n > 0 {
                sent += n as usize;
            } else if n == 0 || errno() != libc::EINTR {
                break;
            }
        }
        unsafe {
            libc::_exit(127);
        }
    }
    drop(errors);
    let mut reply = Vec::new();
    result.read_to_end(&mut reply)?;
    if reply.is_empty() {
        return Ok(pid);
    }
    let _ = wait(pid);
    let bytes = reply
        .try_into()
        .map_err(|_| invalid("Invalid exec result"))?;
    Err(io::Error::from_raw_os_error(i32::from_ne_bytes(bytes)))
}

pub fn run() -> io::Result<()> {
    let fd: i32 = std::env::var("NODE_CHANNEL_FD")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&n| n >= 3)
        .ok_or_else(|| invalid("Missing launcher IPC descriptor"))?;
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
        return Err(io::Error::last_os_error());
    }
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) } == -1 {
        return Err(io::Error::last_os_error());
    }
    // The helper owns the IPC descriptor supplied by the parent. Requests carry each child's environment.
    let file = unsafe { File::from_raw_fd(fd) };
    let mut reader = BufReader::new(file.try_clone()?);
    let writer = Mutex::new(file);
    let mut init = String::new();
    reader.read_line(&mut init)?;
    let init: Init =
        serde_json::from_str(&init).map_err(|_| invalid("Invalid launcher initialization"))?;
    let mut token = [0; 16];
    if init.token.len() != 32 || !init.token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid("Invalid startup token"));
    }
    for (i, byte) in token.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&init.token[2 * i..2 * i + 2], 16).unwrap();
    }
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGTERM, libc::SIG_IGN);
    }
    send(&writer, json!({"_tag":"Ready"}));
    std::thread::scope(|scope| -> io::Result<()> {
        for line in reader.lines() {
            let request: Request =
                serde_json::from_str(&line?).map_err(|_| invalid("Invalid launcher request"))?;
            let (writer, path, token) = (&writer, &init.socket_path, &token);
            let id = request.id;
            let started = std::thread::Builder::new().spawn_scoped(scope, move || {
                if let Some((key,_)) = request.options.env.iter().find(|(key,value)| key.contains('\0') || value.contains('\0')) {
                    send(writer,json!({"_tag":"Error","id":id,"error":{"code":"ERR_INVALID_ARG_VALUE","message":format!("Environment variable {key:?} may not contain a null byte")}}));
                    return;
                }
                match launch(path, token, &request) {
                    Ok(pid) => {
                        send(writer, json!({"_tag":"Spawned","id":id,"pid":pid}));
                        if let Ok(status) = wait(pid) {
                            send(writer,json!({"_tag":"Exit","id":id,"code":status.code(),"signal":status.signal().and_then(signal_name)}));
                        }
                    },
                    Err(error) => {
                        let errno = error.raw_os_error().unwrap_or(libc::EINVAL);
                        let code = errno_name(errno);
                        let syscall = format!("spawn {}",request.command);
                        send(writer,json!({"_tag":"Error","id":id,"error":{"message":format!("{syscall} {code}"),"code":code,"errno":-errno,"syscall":syscall,"path":request.command}}));
                    }
                }
            });
            if let Err(error) = started {
                let errno = error.raw_os_error().unwrap_or(libc::EAGAIN);
                send(
                    writer,
                    json!({"_tag":"Error","id":id,"error":{"code":errno_name(errno),"errno":-errno,"message":"Could not start a launcher thread"}}),
                );
            }
        }
        Ok(())
    })
}
