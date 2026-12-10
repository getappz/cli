use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    env,
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

const UNREACHABLE: &str = "Could not reach the Appz Studio desktop app. Start or update the desktop app on this machine, then run `t3 app` again. A running Appz Studio server is not enough.";
const SSH: &str =
    "`t3 app` only controls a desktop app on the same machine. It cannot run over SSH.";

fn absolute(raw: &Path) -> io::Result<PathBuf> {
    let home = env::home_dir().unwrap_or_default();
    let value = raw.to_string_lossy();
    let path = if value == "~" {
        home
    } else if let Some(relative) = value
        .strip_prefix("~/")
        .or_else(|| value.strip_prefix("~\\"))
    {
        home.join(relative)
    } else {
        raw.to_owned()
    };
    let mut normalized = PathBuf::new();
    for component in env::current_dir()?.join(path).components() {
        match component {
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other),
        }
    }
    Ok(normalized)
}

fn address(state: &Path) -> PathBuf {
    let digest = Sha256::digest(state.to_string_lossy().as_bytes());
    let hash: String = digest[..12].iter().map(|b| format!("{b:02x}")).collect();
    #[cfg(windows)]
    {
        PathBuf::from(format!(r"\\.\pipe\t3code-app-{hash}"))
    }
    #[cfg(unix)]
    {
        let base = format!("t3code-{}", unsafe { libc::getuid() });
        let filename = format!("{hash}.sock");
        let addr = env::temp_dir().join(&base).join(&filename);
        let limit = if cfg!(target_os = "linux") { 107 } else { 103 };
        if addr.as_os_str().as_encoded_bytes().len() > limit {
            Path::new("/tmp").join(base).join(filename)
        } else {
            addr
        }
    }
}

enum Failure {
    Missing,
    Other,
}
fn connection_error(e: io::Error) -> Failure {
    if matches!(
        e.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    ) {
        Failure::Missing
    } else {
        Failure::Other
    }
}
#[cfg(unix)]
async fn connect(path: &Path) -> Result<tokio::net::UnixStream, Failure> {
    use std::os::unix::fs::MetadataExt;
    let dir = std::fs::symlink_metadata(path.parent().unwrap()).map_err(|_| Failure::Other)?;
    if !dir.is_dir() || dir.uid() != unsafe { libc::getuid() } || dir.mode() & 0o077 != 0 {
        return Err(Failure::Other);
    }
    tokio::net::UnixStream::connect(path)
        .await
        .map_err(connection_error)
}
#[cfg(windows)]
async fn connect(path: &Path) -> Result<tokio::net::windows::named_pipe::NamedPipeClient, Failure> {
    loop {
        match tokio::net::windows::named_pipe::ClientOptions::new().open(path) {
            Ok(pipe) => return Ok(pipe),
            Err(error) if error.raw_os_error() == Some(231) => {
                tokio::time::sleep(Duration::from_millis(10)).await
            }
            Err(error) => return Err(connection_error(error)),
        }
    }
}

async fn exchange(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    request: &Value,
) -> Result<Option<String>, Failure> {
    let mut stream = BufReader::new(stream);
    let mut bytes = request.to_string().into_bytes();
    bytes.push(b'\n');
    stream
        .get_mut()
        .write_all(&bytes)
        .await
        .map_err(|_| Failure::Other)?;
    let mut response = Vec::new();
    stream
        .take(65537)
        .read_until(b'\n', &mut response)
        .await
        .map_err(|_| Failure::Other)?;
    if response.len() > 65536 || response.last() != Some(&b'\n') {
        return Err(Failure::Other);
    }
    let r: Value = serde_json::from_slice(&response).map_err(|_| Failure::Other)?;
    let text = |field: &str| {
        r[field]
            .as_str()
            .filter(|s| !s.is_empty() && s.trim() == *s)
    };
    if r["version"] != 1 || r["requestId"] != request["requestId"] {
        return Err(Failure::Other);
    }
    match r["ok"].as_bool() {
        Some(true) if text("projectId").is_some() && text("threadId").is_some() => Ok(None),
        Some(false) if text("message").is_some() => match text("code") {
            Some(
                code @ ("invalid-request"
                | "renderer-unavailable"
                | "environment-unavailable"
                | "platform-mismatch"
                | "project-create-failed"
                | "thread-open-failed"
                | "request-timeout"
                | "internal-error"),
            ) => Ok(Some(code.into())),
            _ => Err(Failure::Other),
        },
        _ => Err(Failure::Other),
    }
}

async fn activate(base: &Path, dev: bool, workspace: &Path) -> Result<(), String> {
    let platform = if cfg!(windows) {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    };
    let request = json!({"version":1,"type":"open-workspace","requestId":uuid::Uuid::new_v4().to_string(),"workspaceRoot":workspace,"platform":platform});
    for subdir in if dev {
        &["userdata", "dev"][..]
    } else {
        &["userdata"][..]
    } {
        let path = address(&base.join(subdir));
        let result = tokio::time::timeout(Duration::from_secs(17), async {
            exchange(connect(&path).await?, &request).await
        })
        .await;
        match result {
            Ok(Ok(None)) => return Ok(()),
            Ok(Ok(Some(code))) => {
                return Err(format!(
                    "Appz Studio could not open {} ({code}).",
                    workspace.display()
                ));
            }
            Ok(Err(Failure::Missing)) => continue,
            _ => break,
        }
    }
    Err(UNREACHABLE.into())
}

pub fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    let (command, args) = args.split_first()?;
    if command != "app" {
        return None;
    }
    let mut args = args.iter();
    let mut base = None;
    let mut workspace = None;
    let mut flags = true;
    while let Some(arg) = args.next() {
        if flags && arg == "--" {
            flags = false;
            continue;
        }
        if flags && arg == "--base-dir" {
            base = Some(args.next()?.clone());
            continue;
        }
        if flags && let Some(value) = arg.to_str()?.strip_prefix("--base-dir=") {
            base = Some(value.into());
            continue;
        }
        if (flags && arg.to_string_lossy().starts_with('-'))
            || workspace.replace(arg.clone()).is_some()
        {
            return None;
        }
    }
    let result: Result<PathBuf, String> = (|| {
        if env::var_os("SSH_CONNECTION").is_some() || env::var_os("SSH_TTY").is_some() {
            return Err(SSH.into());
        }
        let fallback = base.is_none()
            && env::var("T3CODE_HOME")
                .unwrap_or_default()
                .trim()
                .is_empty();
        let base = base
            .or_else(|| env::var_os("T3CODE_HOME"))
            .unwrap_or_default();
        let text = base.to_string_lossy();
        let base = if text.trim().is_empty() {
            PathBuf::from("~/.appz")
        } else {
            PathBuf::from(text.trim())
        };
        let base = absolute(&base).map_err(|e| e.to_string())?;
        let path =
            absolute(Path::new(&workspace.unwrap_or_default())).map_err(|e| e.to_string())?;
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?
            .block_on(activate(&base, fallback, &path))?;
        Ok(path)
    })();
    Some(match result {
        Ok(path) => {
            println!("Opened {} in Appz Studio.", path.display());
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    })
}
