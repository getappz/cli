use super::*;
use chromiumoxide::cdp::js_protocol::runtime::EvaluateParams;
use futures_util::SinkExt;
use std::{collections::HashMap, process::Stdio, sync::Arc, time::Instant};
use tokio::{
    net::TcpStream,
    process::{Child, Command as Process},
    sync::{Mutex, OwnedSemaphorePermit, Semaphore},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Message as Frame, client::IntoClientRequest},
};

#[derive(Clone)]
pub(super) struct Backend {
    executable: PathBuf,
    slots: Arc<Semaphore>,
    tabs: Arc<Mutex<HashMap<String, Arc<Mutex<Tab>>>>>,
}

struct Tab {
    connection: Option<(Cdp, OwnedSemaphorePermit)>,
    used: Instant,
    url: String,
    title: String,
}

impl Backend {
    pub(super) fn configured() -> Option<Self> {
        if std::env::var("T3_TAURI_PREVIEW_BACKEND").as_deref() == Ok("playwright") {
            return None;
        }
        let executable = find_executable(
            std::env::var_os("T3_OBSCURA_EXE")
                .as_deref()
                .map(std::path::Path::new),
            std::env::var_os("LOCALAPPDATA")
                .as_deref()
                .map(std::path::Path::new),
            std::env::var_os("PATH").as_deref(),
        )?;
        Some(Self {
            executable,
            slots: Arc::new(Semaphore::new(8)),
            tabs: Default::default(),
        })
    }

