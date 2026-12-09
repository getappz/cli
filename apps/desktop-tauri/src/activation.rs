use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io,
    path::Path,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tauri::{AppHandle, Emitter};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::oneshot,
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const READ_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_REQUEST_BYTES: usize = 64 * 1024;

#[derive(Clone)]
pub struct Activation {
    inner: Arc<Inner>,
}

struct Inner {
    app: OnceLock<AppHandle>,
    pending: Mutex<HashMap<String, (Value, oneshot::Sender<Value>)>>,
    ready: AtomicBool,
}

impl Activation {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                app: OnceLock::new(),
                pending: Mutex::new(HashMap::new()),
                ready: AtomicBool::new(false),
            }),
        }
    }

    pub fn attach(&self, app: AppHandle) {
        let _ = self.inner.app.set(app);
    }

    pub fn start(&self, home: &Path) {
        if std::env::var_os("T3CODE_TAURI_NO_ACTIVATION").is_some() {
            return;
        }
        let activation = self.clone();
        let home = home.to_path_buf();
        std::thread::spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(_) => return,
            };
            runtime.block_on(async move {
                for address in addresses(&home) {
                    let activation = activation.clone();
                    tokio::spawn(async move {
                        listen(address, activation).await;
                    });
                }
                std::future::pending::<()>().await;
            });
        });
    }

    fn emit_request(&self, request: &Value) {
        if let Some(app) = self.inner.app.get() {
            let _ = app.emit("desktop://app-activation-request", request);
        }
    }

    fn failure(request_id: &str, code: &str, message: &str) -> Value {
        json!({
            "version": 1,
            "requestId": request_id,
            "ok": false,
            "code": code,
            "message": message,
        })
    }
}

fn addresses(home: &Path) -> Vec<String> {
    let mut result = Vec::new();
    for subdir in ["userdata", "dev"] {
        let state = home.join(subdir);
        let digest = Sha256::digest(state.to_string_lossy().as_bytes());
        let hash: String = digest[..12]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        #[cfg(windows)]
        {
            result.push(format!(r"\\.\pipe\t3code-app-{hash}"));
        }
        #[cfg(unix)]
        {
            let uid = unsafe { libc::getuid() };
            let directory = std::env::temp_dir().join(format!("t3code-{uid}"));
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::create_dir_all(&directory);
            let _ = std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700));
            result.push(
                directory
                    .join(format!("{hash}.sock"))
                    .to_string_lossy()
                    .into_owned(),
            );
        }
    }
    result
}

fn request_id(value: &Value) -> String {
    value
        .get("requestId")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .unwrap_or("invalid-request")
        .to_owned()
}

fn valid_request(value: &Value) -> bool {
    let Some(version) = value.get("version").and_then(Value::as_i64) else {
        return false;
    };
    let Some(id) = value.get("requestId").and_then(Value::as_str) else {
        return false;
    };
    let Some(root) = value.get("workspaceRoot").and_then(Value::as_str) else {
        return false;
    };
    let Some(kind) = value.get("type").and_then(Value::as_str) else {
        return false;
    };
    let Some(platform) = value.get("platform").and_then(Value::as_str) else {
        return false;
    };
    version == 1
        && !id.trim().is_empty()
        && id.trim() == id
        && !root.trim().is_empty()
        && root.trim() == root
        && kind == "open-workspace"
        && matches!(platform, "darwin" | "linux" | "win32")
}

async fn respond<S>(stream: &mut S, response: &Value)
where
    S: AsyncWrite + Unpin,
{
    let mut bytes = response.to_string().into_bytes();
    bytes.push(b'\n');
    let _ = stream.write_all(&bytes).await;
    let _ = stream.flush().await;
}

async fn handle<S>(mut stream: S, activation: Activation)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut buffer = Vec::new();
    let read = tokio::time::timeout(READ_TIMEOUT, async {
        let mut chunk = [0u8; 4096];
        loop {
            let size = stream.read(&mut chunk).await?;
            if size == 0 {
                return Ok::<(), io::Error>(());
            }
            buffer.extend_from_slice(&chunk[..size]);
            if buffer.contains(&b'\n') || buffer.len() > MAX_REQUEST_BYTES {
                return Ok(());
            }
        }
    })
    .await;
    if !matches!(read, Ok(Ok(()))) {
        return;
    }
    if buffer.len() > MAX_REQUEST_BYTES + 1 || buffer.last() != Some(&b'\n') {
        respond(
            &mut stream,
            &Activation::failure(
                "invalid-request",
                "invalid-request",
                "The desktop app request is too large or incomplete.",
            ),
        )
        .await;
        return;
    }
    let Ok(request) = serde_json::from_slice::<Value>(&buffer[..buffer.len() - 1]) else {
        respond(
            &mut stream,
            &Activation::failure(
                "invalid-request",
                "invalid-request",
                "The desktop app request is not valid JSON.",
            ),
        )
        .await;
        return;
    };
    if !valid_request(&request) {
        let id = request_id(&request);
        respond(
            &mut stream,
            &Activation::failure(
                &id,
                "invalid-request",
                "The desktop app request is invalid.",
            ),
        )
        .await;
        return;
    }

    let id = request_id(&request);
    let (sender, receiver) = oneshot::channel();
    let duplicate = {
        let mut pending = activation
            .inner
            .pending
            .lock()
            .expect("activation pending lock");
        if pending.contains_key(&id) {
            true
        } else {
            pending.insert(id.clone(), (request.clone(), sender));
            false
        }
    };
    if duplicate {
        respond(
            &mut stream,
            &Activation::failure(&id, "invalid-request", "The request id is already in use."),
        )
        .await;
        return;
    }

    activation.emit_request(&request);

    let response = match tokio::time::timeout(REQUEST_TIMEOUT, receiver).await {
        Ok(Ok(response)) => response,
        Ok(Err(_)) => Activation::failure(
            &id,
            "renderer-unavailable",
            "The Appz Studio window closed before it opened the project.",
        ),
        Err(_) => {
            activation
                .inner
                .pending
                .lock()
                .expect("activation pending lock")
                .remove(&id);
            Activation::failure(
                &id,
                "request-timeout",
                "The desktop app did not finish opening the project in time.",
            )
        }
    };
    respond(&mut stream, &response).await;
}

