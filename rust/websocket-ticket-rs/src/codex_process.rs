use napi::bindgen_prelude::Buffer;
use napi_derive::napi;
use std::collections::HashMap;
use std::io;
use std::process::Stdio;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
#[cfg(target_os = "linux")]
#[path = "codex_process/linux_table.rs"]
mod linux_table;
#[cfg(windows)]
#[path = "codex_process/windows.rs"]
mod platform;
#[cfg(unix)]
#[path = "codex_process/unix.rs"]
mod platform;

fn error(e: io::Error) -> napi::Error {
    napi::Error::from_reason(e.to_string())
}
#[napi]
pub struct NativeCodexProcess {
    pid: u32,
    tree: platform::Tree,
    stdin: Mutex<Option<ChildStdin>>,
    stdout: Mutex<ChildStdout>,
    stderr: Mutex<ChildStderr>,
    #[cfg(unix)]
    claude_pipes: Option<platform::ClaudePipes>,
}

async fn read<R: AsyncRead + Unpin>(pipe: &Mutex<R>) -> napi::Result<Buffer> {
    let mut buf = vec![0; 64 * 1024];
    let n = pipe.lock().await.read(&mut buf).await.map_err(error)?;
    buf.truncate(n);
    Ok(buf.into())
}

#[cfg(unix)]
#[napi]
impl NativeCodexProcess {
    #[napi]
    pub fn release_claude_gate(&self) -> napi::Result<()> {
        self.claude_pipes
            .as_ref()
            .ok_or_else(|| napi::Error::from_reason("Missing Claude launch gate"))?
            .release()
            .map_err(error)
    }
    #[napi]
    pub fn signal_leader(&self, signal: i32) -> napi::Result<bool> {
        self.tree.signal_leader(signal).map_err(error)
    }
}

#[napi]
impl NativeCodexProcess {
    #[napi(getter)]
    pub fn pid(&self) -> u32 {
        self.pid
    }
    #[napi]
    pub async fn read_stdout(&self) -> napi::Result<Buffer> {
        read(&self.stdout).await
    }
    #[napi]
    pub async fn read_stderr(&self) -> napi::Result<Buffer> {
        read(&self.stderr).await
    }
    #[napi]
    pub async fn write_stdin(&self, bytes: Buffer) -> napi::Result<()> {
        self.stdin
            .lock()
            .await
            .as_mut()
            .ok_or_else(|| napi::Error::from_reason("Provider stdin is closed"))?
            .write_all(&bytes)
            .await
            .map_err(error)
    }
    #[napi]
    pub async fn close_stdin(&self) {
        self.stdin.lock().await.take();
    }
    #[napi]
    pub async fn wait(&self) -> napi::Result<i32> {
        self.tree.wait().await
    }
    #[napi]
    pub async fn stop(&self) -> napi::Result<()> {
        self.tree.stop(2_000).await
    }
    #[napi]
    pub async fn stop_with_grace(&self, milliseconds: u32) -> napi::Result<()> {
        self.tree.stop(milliseconds).await
    }
}

#[napi]
pub async fn spawn_codex_process(
    program: String,
    args: Vec<String>,
    env: HashMap<String, String>,
    cwd: Option<String>,
) -> napi::Result<NativeCodexProcess> {
    #[cfg(windows)]
    if !std::path::Path::new(&program).is_absolute()
        || !std::path::Path::new(&program)
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
    {
        return Err(napi::Error::from_reason(
            "Expected an absolute Windows executable",
        ));
    }
    let mut command = Command::new(program);
    command.args(args);
    launch(command, env, cwd)
}

#[cfg(windows)]
#[napi]
pub async fn spawn_claude_windows_process(
    program: String,
    args: Vec<String>,
    env: HashMap<String, String>,
    cwd: Option<String>,
) -> napi::Result<NativeCodexProcess> {
    spawn_codex_process(program, args, env, cwd).await
}

#[cfg(unix)]
#[napi]
pub async fn spawn_claude_unix_process(
    args: Vec<String>,
    env: HashMap<String, String>,
) -> napi::Result<NativeCodexProcess> {
    gated_launch("/bin/sh", args, env)
}

#[cfg(target_os = "linux")]
#[napi]
pub async fn spawn_claude_watched_process(
    watchdog: String,
    args: Vec<String>,
    env: HashMap<String, String>,
) -> napi::Result<NativeCodexProcess> {
    if !std::path::Path::new(&watchdog).is_absolute() {
        return Err(napi::Error::from_reason("Claude watchdog must be an absolute executable"));
    }
    gated_launch(&watchdog, args, env)
}

#[cfg(unix)]
fn gated_launch(launcher: &str, args: Vec<String>, env: HashMap<String, String>) -> napi::Result<NativeCodexProcess> {
    let mut command = Command::new(launcher);
    command.args(args);
    let pipes = platform::ClaudePipes::attach(&mut command).map_err(error)?;
    let mut child = launch(command, env, None)?;
    child.claude_pipes = Some(pipes);
    Ok(child)
}

#[cfg(windows)]
#[napi]
pub async fn spawn_codex_windows_shim(
    comspec: String,
    escaped: String,
    env: HashMap<String, String>,
    cwd: Option<String>,
) -> napi::Result<NativeCodexProcess> {
    use std::os::windows::process::CommandExt;
    let path = std::path::Path::new(&comspec);
    if !path.is_absolute()
        || !path
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("cmd.exe"))
    {
        return Err(napi::Error::from_reason(
            "Expected an absolute cmd.exe path",
        ));
    }
    // The resolver already escaped the entire shim invocation. Node uses
    // windowsVerbatimArguments for cmd.exe; normal CRT argv quoting would alter it.
    let mut command = Command::new(path);
    command
        .as_std_mut()
        .raw_arg(format!("/d /s /c \"{escaped}\""));
    launch(command, env, cwd)
}

fn launch(
    mut command: Command,
    env: HashMap<String, String>,
    cwd: Option<String>,
) -> napi::Result<NativeCodexProcess> {
    command
        .env_clear()
        .envs(env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    let mut child = platform::spawn(command)?;
    let pid = child.id().unwrap();
    let stdin = Mutex::new(child.stdin.take());
    let stdout = Mutex::new(child.stdout.take().unwrap());
    let stderr = Mutex::new(child.stderr.take().unwrap());
    let tree = platform::own(child)?;
    Ok(NativeCodexProcess {
        pid,
        tree,
        stdin,
        stdout,
        stderr,
        #[cfg(unix)]
        claude_pipes: None,
    })
}
