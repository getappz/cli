use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Mutex};
use tauri::webview::PageLoadEvent;
use tauri::{
    AppHandle, Emitter, LogicalPosition, LogicalSize, Manager, Rect, Url, WebviewBuilder,
    WebviewUrl,
};

#[derive(Default)]
pub struct PreviewState {
    pub tabs: Mutex<HashMap<String, PreviewTab>>,
}

#[derive(Clone)]
pub struct PreviewTab {
    pub _label: String,
    pub url: String,
    pub title: String,
    pub shown: bool,
    pub zoom: f64,
    pub web_contents_id: Option<i64>,
    pub nav_status: String,
    pub nav_error: Option<String>,
    pub can_go_back: bool,
    pub can_go_forward: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateTabDefaults {
    pub zoom_factor: Option<f64>,
}

fn tab_label(tab_id: &str) -> String {
    let mut out = String::from("preview-");
    for ch in tab_id.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.len() < 10 {
        out.push_str("-tab");
    }
    out
}

fn preview_tab_state_json(tab_id: &str, tab: &PreviewTab) -> Value {
    let nav_status = match tab.nav_status.as_str() {
        "Loading" => json!({ "kind": "Loading", "url": tab.url, "title": tab.title }),
        "Idle" => json!({ "kind": "Idle" }),
        "LoadFailed" => json!({
            "kind": "LoadFailed",
            "url": tab.url,
            "title": tab.title,
            "code": 0,
            "description": tab.nav_error.clone().unwrap_or_default(),
        }),
        _ => json!({ "kind": "Success", "url": tab.url, "title": tab.title }),
    };
    json!({
      "tabId": tab_id,
      "webContentsId": tab.web_contents_id,
      "navStatus": nav_status,
      "canGoBack": tab.can_go_back,
      "canGoForward": tab.can_go_forward,
      "zoomFactor": tab.zoom,
      "pictureInPicture": false,
      "colorScheme": "system",
      "audioMuted": false,
      "audible": false,
      "controller": "none",
      "capturing": false,
      "viewerSize": null,
      "updatedAt": "0"
    })
}

fn emit_tab_state(app: &AppHandle, tab_id: &str, tab: &PreviewTab) {
    let state = preview_tab_state_json(tab_id, tab);
    let _ = app.emit(
        "desktop://preview-tab-state",
        json!({"tabId": tab_id, "state": state}),
    );
}

fn update_tab<F: FnOnce(&mut PreviewTab)>(app: &AppHandle, tab_id: &str, update: F) {
    let state = app.state::<PreviewState>();
    let mut tabs = match state.tabs.lock() {
        Ok(tabs) => tabs,
        Err(_) => return,
    };
    if let Some(tab) = tabs.get_mut(tab_id) {
        update(tab);
        let tab = tab.clone();
        drop(tabs);
        emit_tab_state(app, tab_id, &tab);
    }
}

#[tauri::command]
pub fn preview_get_config(
    _environment_id: String,
    _profile_id: Option<String>,
    _tunnel_loopback: Option<bool>,
) -> Value {
    json!({"partition":"persist:preview-default","webPreferences":"","preloadUrl":null})
}

#[tauri::command]
pub fn preview_create_tab(
    app: AppHandle,
    tab_id: String,
    defaults: Option<CreateTabDefaults>,
) -> Result<(), String> {
    let label = tab_label(&tab_id);
    let zoom = defaults.as_ref().and_then(|d| d.zoom_factor).unwrap_or(1.0);
    let tab = PreviewTab {
        _label: label.clone(),
        url: "about:blank".into(),
        title: String::new(),
        shown: false,
        zoom,
        web_contents_id: None,
        nav_status: "Idle".into(),
        nav_error: None,
        can_go_back: false,
        can_go_forward: false,
    };
    let state = app.state::<PreviewState>();
    let mut tabs = state.tabs.lock().map_err(|_| "preview lock poisoned")?;
    if tabs.contains_key(&tab_id) {
        return Ok(());
    }
    emit_tab_state(&app, &tab_id, &tab);
    tabs.insert(tab_id, tab);
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BoundsInput {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub visible: bool,
}

fn ensure_child_webview(
    app: &AppHandle,
    tab_id: &str,
    tab: &PreviewTab,
    web_contents_id: i64,
) -> Result<(), String> {
    let label = format!("pv-{web_contents_id}");
    if app.get_webview(&label).is_some() {
        return Ok(());
    }
    let window = app.get_window("main").ok_or("main window missing")?;
    let url = tab
        .url
        .parse()
        .unwrap_or_else(|_| "about:blank".parse().unwrap());

    let hook_app = app.clone();
    let hook_tab_id = tab_id.to_string();
    let nav_app = hook_app.clone();
    let nav_tab_id = hook_tab_id.clone();
    let load_app = hook_app.clone();
    let load_tab_id = hook_tab_id.clone();
    let title_app = hook_app.clone();
    let title_tab_id = hook_tab_id.clone();

    let init_script = format!(
        r#"(function() {{
  const id = {id};
  let last = "";
  const internals = window.__TAURI_INTERNALS__;
  function send() {{
    if (!internals || typeof internals.invoke !== "function") return;
    const url = location.href;
    const title = document.title;
    const sig = url + "\u0000" + title + "\u0000" + history.length;
    if (sig === last) return;
    last = sig;
    void internals.invoke("preview_spa_state", {{
      webContentsId: id,
      url: url,
      title: title,
      canGoBack: history.length > 1,
      canGoForward: false
    }}).catch(function() {{}});
  }}
  const push = history.pushState;
  if (typeof push === "function") {{
    history.pushState = function() {{
      const result = push.apply(this, arguments);
      setTimeout(send, 0);
      return result;
    }};
  }}
  const replace = history.replaceState;
  if (typeof replace === "function") {{
    history.replaceState = function() {{
      const result = replace.apply(this, arguments);
      setTimeout(send, 0);
      return result;
    }};
  }}
  window.addEventListener("popstate", function() {{ setTimeout(send, 0); }});
  setInterval(send, 500);
  setTimeout(send, 150);
}})();"#,
        id = web_contents_id
    );

    let builder = WebviewBuilder::new(&label, WebviewUrl::External(url))
        .initialization_script(init_script)
        .on_navigation(move |target: &Url| {
            let target = target.to_string();
            update_tab(&nav_app, &nav_tab_id, |tab| {
                tab.url = target;
                tab.title = String::new();
                tab.nav_status = "Loading".into();
                tab.nav_error = None;
                tab.can_go_back = true;
            });
            true
        })
        .on_page_load(move |_webview, payload| {
            let url = payload.url().to_string();
            let status = match payload.event() {
                PageLoadEvent::Started => "Loading",
                PageLoadEvent::Finished => "Success",
            };
            update_tab(&load_app, &load_tab_id, |tab| {
                tab.url = url;
                tab.nav_status = status.into();
                tab.nav_error = None;
                if status == "Success" {
                    tab.can_go_back = true;
                }
            });
        })
        .on_document_title_changed(move |_webview, title| {
            update_tab(&title_app, &title_tab_id, |tab| {
                tab.title = title;
                tab.nav_status = "Success".into();
                tab.nav_error = None;
            });
        });
    let webview = window
        .add_child(
            builder,
            LogicalPosition::new(0.0, 0.0),
            LogicalSize::new(1.0, 1.0),
        )
        .map_err(|e| e.to_string())?;
    let _ = webview.hide();
    #[cfg(windows)]
    crate::preview_relay::subscribe(app.clone(), tab_id.to_owned(), &webview)
        .map_err(|e| e.to_string())?;
    Ok(())
}

