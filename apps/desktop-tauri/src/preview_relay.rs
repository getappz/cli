use serde_json::{Value, json};
use std::{collections::HashSet, net::TcpListener, sync::Mutex, time::Duration};
use tauri::{AppHandle, Manager, Webview};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener as AsyncListener,
    sync::mpsc,
};
use webview2_com::{
    CallDevToolsProtocolMethodCompletedHandler, CoTaskMemPWSTR,
    DevToolsProtocolEventReceivedEventHandler,
    Microsoft::Web::WebView2::Win32::{
        ICoreWebView2_11, ICoreWebView2DevToolsProtocolEventReceivedEventArgs2,
    },
    take_pwstr,
};
use windows_core::{Interface, PWSTR};

#[derive(Default)]
pub struct RelayState(Mutex<Option<RelayConnection>>);

struct RelayConnection {
    output: mpsc::Sender<Value>,
    active: HashSet<String>,
}

fn event(app: &AppHandle, tab_id: &str, kind: &str) -> Option<Value> {
    let [environment, thread_id, _, server_tab_id]: [Value; 4] =
        serde_json::from_str(tab_id).ok()?;
    let desktop = app.state::<crate::DesktopState>();
    let server = desktop.server.lock().ok()?;
    if server.as_ref()?.environment_id.as_deref()? != environment.as_str()? {
        return None;
    }
    Some(json!({"type": kind, "threadId": thread_id.as_str()?, "tabId": server_tab_id.as_str()?}))
}

fn emit(app: &AppHandle, event: Value) {
    if let Ok(mut slot) = app.state::<RelayState>().0.lock() {
        if slot
            .as_ref()
            .is_some_and(|connection| connection.output.try_send(event).is_err())
        {
            slot.take();
        }
    }
}

pub fn lifecycle(app: &AppHandle, tab_id: &str, kind: &str, shown: Option<bool>) {
    if kind == "detached" {
        set_active(app, tab_id, false);
    }
    if let Some(mut message) = event(app, tab_id, kind) {
        if let Some(shown) = shown {
            message["shown"] = json!(shown);
        }
        emit(app, message);
    }
}

fn set_active(app: &AppHandle, tab_id: &str, active: bool) {
    if let Ok(mut slot) = app.state::<RelayState>().0.lock() {
        if let Some(connection) = slot.as_mut() {
            if active {
                connection.active.insert(tab_id.to_owned());
            } else {
                connection.active.remove(tab_id);
            }
        }
    }
}

fn cdp(app: &AppHandle, tab_id: &str, response: Value) {
    if !app.state::<RelayState>().0.lock().ok().is_some_and(|slot| {
        slot.as_ref()
            .is_some_and(|connection| connection.active.contains(tab_id))
    }) {
        return;
    }
    if let Some(mut message) = event(app, tab_id, "cdp") {
        message["message"] = json!(response.to_string());
        emit(app, message);
    }
}

pub fn start(app: AppHandle, secret: String) -> std::io::Result<u16> {
    start_relay(app, secret, false)
}

pub fn start_standalone(app: AppHandle, secret: String) -> std::io::Result<u16> {
    start_relay(app, secret, true)
}

fn start_relay(app: AppHandle, secret: String, standalone: bool) -> std::io::Result<u16> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let port = listener.local_addr()?.port();
    listener.set_nonblocking(true)?;
    tauri::async_runtime::spawn(async move {
        let _ = run(app, listener, secret, standalone).await;
    });
    Ok(port)
}