#[cfg(unix)]
async fn listen(path: String, activation: Activation) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    let listener = match tokio::net::UnixListener::bind(&path) {
        Ok(listener) => listener,
        Err(_) => return,
    };
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let activation = activation.clone();
                tokio::spawn(handle(stream, activation));
            }
            Err(_) => break,
        }
    }
}

#[cfg(windows)]
async fn listen(path: String, activation: Activation) {
    use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
    let make = |first: bool| {
        let mut options = ServerOptions::new();
        options.first_pipe_instance(first);
        options.create(&path)
    };
    let mut server: NamedPipeServer = match make(true) {
        Ok(server) => server,
        Err(_) => return,
    };
    loop {
        if server.connect().await.is_err() {
            return;
        }
        let activation = activation.clone();
        tokio::spawn(handle(server, activation));
        server = match make(false) {
            Ok(next) => next,
            Err(_) => return,
        };
    }
}

#[tauri::command]
pub fn activation_set_ready(ready: bool, activation: tauri::State<'_, Activation>) {
    activation.inner.ready.store(ready, Ordering::SeqCst);
    if !ready {
        activation
            .inner
            .pending
            .lock()
            .expect("activation pending lock")
            .clear();
        return;
    }
    let pending = activation
        .inner
        .pending
        .lock()
        .expect("activation pending lock")
        .values()
        .map(|(request, _)| request.clone())
        .collect::<Vec<_>>();
    for request in pending {
        activation.emit_request(&request);
    }
}

#[tauri::command]
pub fn activation_complete(response: Value, activation: tauri::State<'_, Activation>) -> bool {
    let id = request_id(&response);
    let sender = activation
        .inner
        .pending
        .lock()
        .expect("activation pending lock")
        .remove(&id)
        .map(|(_, sender)| sender);
    match sender {
        Some(sender) => sender.send(response).is_ok(),
        None => false,
    }
}

#[tauri::command]
pub fn activation_status(activation: tauri::State<'_, Activation>) -> Value {
    json!({
        "ready": activation.inner.ready.load(Ordering::SeqCst),
        "pending": activation.inner.pending.lock().expect("activation pending lock").len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> Value {
        json!({
            "version": 1,
            "requestId": "request-1",
            "type": "open-workspace",
            "workspaceRoot": "D:/workspace/project",
            "platform": "win32",
        })
    }

    #[test]
    fn accepts_the_electron_request_shape() {
        assert!(valid_request(&request()));
    }

    #[test]
    fn rejects_broken_requests() {
        for (field, value) in [
            ("version", json!(2)),
            ("type", json!("other")),
            ("platform", json!("freebsd")),
            ("requestId", json!("  ")),
            ("workspaceRoot", json!("")),
        ] {
            let mut candidate = request();
            candidate[field] = value;
            assert!(!valid_request(&candidate), "accepted bad {field}");
        }
        assert!(!valid_request(&json!({"requestId": "r"})));
    }

    #[test]
    fn failure_uses_the_contract_shape() {
        let failure = Activation::failure("r", "request-timeout", "too slow");
        assert_eq!(failure["version"], 1);
        assert_eq!(failure["requestId"], "r");
        assert_eq!(failure["ok"], false);
        assert_eq!(failure["code"], "request-timeout");
        assert_eq!(failure["message"], "too slow");
    }

    #[test]
    fn request_id_falls_back_for_invalid_input() {
        assert_eq!(request_id(&request()), "request-1");
        assert_eq!(request_id(&json!({"requestId": " "})), "invalid-request");
        assert_eq!(request_id(&Value::Null), "invalid-request");
    }

    #[test]
    fn addresses_match_the_rust_cli_client() {
        let home = Path::new("C:/Users/test/.t3");
        let found = addresses(home);
        assert_eq!(found.len(), 2);
        for (index, subdir) in ["userdata", "dev"].iter().enumerate() {
            let digest = Sha256::digest(home.join(subdir).to_string_lossy().as_bytes());
            let hash: String = digest[..12]
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            assert!(
                found[index].contains(&hash),
                "address {} missing hash {}",
                found[index],
                hash
            );
        }
        #[cfg(windows)]
        for address in &found {
            assert!(address.starts_with(r"\\.\pipe\t3code-app-"));
        }
    }
}