fn find_tab_id_by_webcontents(state: &PreviewState, web_contents_id: i64) -> Option<String> {
    let tabs = state.tabs.lock().ok()?;
    tabs.iter()
        .find(|(_, t)| t.web_contents_id == Some(web_contents_id))
        .map(|(id, _)| id.clone())
}

#[tauri::command]
pub async fn preview_register_webview(
    app: AppHandle,
    tab_id: String,
    web_contents_id: i64,
) -> Result<(), String> {
    let tab = app
        .state::<PreviewState>()
        .tabs
        .lock()
        .map_err(|_| "preview lock poisoned")?
        .get(&tab_id)
        .cloned()
        .ok_or("Preview tab is closed")?;
    ensure_child_webview(&app, &tab_id, &tab, web_contents_id)?;
    let previous_id = {
        let state = app.state::<PreviewState>();
        let mut tabs = state.tabs.lock().map_err(|_| "preview lock poisoned")?;
        tabs.get_mut(&tab_id)
            .map(|tab| tab.web_contents_id.replace(web_contents_id))
    };
    let Some(previous_id) = previous_id else {
        if let Some(view) = app.get_webview(&format!("pv-{web_contents_id}")) {
            let _ = view.close();
        }
        return Err("Preview tab is closed".into());
    };
    if let Some(id) = previous_id.filter(|id| *id != web_contents_id) {
        if let Some(view) = app.get_webview(&format!("pv-{id}")) {
            let _ = view.close();
        }
    }
    update_tab(&app, &tab_id, |_| {});
    #[cfg(windows)]
    {
        crate::preview_relay::lifecycle(&app, &tab_id, "attached", None);
        crate::preview_relay::lifecycle(&app, &tab_id, "shown", Some(tab.shown));
    }
    Ok(())
}