async fn run(
    app: AppHandle,
    listener: TcpListener,
    secret: String,
    standalone: bool,
) -> std::io::Result<()> {
    let listener = AsyncListener::from_std(listener)?;
    let reader = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let (stream, _) = listener.accept().await?;
            stream.set_nodelay(true)?;
            let mut reader = BufReader::new(stream);
            let mut key = String::new();
            let read = tokio::time::timeout(
                Duration::from_secs(2),
                (&mut reader).take(129).read_line(&mut key),
            )
            .await;
            if matches!(read, Ok(Ok(_))) && key.strip_suffix('\n') == Some(&secret) {
                return Ok::<_, std::io::Error>(reader);
            }
        }
    })
    .await??;
    if standalone {
        return run_standalone(app, reader).await;
    }
    let (send, mut receive) = mpsc::channel(128);
    let weak = send.downgrade();
    app.state::<RelayState>()
        .0
        .lock()
        .unwrap()
        .replace(RelayConnection {
            output: send,
            active: HashSet::new(),
        });
    let existing = app
        .state::<crate::preview::PreviewState>()
        .tabs
        .lock()
        .unwrap()
        .clone();
    for (id, tab) in existing {
        if tab.web_contents_id.is_some() {
            lifecycle(&app, &id, "attached", None);
            lifecycle(&app, &id, "shown", Some(tab.shown));
        }
    }
    let (reader, mut writer) = tokio::io::split(reader);
    let mut reader = BufReader::new(reader);
    let input = async {
        let mut line = String::new();
        loop {
            line.clear();
            match (&mut reader)
                .take(4 * 1024 * 1024)
                .read_line(&mut line)
                .await?
            {
                0 => return Ok(()),
                _ if line.ends_with('\n') => {
                    if let Ok(value) = serde_json::from_str::<Value>(&line) {
                        handle(&app, value);
                    }
                }
                _ => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "Preview relay frame too large",
                    ));
                }
            }
        }
    };
    let output = async {
        while let Some(event) = receive.recv().await {
            writer.write_all(format!("{event}\n").as_bytes()).await?;
        }
        Ok(())
    };
    let result = tokio::select! {
        result = input => result,
        result = output => result,
    };
    let state = app.state::<RelayState>();
    let mut slot = state.0.lock().unwrap();
    if slot.as_ref().is_some_and(|current| {
        weak.upgrade()
            .is_some_and(|send| current.output.same_channel(&send))
    }) {
        slot.take();
    }
    result
}

async fn run_standalone(
    app: AppHandle,
    mut stream: BufReader<tokio::net::TcpStream>,
) -> std::io::Result<()> {
    struct Windows(AppHandle, HashSet<String>);
    impl Drop for Windows {
        fn drop(&mut self) {
            for label in &self.1 {
                if let Some(window) = self.0.get_webview_window(label) {
                    let _ = window.destroy();
                }
            }
        }
    }
    let mut windows = Windows(app.clone(), HashSet::new());
    let mut line = String::new();
    while (&mut stream).take(4096).read_line(&mut line).await? > 0 {
        if !line.ends_with('\n') {
            break;
        }
        let ok = match serde_json::from_str::<Value>(&line) {
            Ok(request) => standalone_command(&app, &mut windows.1, &request).await,
            Err(_) => false,
        };
        stream
            .write_all(if ok { b"true\n" } else { b"false\n" })
            .await?;
        line.clear();
    }
    Ok(())
}

