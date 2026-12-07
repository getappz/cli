use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    net::TcpListener,
    sync::{Mutex, OnceLock},
    time::Duration,
};
use tauri::{AppHandle, Manager, Webview};
use tokio::{net::TcpStream, sync::oneshot};
use tokio_tungstenite::{
    accept_hdr_async_with_config,
    tungstenite::{
        Message,
        handshake::server::{ErrorResponse, Request, Response},
        http::StatusCode,
        protocol::WebSocketConfig,
    },
};

const GATE_PREFIX: &str = "/*t3-chromiumoxide:";
const GATE_SUFFIX: &str = "*/0";
const TIMEOUT: Duration = Duration::from_secs(10);
type Lease = (Webview, Release);

#[derive(Default)]
pub struct Gates {
    pending: Mutex<HashMap<String, oneshot::Sender<Lease>>>,
    port: OnceLock<u16>,
}

pub fn start(app: AppHandle) -> std::io::Result<u16> {
    if let Some(port) = app.state::<Gates>().port.get() {
        return Ok(*port);
    }
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let port = listener.local_addr()?.port();
    listener.set_nonblocking(true)?;
    let _ = app.state::<Gates>().port.set(port);
    tauri::async_runtime::spawn(async move {
        let Ok(listener) = tokio::net::TcpListener::from_std(listener) else {
            return;
        };
        while let Ok((stream, _)) = listener.accept().await {
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                let _ = connection(app, stream).await;
            });
        }
    });
    Ok(port)
}

pub fn try_gate(
    app: &AppHandle,
    tab: &str,
    webview: &Webview,
    request: &Value,
    release: impl FnOnce(&AppHandle, &str) + Send + 'static,
) -> bool {
    let Some(gate) = request["params"]["expression"]
        .as_str()
        .and_then(|s| s.strip_prefix(GATE_PREFIX))
        .and_then(|s| s.strip_suffix(GATE_SUFFIX))
    else {
        return false;
    };
    let Some(sender) = app.state::<Gates>().pending.lock().unwrap().remove(gate) else {
        return false;
    };
    let tab = tab.to_owned();
    let app = app.clone();
    let release = Release(Some(Box::new(move || release(&app, &tab))));
    let _ = sender.send((webview.clone(), release));
    true
}

async fn connection(
    app: AppHandle,
    stream: TcpStream,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    stream.set_nodelay(true)?;
    let mut registered = None;
    let handshake = tokio::time::timeout(
        Duration::from_secs(2),
        accept_hdr_async_with_config(
            stream,
            |request: &Request, reply: Response| {
                let id = request.uri().path().trim_start_matches('/');
                let refuse = || -> ErrorResponse {
                    Response::builder()
                        .status(StatusCode::FORBIDDEN)
                        .body(None)
                        .unwrap()
                };
                if request.headers().contains_key("origin")
                    || id.len() != 32
                    || !id.bytes().all(|c| c.is_ascii_hexdigit())
                {
                    return Err(refuse());
                }
                let state = app.state::<Gates>();
                let mut pending = state.pending.lock().unwrap();
                if pending.len() >= 32 || pending.contains_key(id) {
                    return Err(refuse());
                }
                let (send, receive) = oneshot::channel();
                pending.insert(id.to_owned(), send);
                registered = Some((id.to_owned(), receive));
                Ok(reply)
            },
            Some(
                WebSocketConfig::default()
                    .max_message_size(Some(128 * 1024))
                    .max_frame_size(Some(128 * 1024)),
            ),
        ),
    )
    .await;
    let Some((id, receive)) = registered else {
        return Ok(());
    };
    let mut cleanup = Registration { app, id };
    let mut socket = handshake??;
    let (webview, _release) = tokio::select! {
        lease = tokio::time::timeout(TIMEOUT, receive) => lease??,
        _ = socket.next() => return Ok(()),
    };
    cleanup.id.clear();
    socket
        .send(Message::Text(
            json!({"method":"T3.previewReady","params":{}})
                .to_string()
                .into(),
        ))
        .await?;

    tokio::time::timeout(TIMEOUT, async {
        let mut world = None;
        while let Some(Ok(Message::Text(data))) = socket.next().await {
            let request: Value = serde_json::from_str(&data)?;
            let id = request["id"].as_u64().ok_or("Missing CDP request id")?;
            let creates_world = request["method"] == "Page.createIsolatedWorld";
            let response = if allowed(&request, world) {
                let (send, receive) = oneshot::channel();
                let send = Mutex::new(Some(send));
                crate::preview_relay::dispatch_command(webview.clone(), request, move |value| {
                    if let Some(send) = send.lock().unwrap().take() {
                        let _ = send.send(value);
                    }
                });
                receive.await?
            } else {
                json!({"id": id, "error": {"code": -32602, "message": "Unsupported native Preview command"}})
            };
            if creates_world {
                world = response["result"]["executionContextId"].as_i64();
            }
            socket.send(Message::Text(response.to_string().into())).await?;
        }
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    }).await??;
    Ok(())
}

struct Registration {
    app: AppHandle,
    id: String,
}
impl Drop for Registration {
    fn drop(&mut self) {
        if !self.id.is_empty() {
            self.app
                .state::<Gates>()
                .pending
                .lock()
                .unwrap()
                .remove(&self.id);
        }
    }
}

struct Release(Option<Box<dyn FnOnce() + Send>>);
impl Drop for Release {
    fn drop(&mut self) {
        if let Some(finish) = self.0.take() {
            finish();
        }
    }
}

fn allowed(request: &Value, world: Option<i64>) -> bool {
    if request.get("sessionId").is_some() {
        return false;
    }
    match request["method"].as_str() {
        Some("Page.navigate") => request["params"].as_object().is_some_and(|params| {
            params.len() == 1
                && params
                    .get("url")
                    .and_then(Value::as_str)
                    .and_then(|url| tauri::Url::parse(url).ok())
                    .is_some_and(|url| matches!(url.scheme(), "http" | "https"))
        }),
        Some("Runtime.evaluate") => request["params"].as_object().is_some_and(|params| {
            params.len() == 3
                && params.get("returnByValue") == Some(&Value::Bool(true))
                && world
                    .is_some_and(|id| params.get("contextId").and_then(Value::as_i64) == Some(id))
                && params.get("expression").and_then(Value::as_str).is_some()
        }),
        Some("Page.createIsolatedWorld") => request["params"].as_object().is_some_and(|params| {
            params.len() == 2
                && params.get("frameId").and_then(Value::as_str).is_some()
                && params.get("worldName").and_then(Value::as_str) == Some("t3-native-preview")
        }),
        Some(
            "Page.getFrameTree"
            | "DOM.getDocument"
            | "Accessibility.getFullAXTree"
            | "Page.captureScreenshot"
            | "Input.dispatchMouseEvent",
        ) => true,
        _ => false,
    }
}