#[tauri::command]
pub fn preview_spa_state(
    app: AppHandle,
    web_contents_id: i64,
    url: String,
    title: String,
    can_go_back: Option<bool>,
) -> Result<(), String> {
    let state = app.state::<PreviewState>();
    let tab_id = find_tab_id_by_webcontents(&state, web_contents_id)
        .ok_or_else(|| "unknown preview webview".to_string())?;
    update_tab(&app, &tab_id, |tab| {
        tab.url = url;
        tab.title = title;
        tab.nav_status = "Success".into();
        tab.nav_error = None;
        if let Some(can_go_back) = can_go_back {
            tab.can_go_back = can_go_back;
        }
    });
    Ok(())
}

#[tauri::command]
pub fn preview_set_bounds_by_webcontents(
    app: AppHandle,
    web_contents_id: i64,
    bounds: BoundsInput,
) -> Result<(), String> {
    let label = format!("pv-{web_contents_id}");
    if let Some(wv) = app.get_webview(&label) {
        let _ = wv.set_bounds(Rect {
            position: LogicalPosition::new(bounds.x, bounds.y).into(),
            size: LogicalSize::new(bounds.width.max(1.0), bounds.height.max(1.0)).into(),
        });
        if bounds.visible && bounds.width > 1.0 && bounds.height > 1.0 {
            let _ = wv.show();
        } else {
            let _ = wv.hide();
        }
    }
    Ok(())
}

#[tauri::command]
pub fn preview_navigate_by_webcontents(
    app: AppHandle,
    web_contents_id: i64,
    url: String,
) -> Result<(), String> {
    let state = app.state::<PreviewState>();
    if let Some(tab_id) = find_tab_id_by_webcontents(&state, web_contents_id) {
        return preview_navigate(app, tab_id, url);
    }
    Ok(())
}

#[tauri::command]
pub fn preview_reload_by_webcontents(app: AppHandle, web_contents_id: i64) -> Result<(), String> {
    let label = format!("pv-{web_contents_id}");
    if let Some(wv) = app.get_webview(&label) {
        let _ = wv.eval("location.reload()");
    }
    Ok(())
}
#[tauri::command]
pub fn preview_go_back_by_webcontents(app: AppHandle, web_contents_id: i64) -> Result<(), String> {
    let label = format!("pv-{web_contents_id}");
    if let Some(wv) = app.get_webview(&label) {
        let _ = wv.eval("history.back()");
    }
    Ok(())
}
#[tauri::command]
pub fn preview_go_forward_by_webcontents(
    app: AppHandle,
    web_contents_id: i64,
) -> Result<(), String> {
    let label = format!("pv-{web_contents_id}");
    if let Some(wv) = app.get_webview(&label) {
        let _ = wv.eval("history.forward()");
    }
    Ok(())
}