    pub(super) async fn route(
        &self,
        state: &NativePreview,
        parts: &axum::http::request::Parts,
        msg: &Value,
    ) -> Option<Response> {
        if msg["jsonrpc"] != "2.0" || msg["method"] != "tools/call" || msg.get("id").is_none() {
            return None;
        }
        let name = msg["params"]["name"].as_str()?;
        let args = &msg["params"]["arguments"];
        if name == "preview_open" {
            let url = headless_open_url(args)?;
            let mut setup = msg.clone();
            setup["params"]["arguments"].as_object_mut()?.remove("url");
            let mut opened = match node_call(state, parts, setup).await {
                Ok(value) => value,
                Err(response) => return Some(response),
            };
            let status = &mut opened["result"]["structuredContent"];
            let Some(tab_id) = status["tabId"].as_str().map(str::to_owned) else {
                return Some(Json(opened).into_response());
            };
            if status["control"]["ownedByCaller"] != true {
                return Some(tool_error(
                    &msg["id"],
                    "Obscura requires an agent-owned Preview tab.",
                ));
            }
            let mut cleanup = Some((
                state.clone(),
                parts.clone(),
                call(msg, "t3_preview_close", json!({"tabId":tab_id})),
            ));
            struct CloseOnDrop<'a>(
                &'a mut Option<(NativePreview, axum::http::request::Parts, Value)>,
            );
            impl Drop for CloseOnDrop<'_> {
                fn drop(&mut self) {
                    if let Some((state, parts, close)) = self.0.take() {
                        tokio::spawn(async move {
                            let _ = tokio::time::timeout(BUDGET, node_call(&state, &parts, close))
                                .await;
                        });
                    }
                }
            }
            let cleanup = CloseOnDrop(&mut cleanup);
            let limit = || {
                Some(tool_error(
                    &msg["id"],
                    "Close a headless Preview tab before opening another.",
                ))
            };
            let Ok(permit) = self.slots.clone().try_acquire_owned() else {
                return limit();
            };
            if self.tabs.lock().await.len() >= 128 {
                return limit();
            }
            let setup = async {
                let client = Client::start(&self.executable).await?;
                let mut cdp = Cdp::Obscura(client);
                operate(
                    &mut cdp,
                    &Operation::Navigate {
                        url,
                        dom_ready: false,
                    },
                    &state.artifacts,
                )
                .await?;
                let (url, title) = current_page(&mut cdp).await?;
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(Tab {
                    connection: Some((cdp, permit)),
                    used: Instant::now(),
                    url,
                    title,
                })
            };
            let tab = match tokio::time::timeout(Duration::from_secs(20), setup).await {
                Ok(Ok(tab)) => tab,
                _ => {
                    return Some(tool_error(
                        &msg["id"],
                        "Could not start or navigate the Obscura browser.",
                    ));
                }
            };
            update_status(status, &tab_id, &tab);
            let tab = Arc::new(Mutex::new(tab));
            let weak = Arc::downgrade(&tab);
            tokio::spawn(async move {
                let idle = Duration::from_secs(900);
                let mut remaining = idle;
                loop {
                    tokio::time::sleep(remaining).await;
                    let Some(tab) = weak.upgrade() else {
                        break;
                    };
                    let mut tab = tab.lock().await;
                    remaining = idle.saturating_sub(tab.used.elapsed());
                    if remaining.is_zero() {
                        tab.connection.take();
                        break;
                    }
                }
            });
            self.tabs.lock().await.insert(tab_id, tab);
            cleanup.0.take();
            return Some(response(opened));
        }

        let id = args["tabId"].as_str()?;
        let tab = self.tabs.lock().await.get(id)?.clone();
        let mut tab = tab.lock().await;
        let mut status = match node_call(
            state,
            parts,
            call(msg, "preview_status", json!({"tabId":id})),
        )
        .await
        {
            Ok(value) => value,
            Err(response) => return Some(response),
        };
        let page = &mut status["result"]["structuredContent"];
        if page["tabId"] != id || page["control"]["ownedByCaller"] != true {
            return Some(tool_error(
                &msg["id"],
                "You do not own this headless Preview tab.",
            ));
        }
        if name == "preview_status" {
            if let Some((cdp, _)) = tab.connection.as_mut() {
                if let Ok(Ok((url, title))) =
                    tokio::time::timeout(Duration::from_secs(1), current_page(cdp)).await
                {
                    tab.url = url;
                    tab.title = title;
                }
            }
            update_status(page, id, &tab);
            return Some(response(status));
        }
        if name == "t3_preview_close" {
            let closed = node_call(state, parts, msg.clone()).await;
            return Some(match closed {
                Ok(closed) => {
                    if closed.get("error").is_none() && closed["result"]["isError"] != true {
                        drop(tab);
                        self.tabs.lock().await.remove(id);
                    }
                    Json(closed).into_response()
                }
                Err(response) => response,
            });
        }
        let Some(operation) = operation(msg) else {
            return Some(tool_error(
                &msg["id"],
                "This operation is unavailable on Obscura headless tabs.",
            ));
        };
        if !matches!(operation, Operation::Snapshot { .. }) {
            match node_call(
                state,
                parts,
                call(
                    msg,
                    "preview_evaluate",
                    json!({"tabId":id,"expression":"0"}),
                ),
            )
            .await
            {
                Ok(reply)
                    if reply["result"]["structuredContent"]["value"] == 0
                        && reply["result"]["isError"] != true => {}
                Ok(reply) => return Some(Json(reply).into_response()),
                Err(response) => return Some(response),
            }
        }
        tab.used = Instant::now();
        let Some((cdp, _)) = tab.connection.as_mut() else {
            return Some(tool_error(
                &msg["id"],
                "This Obscura tab expired. Close it and open a new headless Preview.",
            ));
        };
        let result =
            match tokio::time::timeout(BUDGET, operate(cdp, &operation, &state.artifacts)).await {
                Ok(Ok(Some(result))) => result,
                Ok(Err(error)) => return Some(tool_error(&msg["id"], &error.to_string())),
                _ => {
                    return Some(tool_error(
                        &msg["id"],
                        "Obscura Preview operation did not complete.",
                    ));
                }
            };
        if matches!(operation, Operation::Navigate { .. }) {
            match tokio::time::timeout(Duration::from_secs(1), current_page(cdp)).await {
                Ok(Ok((url, title))) => {
                    tab.url = url;
                    tab.title = title;
                }
                _ => {
                    return Some(tool_error(
                        &msg["id"],
                        "Unable to read Obscura navigation status.",
                    ));
                }
            }
            update_status(page, id, &tab);
            return Some(response(status));
        }
        Some(response(json!({"jsonrpc":"2.0","id":msg["id"],"result":{
            "isError":false,"structuredContent":result,"content":[{"type":"text","text":result.to_string()}]
        }})))
    }
}

fn executable_name() -> &'static str {
    if cfg!(windows) {
        "obscura.exe"
    } else {
        "obscura"
    }
}

