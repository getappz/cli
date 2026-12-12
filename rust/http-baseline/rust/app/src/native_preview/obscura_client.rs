use super::*;
use axum::http::header;
use futures_util::{FutureExt, SinkExt};
use std::{
    io,
    path::PathBuf,
    process::{Command as Process, ExitStatus, Stdio},
};
use tokio::net::TcpStream;
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Message as Frame, client::IntoClientRequest},
};

pub(crate) fn configured_executable() -> Option<PathBuf> {
    if std::env::var("T3_TAURI_PREVIEW_BACKEND").as_deref() == Ok("playwright") {
        return None;
    }
    find_executable(
        std::env::var_os("T3_OBSCURA_EXE")
            .as_deref()
            .map(std::path::Path::new),
        std::env::var_os("LOCALAPPDATA")
            .as_deref()
            .map(std::path::Path::new),
        std::env::var_os("PATH").as_deref(),
    )
}

pub(crate) fn executable_name() -> &'static str {
    if cfg!(windows) {
        "obscura.exe"
    } else {
        "obscura"
    }
}

pub(crate) fn find_executable(
    override_path: Option<&std::path::Path>,
    local_app_data: Option<&std::path::Path>,
    path: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    let valid = |path: &std::path::Path| path.is_absolute() && path.is_file();
    if let Some(executable) = override_path {
        return valid(executable).then(|| executable.to_path_buf());
    }
    local_app_data
        .map(|dir| dir.join("T3 Code/tools/obscura").join(executable_name()))
        .into_iter()
        .chain(
            path.into_iter()
                .flat_map(std::env::split_paths)
                .map(|dir| dir.join(executable_name())),
        )
        .find(|candidate| valid(candidate))
}

pub(crate) struct Client {
    _child: Box<dyn FnMut() -> io::Result<Option<ExitStatus>> + Send>,
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    session: Option<String>,
    sequence: u64,
    dialog: Value,
}

impl Client {
    #[cfg(test)]
    pub(crate) async fn test_connection(endpoint: String) -> Result<Self> {
        let (socket, _) = connect_async(endpoint).await?;
        Ok(Self {
            _child: Box::new(|| Ok(None)),
            socket,
            session: None,
            sequence: 0,
            dialog: Value::Null,
        })
    }