#[tauri::command]
pub fn preview_navigate(app: AppHandle, tab_id: String, url: String) -> Result<(), String> {
    let parsed: Url = url.parse().map_err(|e| format!("invalid url: {e}"))?;
    let state = app.state::<PreviewState>();
    let mut tabs = state.tabs.lock().map_err(|_| "preview lock poisoned")?;
    if let Some(tab) = tabs.get_mut(&tab_id) {
        tab.url = url.clone();
        tab.nav_status = "Loading".into();
        tab.nav_error = None;
        let web_contents_id = tab.web_contents_id;
        let tab_clone = tab.clone();
        drop(tabs);
        if let Some(id) = web_contents_id {
            let label = format!("pv-{id}");
            if let Some(wv) = app.get_webview(&label) {
                let _ = wv.navigate(parsed);
            }
        }
        emit_tab_state(&app, &tab_id, &tab_clone);
    }
    Ok(())
}

#[tauri::command]
pub fn preview_close_tab(app: AppHandle, tab_id: String) -> Result<(), String> {
    #[cfg(windows)]
    crate::preview_relay::lifecycle(&app, &tab_id, "detached", None);
    let state = app.state::<PreviewState>();
    let removed = state
        .tabs
        .lock()
        .map_err(|_| "preview lock poisoned")?
        .remove(&tab_id);
    if let Some(tab) = removed {
        if let Some(id) = tab.web_contents_id {
            let label = format!("pv-{id}");
            if let Some(wv) = app.get_webview(&label) {
                let _ = wv.close();
            }
        }
    }
    Ok(())
}

#[tauri::command]
pub fn preview_set_shown(app: AppHandle, tab_id: String, shown: bool) -> Result<(), String> {
    update_tab(&app, &tab_id, |tab| tab.shown = shown);
    #[cfg(windows)]
    crate::preview_relay::lifecycle(&app, &tab_id, "shown", Some(shown));
    Ok(())
}