async fn standalone_command(
    app: &AppHandle,
    windows: &mut HashSet<String>,
    request: &Value,
) -> bool {
    let Some(id) = request["tabId"]
        .as_str()
        .filter(|id| id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
    else {
        return false;
    };
    let label = format!("native-preview-{id}");
    windows.retain(|label| app.get_webview_window(label).is_some());
    match request["type"].as_str() {
        Some("open") if windows.len() < 16 && !windows.contains(&label) => {
            let (send, receive) = tokio::sync::oneshot::channel();
            let handle = app.clone();
            let window_label = label.clone();
            if app
                .run_on_main_thread(move || {
                    let result = tauri::WebviewWindowBuilder::new(
                        &handle,
                        window_label,
                        tauri::WebviewUrl::External("about:blank".parse().unwrap()),
                    )
                    .title("Appz Studio Preview")
                    .inner_size(1000.0, 700.0)
                    .incognito(true)
                    .on_navigation(|url| {
                        matches!(url.scheme(), "http" | "https") || url.as_str() == "about:blank"
                    })
                    .on_new_window(|_, _| tauri::webview::NewWindowResponse::Deny)
                    .build();
                    if let Err(Ok(window)) = send.send(result) {
                        let _ = window.destroy();
                    }
                })
                .is_err()
                || !matches!(receive.await, Ok(Ok(_)))
            {
                return false;
            }
            windows.insert(label);
            true
        }
        Some("exists") => windows.contains(&label),
        Some("close") => {
            if windows.remove(&label)
                && let Some(window) = app.get_webview_window(&label)
            {
                let _ = window.destroy();
            }
            true
        }
        Some("gate") if windows.contains(&label) => {
            let Some(webview) = app.get_webview(&label) else {
                return false;
            };
            let Some(gate) = request["gate"].as_str().filter(|gate| {
                gate.len() == 32 && gate.bytes().all(|byte| byte.is_ascii_hexdigit())
            }) else {
                return false;
            };
            crate::native_preview::try_gate(
                app,
                &label,
                &webview,
                &json!({"params":{"expression":format!("/*t3-chromiumoxide:{gate}*/0")}}),
                |_, _| {},
            )
        }
        _ => false,
    }
}

fn handle(app: &AppHandle, command: Value) {
    let Some(thread) = command["threadId"].as_str() else {
        return;
    };
    let Some(tab) = command["tabId"].as_str() else {
        return;
    };
    let state = app.state::<crate::preview::PreviewState>();
    let Some((id, contents_id)) = state.tabs.lock().ok().and_then(|tabs| {
        tabs.iter().find_map(|(id, view)| {
            let key = event(app, id, "cdp")?;
            (key["threadId"] == thread && key["tabId"] == tab)
                .then(|| Some((id.clone(), view.web_contents_id?)))?
        })
    }) else {
        return;
    };
    let Some(webview) = app.get_webview(&format!("pv-{contents_id}")) else {
        return;
    };
    match command["type"].as_str() {
        Some("cdp") => {
            if let Some(message) = command["message"]
                .as_str()
                .and_then(|v| serde_json::from_str::<Value>(v).ok())
            {
                set_active(app, &id, true);
                dispatch(app.clone(), id, webview, message);
            }
        }
        Some("release") => {
            set_active(app, &id, false);
            dispatch(
                app.clone(),
                id,
                webview,
                json!({"id": 0, "method": "Page.stopScreencast"}),
            );
        }
        Some("viewerSize") => {
            if !state
                .tabs
                .lock()
                .unwrap()
                .get(&id)
                .is_some_and(|tab| tab.shown)
            {
                if let (Some(width), Some(height)) = (
                    command["size"]["width"].as_u64(),
                    command["size"]["height"].as_u64(),
                ) {
                    let _ = webview.set_size(tauri::LogicalSize::new(
                        width.clamp(1, 4096) as f64,
                        height.clamp(1, 4096) as f64,
                    ));
                }
            }
        }
        _ => {}
    }
}

fn dispatch(app: AppHandle, tab_id: String, webview: Webview, request: Value) {
    let Some(id) = request["id"].as_u64() else {
        return;
    };
    let Some(method) = request["method"].as_str() else {
        return;
    };
    let method = method.to_owned();
    if method == "Runtime.evaluate"
        && crate::native_preview::try_gate(
            &app,
            &tab_id,
            &webview,
            &request,
            move |response_app, response_tab| {
                cdp(
                    response_app,
                    response_tab,
                    json!({"id": id, "result": {"result": {"type": "number", "value": 1}}}),
                );
            },
        )
    {
        return;
    }
    dispatch_command(webview, request, move |message| cdp(&app, &tab_id, message));
}

pub(crate) fn dispatch_command(
    webview: Webview,
    request: Value,
    reply: impl Fn(Value) + Send + Sync + 'static,
) {
    let Some(id) = request["id"].as_u64() else {
        return;
    };
    let Some(method) = request["method"].as_str().map(str::to_owned) else {
        return;
    };
    let params = request
        .get("params")
        .cloned()
        .unwrap_or(json!({}))
        .to_string();
    let session_id = request["sessionId"].as_str().map(str::to_owned);
    // Copy the command into the WebView2 apartment before making the COM call.
    let reply = std::sync::Arc::new(reply);
    let fallback = reply.clone();
    if webview
        .with_webview(move |view| {
            let send = move |result: Result<Value, String>| {
                let message = match result {
                    Ok(result) => json!({"id": id, "result": result}),
                    Err(message) => {
                        json!({"id": id, "error": {"code": -32000, "message": message}})
                    }
                };
                reply(message);
            };
            let result = unsafe { view.controller().CoreWebView2() };
            let webview = match result {
                Ok(view) => view,
                Err(error) => {
                    send(Err(error.to_string()));
                    return;
                }
            };
            let method = CoTaskMemPWSTR::from(method.as_str());
            let params = CoTaskMemPWSTR::from(params.as_str());
            let send = std::sync::Arc::new(send);
            let response_send = send.clone();
            let handler = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(
                move |status, text| {
                    response_send(status.map_err(|error| error.to_string()).and_then(|_| {
                        serde_json::from_str(&text).map_err(|error| error.to_string())
                    }));
                    Ok(())
                },
            ));
            let result = unsafe {
                if let Some(session_id) = session_id {
                    let session_id = CoTaskMemPWSTR::from(session_id.as_str());
                    webview.cast::<ICoreWebView2_11>().and_then(|webview| {
                        webview.CallDevToolsProtocolMethodForSession(
                            *session_id.as_ref().as_pcwstr(),
                            *method.as_ref().as_pcwstr(),
                            *params.as_ref().as_pcwstr(),
                            &handler,
                        )
                    })
                } else {
                    webview.CallDevToolsProtocolMethod(
                        *method.as_ref().as_pcwstr(),
                        *params.as_ref().as_pcwstr(),
                        &handler,
                    )
                }
            };
            if let Err(error) = result {
                send(Err(error.to_string()));
            }
        })
        .is_err()
    {
        fallback(
            json!({"id": id, "error": {"code": -32000, "message": "Preview webview is closed"}}),
        );
    }
}

