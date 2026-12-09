//! Read-only diagnostics window, opened from the tray menu.
//!
//! The page and its JSON feed are served from the `diag` URI scheme, so it needs no
//! IPC capability. Requests from any other webview get a 403, and the feed never
//! includes tokens.

use serde_json::{Value, json};
use std::{borrow::Cow, sync::OnceLock, time::Instant};
use tauri::{
    AppHandle, Manager, Runtime, UriSchemeContext, WebviewUrl, WebviewWindowBuilder,
    http::{Request, Response, StatusCode, header::CONTENT_TYPE},
};

use crate::{DesktopState, activation, preview::PreviewState};

pub const SCHEME: &str = "diag";
const LABEL: &str = "diagnostics";
const PAGE: &str = include_str!("diagnostics.html");
const LOG_TAIL_LINES: usize = 60;

static STARTED: OnceLock<Instant> = OnceLock::new();

/// Records the process start time; call once at startup.
pub fn mark_started() {
    STARTED.get_or_init(Instant::now);
}

/// Opens the diagnostics window, or focuses it if it is already open.
pub fn open(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(LABEL) {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
        return;
    }
    // WebView2 serves custom schemes as http://<scheme>.localhost.
    let url = if cfg!(any(windows, target_os = "android")) {
        format!("http://{SCHEME}.localhost/")
    } else {
        format!("{SCHEME}://localhost/")
    };
    let Ok(url) = url.parse() else { return };
    let _ = WebviewWindowBuilder::new(app, LABEL, WebviewUrl::CustomProtocol(url))
        .title("Appz Studio Diagnostics")
        .inner_size(880.0, 720.0)
        .min_inner_size(560.0, 420.0)
        .center()
        .build();
}

pub fn handle<R: Runtime>(
    ctx: UriSchemeContext<'_, R>,
    request: Request<Vec<u8>>,
) -> Response<Cow<'static, [u8]>> {
    if ctx.webview_label() != LABEL {
        return respond(StatusCode::FORBIDDEN, "text/plain", b"forbidden".to_vec());
    }
    match request.uri().path() {
        "/" | "/index.html" => respond(StatusCode::OK, "text/html; charset=utf-8", PAGE.as_bytes()),
        "/api/state" => {
            let body = serde_json::to_vec(&snapshot(ctx.app_handle())).unwrap_or_default();
            respond(StatusCode::OK, "application/json", body)
        }
        _ => respond(StatusCode::NOT_FOUND, "text/plain", b"not found".to_vec()),
    }
}

fn respond(
    status: StatusCode,
    content_type: &str,
    body: impl Into<Cow<'static, [u8]>>,
) -> Response<Cow<'static, [u8]>> {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, content_type)
        .header("Cache-Control", "no-store")
        .body(body.into())
        .expect("static response parts are valid")
}

fn snapshot<R: Runtime>(app: &AppHandle<R>) -> Value {
    let info = app.package_info();
    let state = app.state::<DesktopState>();

    let (sidecar_pid, sidecar_alive, sidecar_exit) = match state.sidecar.lock() {
        Ok(mut guard) => match guard.as_mut() {
            Some(child) => match child.try_wait() {
                Ok(None) => (Some(child.id()), true, None),
                Ok(Some(status)) => (Some(child.id()), false, Some(status.to_string())),
                Err(err) => (Some(child.id()), false, Some(err.to_string())),
            },
            None => (None, false, None),
        },
        Err(_) => (None, false, Some("sidecar lock poisoned".into())),
    };
    let server = state.server.lock().ok().and_then(|guard| guard.clone());

    let tabs: Vec<Value> = app
        .state::<PreviewState>()
        .tabs
        .lock()
        .map(|tabs| {
            let mut tabs: Vec<_> = tabs
                .iter()
                .map(|(id, tab)| {
                    json!({ "id": id, "url": tab.url, "title": tab.title, "shown": tab.shown, "zoom": tab.zoom })
                })
                .collect();
            tabs.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
            tabs
        })
        .unwrap_or_default();

    let log_path = state.home.join("tauri-sidecar.debug.log");
    let log_tail: Vec<String> = std::fs::read_to_string(&log_path)
        .map(|text| {
            let lines: Vec<&str> = text.lines().collect();
            let start = lines.len().saturating_sub(LOG_TAIL_LINES);
            lines[start..].iter().map(|line| line.to_string()).collect()
        })
        .unwrap_or_default();

    json!({
        "app": {
            "name": info.name,
            "version": info.version.to_string(),
            "pid": std::process::id(),
            "uptimeSecs": STARTED.get().map(|t| t.elapsed().as_secs()),
            "home": state.home.display().to_string(),
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
        },
        "sidecar": {
            "pid": sidecar_pid,
            "alive": sidecar_alive,
            "exit": sidecar_exit,
            "port": server.as_ref().map(|s| s.port),
            "httpBaseUrl": server.as_ref().map(|s| s.http_base_url.clone()),
            "wsBaseUrl": server.as_ref().map(|s| s.ws_base_url.clone()),
            "authenticated": server.as_ref().is_some_and(|s| s.bearer_token.is_some()),
        },
        "activation": activation::activation_status(app.state()),
        "preview": { "tabs": tabs },
        "log": { "path": log_path.display().to_string(), "tail": log_tail },
    })
}