#[tauri::command]
pub fn preview_go_back(_tab_id: String) -> Result<(), String> {
    Ok(())
}
#[tauri::command]
pub fn preview_go_forward(_tab_id: String) -> Result<(), String> {
    Ok(())
}
#[tauri::command]
pub fn preview_refresh(_tab_id: String) -> Result<(), String> {
    Ok(())
}
#[tauri::command]
pub fn preview_stop_loading(_tab_id: String) -> Result<(), String> {
    Ok(())
}
#[tauri::command]
pub fn preview_zoom_in(_tab_id: String) -> Result<(), String> {
    Ok(())
}
#[tauri::command]
pub fn preview_zoom_out(_tab_id: String) -> Result<(), String> {
    Ok(())
}
#[tauri::command]
pub fn preview_reset_zoom(_tab_id: String) -> Result<(), String> {
    Ok(())
}
#[tauri::command]
pub fn preview_set_zoom_factor(_tab_id: String, _zoom_factor: f64) -> Result<(), String> {
    Ok(())
}
#[tauri::command]
pub fn preview_hard_reload(_tab_id: String) -> Result<(), String> {
    Ok(())
}
#[tauri::command]
pub fn preview_set_color_scheme(_tab_id: String, _color_scheme: String) -> Result<(), String> {
    Ok(())
}
#[tauri::command]
pub fn preview_set_audio_muted(_tab_id: String, _audio_muted: bool) -> Result<(), String> {
    Ok(())
}
#[tauri::command]
pub fn preview_find_in_page(
    _tab_id: String,
    _text: String,
    _options: Option<Value>,
) -> Result<(), String> {
    Ok(())
}
#[tauri::command]
pub fn preview_stop_find_in_page(_tab_id: String) -> Result<(), String> {
    Ok(())
}
#[tauri::command]
pub fn preview_set_capture_drawn(_tab_id: String, _drawn: bool) -> Result<(), String> {
    Ok(())
}
#[tauri::command]
pub fn preview_open_devtools(_tab_id: String) -> Result<(), String> {
    Ok(())
}
#[tauri::command]
pub fn preview_clear_cookies(
    _environment_id: String,
    _profile_id: Option<String>,
) -> Result<(), String> {
    Ok(())
}
#[tauri::command]
pub fn preview_clear_cache(
    _environment_id: String,
    _profile_id: Option<String>,
) -> Result<(), String> {
    Ok(())
}
#[tauri::command]
pub fn preview_resolve_tunnel_access(
    _request_id: String,
    _url: Option<String>,
) -> Result<(), String> {
    Ok(())
}
#[tauri::command]
pub fn preview_set_forwarded_shortcuts(_shortcuts: Value) -> Result<(), String> {
    Ok(())
}
#[tauri::command]
pub fn preview_set_annotation_theme(_theme: Value) -> Result<(), String> {
    Ok(())
}
#[tauri::command]
pub fn preview_set_annotation_send_enabled(_tab_id: String, _enabled: bool) -> Result<(), String> {
    Ok(())
}
#[tauri::command]
pub fn preview_pick_element(_tab_id: String, _voice: Option<Value>) -> Result<Value, String> {
    Err("preview pick not ported".into())
}
#[tauri::command]
pub fn preview_cancel_pick_element(_tab_id: String) -> Result<(), String> {
    Ok(())
}
#[cfg(windows)]
async fn capture_webview_image(
    webview: tauri::Webview,
    recording: bool,
) -> Result<Vec<u8>, String> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use webview2_com::CallDevToolsProtocolMethodCompletedHandler;
    use windows_core::w;

    let (send, receive) = tokio::sync::oneshot::channel();
    webview
        .with_webview(move |view| {
            let result = unsafe { view.controller().CoreWebView2() };
            let webview = match result {
                Ok(webview) => webview,
                Err(error) => {
                    let _ = send.send(Err(error.to_string()));
                    return;
                }
            };
            let callback = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(
                move |status, response| {
                    let _ = send.send(status.map(|_| response).map_err(|error| error.to_string()));
                    Ok(())
                },
            ));
            // A failed dispatch drops the callback and closes the channel.
            let params = if recording {
                w!(r#"{"format":"jpeg","quality":65,"captureBeyondViewport":false}"#)
            } else {
                w!(r#"{"format":"png","captureBeyondViewport":false}"#)
            };
            let _ = unsafe {
                webview.CallDevToolsProtocolMethod(w!("Page.captureScreenshot"), params, &callback)
            };
        })
        .map_err(|error| error.to_string())?;

    let response = tokio::time::timeout(std::time::Duration::from_secs(10), receive)
        .await
        .map_err(|_| "Preview screenshot timed out")?
        .map_err(|_| "Preview screenshot could not be dispatched")??;
    let result: Value = serde_json::from_str(&response).map_err(|error| error.to_string())?;
    let data = result["data"]
        .as_str()
        .ok_or("Preview screenshot returned no image")?;
    STANDARD.decode(data).map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn preview_capture_screenshot(app: AppHandle, tab_id: String) -> Result<Value, String> {
    #[cfg(not(windows))]
    {
        let _ = (app, tab_id);
        Err("Preview screenshots are currently available on Windows".into())
    }
    #[cfg(windows)]
    {
        let bytes = capture_tab_image(&app, &tab_id, false).await?;
        save_preview_artifact(&app, &tab_id, "image/png", "png", &bytes)
    }
}

#[cfg(windows)]
async fn capture_tab_image(
    app: &AppHandle,
    tab_id: &str,
    recording: bool,
) -> Result<Vec<u8>, String> {
    let state = app.state::<PreviewState>();
    let web_contents_id = state
        .tabs
        .lock()
        .map_err(|_| "preview lock poisoned")?
        .get(tab_id)
        .and_then(|tab| tab.web_contents_id)
        .ok_or("Preview tab has no webview")?;
    let webview = app
        .get_webview(&format!("pv-{web_contents_id}"))
        .ok_or("Preview webview is closed")?;
    capture_webview_image(webview, recording).await
}

#[cfg(windows)]
fn save_preview_artifact(
    app: &AppHandle,
    tab_id: &str,
    mime_type: &str,
    extension: &str,
    bytes: &[u8],
) -> Result<Value, String> {
    use std::io::Write;
    use time::{OffsetDateTime, format_description::well_known::Rfc3339};

    let created_at = OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .map_err(|error| error.to_string())?;
    let mut random = [0_u8; 16];
    getrandom::fill(&mut random).map_err(|error| error.to_string())?;
    let mut id = format!("{:032x}", u128::from_be_bytes(random));
    if extension != "png" {
        id.push('-');
        id.push_str(extension);
    }
    let directory = app
        .state::<crate::DesktopState>()
        .home
        .join("tauri-preview-captures");
    std::fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
    let path = directory.join(artifact_filename(&id)?);
    let mut file = std::fs::File::create_new(&path).map_err(|error| error.to_string())?;
    if let Err(error) = file.write_all(bytes) {
        drop(file);
        let _ = std::fs::remove_file(&path);
        return Err(error.to_string());
    }
    Ok(json!({
        "id": id, "tabId": tab_id, "path": path, "mimeType": mime_type,
        "sizeBytes": bytes.len(), "createdAt": created_at,
    }))
}

#[tauri::command]
pub fn preview_reveal_artifact(_path: String) -> Result<(), String> {
    Ok(())
}
#[tauri::command]
pub fn preview_copy_artifact(_path: String) -> Result<(), String> {
    Ok(())
}
#[tauri::command]
pub fn preview_start_display_media_capture(_tab_id: String) -> Result<(), String> {
    Err("not ported".into())
}
#[tauri::command]
pub fn preview_stop_display_media_capture(_tab_id: String) -> Result<(), String> {
    Ok(())
}
#[tauri::command]
pub fn preview_start_annotation_voice(_tab_id: String) -> Result<(), String> {
    Err("not ported".into())
}
#[tauri::command]
pub fn preview_stop_annotation_voice(_tab_id: String) -> Result<(), String> {
    Ok(())
}
#[tauri::command]
pub fn preview_forward_port(_environment_id: String, _remote_port: u16) -> Result<Value, String> {
    Err("not ported".into())
}
#[tauri::command]
pub fn preview_stop_port_forward(_environment_id: String, _remote_port: u16) -> Result<(), String> {
    Ok(())
}
#[tauri::command]
pub fn preview_list_port_forwards() -> Vec<Value> {
    vec![]
}
#[tauri::command]
pub fn preview_shares_loopback(_environment_id: String) -> bool {
    true
}
#[tauri::command]
pub fn preview_list_browser_import_sources() -> Vec<Value> {
    vec![]
}
#[tauri::command]
pub fn preview_import_browser_cookies(_input: Value) -> Result<Value, String> {
    Err("not ported".into())
}
#[tauri::command]
pub fn preview_picture_in_picture_open(_tab_id: String) -> Result<(), String> {
    Ok(())
}
#[tauri::command]
pub fn preview_picture_in_picture_close(_tab_id: String) -> Result<(), String> {
    Ok(())
}
#[tauri::command]
pub async fn preview_recording_start(
    app: AppHandle,
    tab_id: String,
) -> Result<tauri::ipc::Response, String> {
    #[cfg(windows)]
    {
        capture_tab_image(&app, &tab_id, true)
            .await
            .map(tauri::ipc::Response::new)
    }
    #[cfg(not(windows))]
    {
        let _ = (app, tab_id);
        Err("Preview recording is currently available on Windows".into())
    }
}
#[tauri::command]
pub fn preview_recording_stop(_tab_id: String) -> Result<(), String> {
    Ok(())
}
#[tauri::command]
pub async fn preview_recording_save(
    app: AppHandle,
    request: tauri::ipc::Request<'_>,
) -> Result<Value, String> {
    #[cfg(not(windows))]
    {
        let _ = (app, request);
        Err("Preview recording is currently available on Windows".into())
    }
    #[cfg(windows)]
    {
        let header = |name| {
            request
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .ok_or("Missing preview recording metadata")
        };
        let tab_id = header("x-t3-preview-tab-id")?;
        let mime_type = header("x-t3-preview-mime-type")?;
        let extension = match mime_type.split(';').next() {
            Some("video/webm") => "webm",
            Some("video/mp4") => "mp4",
            _ => return Err("Unsupported preview recording format".into()),
        };
        let tauri::ipc::InvokeBody::Raw(bytes) = request.body() else {
            return Err("Expected preview recording bytes".into());
        };
        if bytes.is_empty() || bytes.len() > 50 * 1024 * 1024 {
            return Err("Preview recording must contain between 1 byte and 50 MiB".into());
        }
        save_preview_artifact(&app, tab_id, mime_type, extension, bytes)
    }
}

fn artifact_filename(id: &str) -> Result<String, String> {
    let (hex, extension) = match id.rsplit_once('-') {
        Some((hex, "webm")) => (hex, "webm"),
        Some((hex, "mp4")) => (hex, "mp4"),
        _ => (id, "png"),
    };
    if hex.len() != 32 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("Invalid preview artifact ID".into());
    }
    Ok(format!("{id}.{extension}"))
}