fn find_executable(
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

fn headless_open_url(args: &Value) -> Option<&str> {
    let url = args["url"].as_str()?;
    (args["open"] == false
        && args["reuseExistingTab"] == false
        && safe_url(&args["url"])
        && url.trim() == url
        && url.len() <= 2048
        && args
            .as_object()?
            .keys()
            .all(|key| matches!(key.as_str(), "url" | "open" | "reuseExistingTab")))
    .then_some(url)
}

fn call(msg: &Value, name: &str, arguments: Value) -> Value {
    json!({"jsonrpc":"2.0","id":msg["id"],"method":"tools/call","params":{"name":name,"arguments":arguments}})
}

fn update_status(page: &mut Value, id: &str, state: &Tab) {
    page["url"] = json!(state.url);
    page["title"] = json!(state.title);
    page["loading"] = json!(false);
    if let Some(tabs) = page["tabs"].as_array_mut() {
        for tab in tabs.iter_mut().filter(|tab| tab["tabId"] == id) {
            tab["url"] = json!(state.url);
        }
    }
}

fn response(mut message: Value) -> Response {
    let result = &mut message["result"];
    if let Some(data) = result.get("structuredContent") {
        result["content"] = json!([{"type":"text","text":data.to_string()}]);
    }
    let mut response = Json(message).into_response();
    response.headers_mut().insert(
        "x-t3-preview-backend",
        axum::http::HeaderValue::from_static("obscura"),
    );
    response
}

async fn current_page(cdp: &mut Cdp) -> Result<(String, String)> {
    let url = execute(cdp, GetFrameTreeParams::default())
        .await?
        .frame_tree
        .frame
        .url;
    if !safe_url(&json!(url)) {
        return Err("Obscura left the supported HTTP(S) document.".into());
    }
    let title = evaluate(cdp, "document.title").await?;
    Ok((
        url,
        title
            .as_str()
            .unwrap_or_default()
            .chars()
            .take(2048)
            .collect(),
    ))
}

pub(super) struct Client {
    _child: Child,
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    session: Option<String>,
    sequence: u64,
}

impl Client {
    async fn start(executable: &std::path::Path) -> Result<Self> {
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
            .env_remove("OBSCURA_ALLOW_PRIVATE_NETWORK")
            .env_remove("OBSCURA_ALLOW_FILE_ACCESS")
            .env("OBSCURA_NAV_TIMEOUT_MS", "8000")
            .env("OBSCURA_CDP_COMMAND_TIMEOUT_MS", "10000")
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if std::env::var("T3_OBSCURA_ALLOW_PRIVATE_NETWORK").as_deref() == Ok("1") {
            child.arg("--allow-private-network");
        }
        #[cfg(windows)]
        child.creation_flags(0x08000000);
        let mut child = child.spawn()?;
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
            if child.try_wait()?.is_some() {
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
            _child: child,
            socket,
            session: None,
            sequence: 0,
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

    pub(super) async fn execute<T: Command>(&mut self, command: T) -> Result<T::Response> {
        let result = self
            .command(
                command.identifier().as_ref(),
                serde_json::to_value(command)?,
            )
            .await?;
        Ok(T::response_from_value(result)?)
    }

    pub(super) async fn snapshot(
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_native_install_and_accepts_an_explicit_override() {
        let root = tempfile::tempdir().unwrap();
        let bundled = root
            .path()
            .join("T3 Code/tools/obscura")
            .join(executable_name());
        let override_path = root.path().join("custom.exe");
        std::fs::create_dir_all(bundled.parent().unwrap()).unwrap();
        std::fs::write(&bundled, "").unwrap();
        std::fs::write(&override_path, "").unwrap();
        assert_eq!(
            find_executable(None, Some(root.path()), None),
            Some(bundled)
        );
        assert_eq!(
            find_executable(Some(&override_path), Some(root.path()), None),
            Some(override_path)
        );
        assert_eq!(
            find_executable(
                Some(std::path::Path::new("relative.exe")),
                Some(root.path()),
                None
            ),
            None
        );
        assert_eq!(find_executable(None, None, None), None);
    }

    #[test]
    fn only_explicit_new_headless_http_tabs_use_obscura() {
        let args = json!({"url":"https://example.test/","open":false,"reuseExistingTab":false});
        assert_eq!(headless_open_url(&args), Some("https://example.test/"));
        for (key, value) in [
            ("open", json!(true)),
            ("reuseExistingTab", json!(true)),
            ("url", json!("file:///tmp/test")),
            ("tabId", json!("existing")),
        ] {
            let mut rejected = args.clone();
            rejected[key] = value;
            assert_eq!(headless_open_url(&rejected), None);
        }
    }
}