    pub(crate) async fn start<F>(
        executable: &std::path::Path,
        spawn: impl FnOnce(Process) -> io::Result<F>,
    ) -> Result<Self>
    where
        F: FnMut() -> io::Result<Option<ExitStatus>> + Send + 'static,
    {
        let ready = tempfile::tempdir()?;
        let path = ready.path().join("ready.json");
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let mut child = Process::new(executable);
        child
            .args([
                "serve",
                "--host",
                "127.0.0.1",
                "--port",
                "0",
                "--ready-file",
            ])
            .arg(&path)
            .env("OBSCURA_CDP_TOKEN", &token)
            .env_remove("T3_STANDALONE_PREVIEW_SECRET")
            .env_remove("OBSCURA_ALLOW_PRIVATE_NETWORK")
            .env_remove("OBSCURA_ALLOW_FILE_ACCESS")
            .env("OBSCURA_NAV_TIMEOUT_MS", "8000")
            .env("OBSCURA_CDP_COMMAND_TIMEOUT_MS", "10000")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if std::env::var("T3_OBSCURA_ALLOW_PRIVATE_NETWORK").as_deref() == Ok("1") {
            child.arg("--allow-private-network");
        }
        let mut child = spawn(child)?;
        let port = loop {
            if let Ok(bytes) = tokio::fs::read(&path).await {
                if let Ok(ready) = serde_json::from_slice::<Value>(&bytes) {
                    break ready["port"]
                        .as_u64()
                        .and_then(|port| u16::try_from(port).ok())
                        .filter(|port| *port != 0)
                        .ok_or("Missing Obscura CDP port")?;
                }
            }
            if child()?.is_some() {
                return Err("Obscura exited during startup.".into());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let mut handshake =
            format!("ws://127.0.0.1:{port}/devtools/browser").into_client_request()?;
        handshake
            .headers_mut()
            .insert(header::AUTHORIZATION, format!("Bearer {token}").parse()?);
        let (socket, _) = connect_async(handshake).await?;
        let mut client = Self {
            _child: Box::new(child),
            socket,
            session: None,
            sequence: 0,
            dialog: Value::Null,
        };
        let target = client
            .command("Target.createTarget", json!({"url":"about:blank"}))
            .await?;
        let session = client
            .command(
                "Target.attachToTarget",
                json!({"targetId":target["targetId"],"flatten":true}),
            )
            .await?;
        client.session = Some(
            session["sessionId"]
                .as_str()
                .ok_or("Missing Obscura CDP session")?
                .to_owned(),
        );
        Ok(client)
    }

    async fn command(&mut self, method: &str, params: Value) -> Result<Value> {
        let resolving_dialog = method == "Page.handleJavaScriptDialog";
        if !resolving_dialog && !self.dialog().is_null() {
            return Err(DIALOG_PENDING.into());
        }
        self.sequence += 1;
        let id = self.sequence;
        let mut request = json!({"id":id,"method":method,"params":params});
        if let Some(session) = &self.session {
            request["sessionId"] = json!(session);
        }
        self.socket
            .send(Frame::Text(request.to_string().into()))
            .await?;
        while let Some(frame) = self.socket.next().await {
            if let Frame::Text(text) = frame? {
                let reply: Value = serde_json::from_str(&text)?;
                // A modal can suspend the command that opened it. Release the tab for a reply.
                if self.record_event(&reply) && !resolving_dialog {
                    return Err(DIALOG_PENDING.into());
                }
                if reply["id"] == id {
                    if let Some(error) = reply["error"]["message"].as_str() {
                        return Err(error.to_owned().into());
                    }
                    return Ok(reply["result"].clone());
                }
            }
        }
        Err("The Obscura connection closed.".into())
    }

    fn record_event(&mut self, reply: &Value) -> bool {
        if reply["sessionId"].as_str() != self.session.as_deref() {
            return false;
        }
        update_dialog(
            &mut self.dialog,
            reply["method"].as_str().unwrap_or_default(),
            &reply["params"],
        )
    }

    pub(crate) fn dialog(&mut self) -> &mut Value {
        while let Some(Some(Ok(frame))) = self.socket.next().now_or_never() {
            if let Frame::Text(text) = frame {
                if let Ok(reply) = serde_json::from_str(&text) {
                    self.record_event(&reply);
                }
            }
        }
        &mut self.dialog
    }

    pub(crate) async fn execute<T: Command>(&mut self, command: T) -> Result<T::Response> {
        let result = self
            .command(
                command.identifier().as_ref(),
                serde_json::to_value(command)?,
            )
            .await?;
        Ok(T::response_from_value(result)?)
    }

    pub(crate) async fn snapshot(
        &mut self,
        save: bool,
        artifacts: &std::path::Path,
    ) -> Result<Value> {
        let url = self
            .execute(GetFrameTreeParams::default())
            .await?
            .frame_tree
            .frame
            .url;
        if !safe_url(&json!(url)) {
            return Err("Obscura left the supported HTTP(S) document.".into());
        }
        let title = self
            .execute(
                EvaluateParams::builder()
                    .expression("document.title")
                    .return_by_value(true)
                    .build()?,
            )
            .await?
            .result
            .value
            .unwrap_or(Value::Null);
        let tree = self.execute(GetFullAxTreeParams::default()).await?;
        let mut access = String::new();
        let mut visible = String::new();
        for node in tree.nodes.into_iter().filter(|node| !node.ignored) {
            let Some(Value::String(role)) = node.role.and_then(|role| role.value) else {
                continue;
            };
            let name = node
                .name
                .and_then(|name| name.value)
                .and_then(|name| {
                    name.as_str()
                        .map(|s| s.chars().take(1_000).collect::<String>())
                })
                .unwrap_or_default();
            if role == "StaticText" && visible.len() < 20_000 && !name.is_empty() {
                visible.push_str(&name);
                visible.push('\n');
            }
            if access.len() < 20_000 {
                access.push_str(&format!("- {} {}\n", role, serde_json::to_string(&name)?));
            }
        }
        let captured = self
            .execute(
                CaptureScreenshotParams::builder()
                    .format(CaptureScreenshotFormat::Png)
                    .build(),
            )
            .await?;
        let png = STANDARD.decode(AsRef::<str>::as_ref(&captured.data))?;
        if png.len() < 24 || !png.starts_with(b"\x89PNG\r\n\x1a\n") {
            return Err("Invalid Obscura PNG capture.".into());
        }
        if save {
            tokio::fs::create_dir_all(artifacts).await?;
            let path = artifacts.join(format!("browser-screenshot-{}.png", Uuid::new_v4()));
            tokio::fs::write(&path, &png).await?;
            return Ok(json!({"url":url,"screenshotPath":path}));
        }
        let width = u32::from_be_bytes(png[16..20].try_into()?);
        let height = u32::from_be_bytes(png[20..24].try_into()?);
        Ok(
            json!({"url":url,"title":title,"loading":false,"visibleText":visible,"accessibilityTree":access,
            "consoleEntries":[],"networkEntries":[],"actionTimeline":[],
            "screenshot":{"mimeType":"image/png","width":width,"height":height}}),
        )
    }
}