#[tauri::command]
pub fn preview_read_artifact(
    state: tauri::State<'_, crate::DesktopState>,
    artifact_id: String,
    max_bytes: Option<u64>,
) -> Result<tauri::ipc::Response, String> {
    use std::io::Read;
    let filename = artifact_filename(&artifact_id)?;
    let directory = state
        .home
        .join("tauri-preview-captures")
        .canonicalize()
        .map_err(|error| error.to_string())?;
    let path = directory.join(filename);
    if path.canonicalize().map_err(|error| error.to_string())? != path {
        return Err("Preview artifact path changed".into());
    }
    let cap = if artifact_id.contains('-') { 50 } else { 32 } * 1024 * 1024;
    let limit = max_bytes.unwrap_or(cap).min(cap);
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .map_err(|error| error.to_string())?
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > limit {
        return Err("Preview artifact exceeds the requested size limit".into());
    }
    Ok(tauri::ipc::Response::new(bytes))
}
#[tauri::command]
pub fn preview_annotation_voice_update(_state: Value) -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{PreviewTab, preview_tab_state_json};

    #[test]
    fn screenshot_ids_cannot_address_other_files() {
        use super::artifact_filename;
        assert_eq!(
            artifact_filename("0123456789abcdef0123456789abcdef").unwrap(),
            "0123456789abcdef0123456789abcdef.png"
        );
        assert!(artifact_filename("../settings.json").is_err());
        assert!(artifact_filename("0123456789abcdef0123456789abcde/").is_err());
    }

    fn tab() -> PreviewTab {
        PreviewTab {
            _label: "preview-t1".into(),
            url: "http://127.0.0.1:3000/".into(),
            title: "App".into(),
            shown: true,
            zoom: 1.25,
            web_contents_id: Some(42),
            nav_status: "Success".into(),
            nav_error: None,
            can_go_back: true,
            can_go_forward: false,
        }
    }

    #[test]
    fn recording_ids_only_address_supported_video_extensions() {
        use super::artifact_filename;
        let id = "0123456789abcdef0123456789abcdef";
        assert_eq!(
            artifact_filename(&format!("{id}-webm")).unwrap(),
            format!("{id}-webm.webm")
        );
        assert_eq!(
            artifact_filename(&format!("{id}-mp4")).unwrap(),
            format!("{id}-mp4.mp4")
        );
        assert!(artifact_filename(&format!("{id}-exe")).is_err());
    }

    #[test]
    fn emits_contract_shaped_tab_state() {
        let state = preview_tab_state_json("t1", &tab());
        assert_eq!(state["tabId"], "t1");
        assert_eq!(state["webContentsId"], 42);
        assert_eq!(state["navStatus"]["kind"], "Success");
        assert_eq!(state["navStatus"]["url"], "http://127.0.0.1:3000/");
        assert_eq!(state["navStatus"]["title"], "App");
        assert_eq!(state["canGoBack"], true);
        assert_eq!(state["canGoForward"], false);
        assert_eq!(state["zoomFactor"], 1.25);
    }

    #[test]
    fn loading_and_failed_states_have_expected_shapes() {
        let mut tab = tab();
        tab.nav_status = "Loading".into();
        let state = preview_tab_state_json("t1", &tab);
        assert_eq!(state["navStatus"]["kind"], "Loading");

        tab.nav_status = "LoadFailed".into();
        tab.nav_error = Some("blocked".into());
        let state = preview_tab_state_json("t1", &tab);
        assert_eq!(state["navStatus"]["kind"], "LoadFailed");
        assert_eq!(state["navStatus"]["description"], "blocked");
    }
}
