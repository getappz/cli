use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{io, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub(super) const COMMAND_TIMEOUT_MS: u64 = 80_000;
pub(super) const COMMAND_TIMEOUT: Duration = Duration::from_millis(COMMAND_TIMEOUT_MS);
const SOCKET_IDLE: Duration = Duration::from_secs(5);
const REQUEST_BYTES: usize = 1024;
const RESPONSE_BYTES: usize = 64 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Request {
    pub(super) version: u8,
    pub(super) instance_id: String,
    pub(super) environment_id: String,
    pub(super) profile_key: String,
}

impl Request {
    fn valid(&self) -> bool {
        let mut instance = self.instance_id.bytes();
        self.version == 1
            && self.instance_id.len() <= 64
            && instance.next().is_some_and(|c| c.is_ascii_alphabetic())
            && instance.all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
            && !self.environment_id.trim().is_empty()
            && self.profile_key.len() == 64
            && self
                .profile_key
                .bytes()
                .all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Response {
    token: String,
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "Invalid managed token frame")
}

async fn read_frame<T: DeserializeOwned>(
    stream: &mut (impl AsyncRead + Unpin),
    limit: usize,
) -> io::Result<T> {
    let mut frame = Vec::new();
    let mut buffer = [0; 1024];
    loop {
        let count = stream.read(&mut buffer).await?;
        if count == 0 || frame.len() + count > limit {
            return Err(invalid());
        }
        if let Some(end) = buffer[..count].iter().position(|&b| b == b'\n') {
            if end + 1 != count {
                return Err(invalid());
            }
            frame.extend_from_slice(&buffer[..end]);
            return serde_json::from_slice(&frame).map_err(|_| invalid());
        }
        frame.extend_from_slice(&buffer[..count]);
    }
}

async fn write_frame(
    stream: &mut (impl AsyncWrite + Unpin),
    message: impl Serialize,
    limit: usize,
) -> io::Result<()> {
    let mut frame = serde_json::to_vec(&message).map_err(|_| invalid())?;
    if frame.len() >= limit {
        return Err(invalid());
    }
    frame.push(b'\n');
    stream.write_all(&frame).await
}

pub(super) async fn request(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<Request> {
    let request: Request =
        tokio::time::timeout(SOCKET_IDLE, read_frame(stream, REQUEST_BYTES)).await??;
    request.valid().then_some(request).ok_or_else(invalid)
}

pub(super) async fn respond(
    stream: &mut (impl AsyncWrite + Unpin),
    token: String,
) -> io::Result<()> {
    tokio::time::timeout(
        SOCKET_IDLE,
        write_frame(stream, Response { token }, RESPONSE_BYTES),
    )
    .await?
}

pub(super) async fn token(endpoint: &str, request: Request) -> io::Result<String> {
    tokio::time::timeout(COMMAND_TIMEOUT, async {
        if !request.valid() {
            return Err(invalid());
        }
        let mut stream = connect(endpoint).await?;
        write_frame(&mut stream, request, REQUEST_BYTES).await?;
        let response: Response = read_frame(&mut stream, RESPONSE_BYTES).await?;
        (!response.token.is_empty())
            .then_some(response.token)
            .ok_or_else(invalid)
    })
    .await?
}

#[cfg(test)]
#[tokio::test]
async fn provider_managed_codex_rejects_oversize_and_trailing_request_bytes() {
    for frame in [vec![b'x'; REQUEST_BYTES + 1], b"{}\n{}\n".to_vec()] {
        let (mut client, mut server) = tokio::io::duplex(REQUEST_BYTES + 1);
        client.write_all(&frame).await.unwrap();
        assert_eq!(
            request(&mut server).await.err().unwrap().kind(),
            io::ErrorKind::InvalidData,
        );
    }
}

#[cfg(unix)]
use tokio::net::UnixStream as Client;
#[cfg(unix)]
pub(super) use unix::Listener;

#[cfg(unix)]
async fn connect(endpoint: &str) -> io::Result<Client> {
    Client::connect(endpoint).await
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{MetadataExt, PermissionsExt},
        path::{Path, PathBuf},
    };
    use tokio::net::UnixListener;

    type Stream = tokio::net::UnixStream;

    pub(crate) struct Listener {
        listener: UnixListener,
        directory: PathBuf,
        identity: (u64, u64),
    }

    impl Listener {
        pub(crate) fn bind() -> io::Result<Self> {
            Self::bind_in(&std::env::temp_dir()).or_else(|_| Self::bind_in(Path::new("/tmp")))
        }

        fn bind_in(parent: &Path) -> io::Result<Self> {
            let parent = fs::canonicalize(parent)?;
            let meta = fs::symlink_metadata(&parent)?;
            let uid = unsafe { libc::geteuid() };
            let private = meta.mode() & 0o022 == 0;
            if !meta.is_dir()
                || !(meta.uid() == uid && private
                    || meta.uid() == 0 && (private || meta.mode() & 0o1000 != 0))
            {
                return Err(io::Error::other("Untrusted IPC parent"));
            }
            let directory = tempfile::Builder::new()
                .prefix("t3-token-")
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir_in(parent)?;
            let endpoint = directory.path().join("s");
            let meta = fs::symlink_metadata(directory.path())?;
            if !meta.is_dir()
                || meta.uid() != uid
                || meta.mode() & 0o777 != 0o700
                || endpoint.as_os_str().as_encoded_bytes().len() > 100
            {
                return Err(io::Error::other("Invalid IPC directory"));
            }
            let listener = UnixListener::bind(&endpoint)?;
            fs::set_permissions(&endpoint, fs::Permissions::from_mode(0o600))?;
            Ok(Self {
                listener,
                directory: directory.keep(),
                identity: (meta.dev(), meta.ino()),
            })
        }

        pub(crate) fn endpoint(&self) -> String {
            self.directory.join("s").to_string_lossy().into_owned()
        }

        pub(crate) async fn accept(&mut self) -> io::Result<Stream> {
            self.listener.accept().await.map(|(stream, _)| stream)
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            if fs::symlink_metadata(&self.directory)
                .is_ok_and(|meta| meta.is_dir() && (meta.dev(), meta.ino()) == self.identity)
            {
                let _ = fs::remove_file(self.directory.join("s"));
                let _ = fs::remove_dir(&self.directory);
            }
        }
    }
}

#[cfg(windows)]
pub(super) use windows::Listener;
#[cfg(windows)]
use windows::connect;

#[cfg(windows)]
mod windows {
    use super::*;
    use std::{os::windows::ffi::OsStrExt, ptr};
    use tokio::net::windows::named_pipe::{
        ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
    };
    use windows_sys::Win32::{
        Foundation::{ERROR_PIPE_BUSY, LocalFree},
        Security::{
            Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW,
            SECURITY_ATTRIBUTES,
        },
    };

    const PREFIX: &str = r"\\.\pipe\";
    type Stream = NamedPipeServer;

    pub(super) async fn connect(endpoint: &str) -> io::Result<NamedPipeClient> {
        if !endpoint.starts_with(PREFIX) {
            return Err(invalid());
        }
        loop {
            match ClientOptions::new().open(endpoint) {
                Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                result => return result,
            }
        }
    }

    pub(crate) struct Listener {
        endpoint: String,
        pending: NamedPipeServer,
    }

    impl Listener {
        pub(crate) fn bind() -> io::Result<Self> {
            let endpoint = format!("{PREFIX}t3-token-{}", uuid::Uuid::new_v4());
            let pending = server(&endpoint, true)?;
            Ok(Self { endpoint, pending })
        }

        pub(crate) fn endpoint(&self) -> String {
            self.endpoint.clone()
        }

        pub(crate) async fn accept(&mut self) -> io::Result<Stream> {
            self.pending.connect().await?;
            // Publish the next instance before handing this one to the reader.
            let next = server(&self.endpoint, false)?;
            Ok(std::mem::replace(&mut self.pending, next))
        }
    }

    fn server(endpoint: &str, first: bool) -> io::Result<NamedPipeServer> {
        // Grant access to the pipe owner only. The endpoint itself is never a credential.
        let sddl: Vec<_> = std::ffi::OsStr::new("D:P(A;;GA;;;OW)")
            .encode_wide()
            .chain([0])
            .collect();
        let mut descriptor = ptr::null_mut();
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                1,
                &mut descriptor,
                ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let pipe = unsafe {
            ServerOptions::new()
                .first_pipe_instance(first)
                .reject_remote_clients(true)
                .create_with_security_attributes_raw(
                    endpoint,
                    (&mut attributes as *mut SECURITY_ATTRIBUTES).cast(),
                )
        };
        unsafe { LocalFree(descriptor) };
        pipe
    }
}
