use super::Result;
use serde_json::{Value, json};
use std::{
    fs, io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
#[cfg(unix)]
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const MAX_FRAME: usize = 64 * 1024;
pub(super) const CONTEXT: &str = "T3_SERVICE_LAUNCHER_CONTEXT";
pub(super) use crate::ownership::NODE_OWNER_ATTEMPT as OWNER_ATTEMPT;

pub(super) fn candidate(base: &Path, version: &str) -> io::Result<Option<PathBuf>> {
    let runtime = base.join("runtime/versions").join(version);
    let executable = runtime.join(if cfg!(windows) {
        "appz-code.exe"
    } else {
        "appz-code"
    });
    let marker = runtime.join(".install-complete");
    for path in [&executable, &marker] {
        match fs::metadata(path) {
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
    }
    let contents = match fs::read_to_string(marker) {
        Ok(contents) => contents,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::InvalidData
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    // Match JavaScript trim for the staged runtime's UTF-8 sentinel.
    Ok(
        (contents.trim_matches(|c: char| c == '\u{feff}' || (c != '\u{85}' && c.is_whitespace()))
            == version)
            .then_some(executable),
    )
}

pub(super) fn trial_candidate(base: &Path, version: &str) -> io::Result<Option<PathBuf>> {
    let Some(candidate) = candidate(base, version)? else {
        return Ok(None);
    };
    // The bundled native companion marks the Node release layout with the ownership hook.
    let companion = candidate.with_file_name(if cfg!(windows) {
        "t3-native.exe"
    } else {
        "t3-native"
    });
    match fs::metadata(companion) {
        Ok(metadata) if metadata.is_file() => Ok(Some(candidate)),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) struct Channel {
    #[cfg(unix)]
    pipe: BufReader<tokio::net::UnixStream>,
    #[cfg(windows)]
    pipe: tokio::net::windows::named_pipe::NamedPipeServer,
    #[cfg(windows)]
    buffered: Vec<u8>,
}

impl Channel {
    pub(super) async fn attach(
        command: &mut Command,
        base: &Path,
        version: &str,
        trial_id: Option<&str>,
    ) -> Result<Self> {
        let path = base.join("runtime/service-state.json");
        let state: Value =
            serde_json::from_slice(&fs::read(path).map_err(|error| error.to_string())?)
                .map_err(|error| error.to_string())?;
        // Protocol 3 has the same IPC messages and is accepted by older staged runtimes.
        let mut context = json!({"protocol": 3, "childVersion": version});
        let update = state.get("update");
        if let Some(id) = trial_id {
            if !update.is_some_and(|update| {
                update["status"] == "pending"
                    && update["id"] == id
                    && update["targetVersion"] == version
            }) {
                return Err("The Node trial no longer matches the pending selection".into());
            }
        } else if state["activeVersion"] != version
            || update.is_some_and(|update| update["status"] == "pending")
        {
            return Err("The Node runtime no longer matches the active selection".into());
        }
        if let Some(update) = update {
            context["update"] = update.clone();
        }
        let (pipe, child) = Self::pair().await.map_err(|error| error.to_string())?;
        command
            .stdin(child)
            .env("NODE_CHANNEL_FD", "0")
            .env("NODE_CHANNEL_SERIALIZATION_MODE", "json")
            .env(CONTEXT, context.to_string());
        Ok(pipe)
    }

    #[cfg(unix)]
    async fn pair() -> io::Result<(Self, Stdio)> {
        let (parent, child) = std::os::unix::net::UnixStream::pair()?;
        parent.set_nonblocking(true)?;
        let pipe = BufReader::new(tokio::net::UnixStream::from_std(parent)?);
        let child: std::os::fd::OwnedFd = child.into();
        Ok((Self { pipe }, child.into()))
    }

    #[cfg(windows)]
    async fn pair() -> io::Result<(Self, Stdio)> {
        use std::os::windows::io::{FromRawHandle, OwnedHandle};
        use tokio::net::windows::named_pipe::ServerOptions;
        use windows_sys::Win32::{
            Foundation::{GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE},
            Storage::FileSystem::{CreateFileW, FILE_FLAG_OVERLAPPED, OPEN_EXISTING},
        };
        let name = format!(r"\\.\pipe\t3-node-ipc-{}", uuid::Uuid::new_v4());
        let pipe = ServerOptions::new()
            .first_pipe_instance(true)
            .max_instances(1)
            .reject_remote_clients(true)
            .create(&name)?;
        let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
        // Leave the child handle unregistered so libuv can attach it to its own I/O loop.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let child = unsafe { OwnedHandle::from_raw_handle(handle) };
        pipe.connect().await?;
        Ok((
            Self {
                pipe,
                buffered: Vec::new(),
            },
            child.into(),
        ))
    }

    pub(super) async fn send(&mut self, value: Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(&value).map_err(|error| error.to_string())?;
        bytes.push(b'\n');
        #[cfg(windows)]
        {
            // libuv wraps the JSON stream in 16-byte data frames on Windows.
            let mut header = [0; 16];
            header[0] = 1;
            header[8..12].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
            self.pipe
                .write_all(&header)
                .await
                .map_err(|error| error.to_string())?;
        }
        #[cfg(unix)]
        let pipe = self.pipe.get_mut();
        #[cfg(windows)]
        let pipe = &mut self.pipe;
        pipe.write_all(&bytes)
            .await
            .map_err(|error| error.to_string())
    }

    pub(super) async fn receive(&mut self) -> Result<Value> {
        #[cfg(unix)]
        let bytes = {
            let mut bytes = Vec::new();
            (&mut self.pipe)
                .take((MAX_FRAME + 1) as u64)
                .read_until(b'\n', &mut bytes)
                .await
                .map_err(|error| error.to_string())?;
            bytes
        };
        #[cfg(windows)]
        let bytes = loop {
            if let Some(end) = self.buffered.iter().position(|&byte| byte == b'\n') {
                break self.buffered.drain(..=end).collect::<Vec<_>>();
            }
            let mut header = [0u8; 16];
            self.pipe
                .read_exact(&mut header)
                .await
                .map_err(|error| error.to_string())?;
            let length = u32::from_le_bytes(header[8..12].try_into().unwrap()) as usize;
            if header[..4] != [1, 0, 0, 0]
                || header[12..] != [0; 4]
                || length == 0
                || length > MAX_FRAME - self.buffered.len()
            {
                return Err("Invalid Node IPC data frame".into());
            }
            let start = self.buffered.len();
            self.buffered.resize(start + length, 0);
            self.pipe
                .read_exact(&mut self.buffered[start..])
                .await
                .map_err(|error| error.to_string())?;
        };
        if bytes.len() > MAX_FRAME || bytes.last() != Some(&b'\n') {
            return Err("Node IPC ended or sent an incomplete message".into());
        }
        serde_json::from_slice(&bytes).map_err(|error| error.to_string())
    }
}