// These are the events consumed by the server browser, Playwright, and streaming viewers.
const EVENTS: &[&str] = &[
    "Runtime.executionContextCreated",
    "Runtime.executionContextDestroyed",
    "Runtime.executionContextsCleared",
    "Runtime.consoleAPICalled",
    "Runtime.exceptionThrown",
    "Page.frameNavigated",
    "Page.navigatedWithinDocument",
    "Page.frameStartedLoading",
    "Page.frameStoppedLoading",
    "Page.frameAttached",
    "Page.frameDetached",
    "Page.lifecycleEvent",
    "Page.domContentEventFired",
    "Page.loadEventFired",
    "Page.javascriptDialogOpening",
    "Page.javascriptDialogClosed",
    "Page.screencastFrame",
    "Page.screencastVisibilityChanged",
    "Target.attachedToTarget",
    "Target.detachedFromTarget",
    "Target.targetInfoChanged",
    "Network.requestWillBeSent",
    "Network.requestWillBeSentExtraInfo",
    "Network.responseReceived",
    "Network.responseReceivedExtraInfo",
    "Network.loadingFinished",
    "Network.loadingFailed",
    "Network.requestServedFromCache",
    "Fetch.requestPaused",
    "Fetch.authRequired",
    "Log.entryAdded",
    "Inspector.targetCrashed",
    "Inspector.detached",
];

pub fn subscribe(app: AppHandle, tab_id: String, webview: &Webview) -> tauri::Result<()> {
    webview.with_webview(move |view| {
        let Ok(webview) = (unsafe { view.controller().CoreWebView2() }) else {
            return;
        };
        for &event in EVENTS {
            let method = CoTaskMemPWSTR::from(event);
            let Ok(receiver) =
                (unsafe { webview.GetDevToolsProtocolEventReceiver(*method.as_ref().as_pcwstr()) })
            else {
                continue;
            };
            let app = app.clone();
            let tab_id = tab_id.clone();
            let handler =
                DevToolsProtocolEventReceivedEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else { return Ok(()) };
                    let mut raw = PWSTR::null();
                    unsafe { args.ParameterObjectAsJson(&mut raw)? };
                    let raw = take_pwstr(raw);
                    let Ok(params) = serde_json::from_str::<Value>(&raw) else {
                        return Ok(());
                    };
                    let mut message = json!({"method": event, "params": params});
                    if let Ok(args) =
                        args.cast::<ICoreWebView2DevToolsProtocolEventReceivedEventArgs2>()
                    {
                        let mut session = PWSTR::null();
                        if unsafe { args.SessionId(&mut session) }.is_ok() {
                            let session = take_pwstr(session);
                            if !session.is_empty() {
                                message["sessionId"] = json!(session);
                            }
                        }
                    }
                    cdp(&app, &tab_id, message);
                    Ok(())
                }));
            let mut token = 0;
            let _ = unsafe { receiver.add_DevToolsProtocolEventReceived(&handler, &mut token) };
        }
    })
}
