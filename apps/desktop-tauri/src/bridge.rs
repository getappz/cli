use crate::DesktopState;
use keyring::Entry;
use serde_json::{Value, json};
use std::{fs, path::PathBuf};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_shell::ShellExt;

fn store_path(state: &DesktopState) -> PathBuf {
    state.home.join("tauri-client-settings.json")
}

fn read_store(state: &DesktopState) -> Value {
    if let Ok(guard) = state.store_cache.lock() {
        if let Some(cached) = guard.as_ref() {
            return cached.clone();
        }
    }
    let parsed = fs::read_to_string(store_path(state))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .unwrap_or_else(|| json!({}));
    if let Ok(mut guard) = state.store_cache.lock() {
        *guard = Some(parsed.clone());
    }
    parsed
}

fn write_store(state: &DesktopState, value: &Value) -> Result<(), String> {
    fs::create_dir_all(&state.home).map_err(|e| e.to_string())?;
    fs::write(
        store_path(state),
        serde_json::to_string_pretty(value).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    if let Ok(mut guard) = state.store_cache.lock() {
        *guard = Some(value.clone());
    }
    Ok(())
}

#[tauri::command]
pub fn get_client_settings(state: State<'_, DesktopState>) -> Value {
    let store = read_store(&state);
    store.get("clientSettings").cloned().unwrap_or(Value::Null)
}

#[tauri::command]
pub fn set_client_settings(settings: Value, state: State<'_, DesktopState>) -> Result<(), String> {
    let mut store = read_store(&state);
    store["clientSettings"] = settings;
    write_store(&state, &store)
}

#[tauri::command]
pub fn get_connection_catalog(state: State<'_, DesktopState>) -> Option<String> {
    read_store(&state)
        .get("connectionCatalog")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

#[tauri::command]
pub fn set_connection_catalog(body: Value, state: State<'_, DesktopState>) -> Result<bool, String> {
    let mut store = read_store(&state);
    let (catalog, claim) = if body.is_string() {
        (body.as_str().unwrap_or_default().to_owned(), None)
    } else {
        (
            body.get("catalog")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            body.get("sshTunnelClaim")
                .and_then(Value::as_str)
                .map(str::to_owned),
        )
    };
    store["connectionCatalog"] = Value::String(catalog);
    if let Some(claim) = claim {
        store["sshTunnelClaim"] = Value::String(claim);
    }
    write_store(&state, &store)?;
    Ok(true)
}

#[tauri::command]
pub fn get_local_environment_bearer_token(
    state: State<'_, DesktopState>,
) -> Result<String, String> {
    if let Some(runtime) = state.server.lock().expect("server lock").as_ref() {
        if let Some(token) = runtime.bearer_token.as_ref() {
            return Ok(token.clone());
        }
    }
    if let Ok(guard) = state.bearer_cache.lock() {
        if let Some(token) = guard.as_ref() {
            return Ok(token.clone());
        }
    }
    let entry =
        Entry::new("t3code-desktop", "local-environment-bearer").map_err(|e| e.to_string())?;
    let token = match entry.get_password() {
        Ok(token) => token,
        Err(keyring::Error::NoEntry) => {
            let token = read_store(&state)
                .get("localBearerToken")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if token.is_empty() {
                return Err("no local bearer token".into());
            }
            token
        }
        Err(error) => return Err(error.to_string()),
    };
    if !token.is_empty() {
        if let Ok(mut guard) = state.bearer_cache.lock() {
            *guard = Some(token.clone());
        }
    }
    Ok(token)
}

#[tauri::command]
pub fn get_local_environment_enabled(state: State<'_, DesktopState>) -> bool {
    read_store(&state)
        .get("localEnvironmentEnabled")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

#[tauri::command]
pub fn set_local_environment_enabled(
    enabled: bool,
    state: State<'_, DesktopState>,
) -> Result<(), String> {
    let mut store = read_store(&state);
    store["localEnvironmentEnabled"] = Value::Bool(enabled);
    write_store(&state, &store)
}

#[tauri::command]
pub fn get_local_environment_bootstraps(state: State<'_, DesktopState>) -> Vec<Value> {
    state
        .server
        .lock()
        .expect("server lock")
        .as_ref()
        .map(|runtime| vec![runtime.bootstrap()])
        .unwrap_or_default()
}

#[tauri::command]
pub fn get_host_environment_id(state: State<'_, DesktopState>) -> Option<String> {
    read_store(&state)
        .get("hostEnvironmentId")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

#[tauri::command]
pub fn get_database_migration_progress() -> Value {
    Value::Null
}

#[tauri::command]
pub fn get_relay_telemetry_enabled(state: State<'_, DesktopState>) -> Option<bool> {
    read_store(&state)
        .get("relayTelemetryEnabled")
        .and_then(Value::as_bool)
}

#[tauri::command]
pub fn set_notification_badge(app: AppHandle, _badge: Value) -> Result<(), String> {
    app.emit("desktop://notification-badge-clear", ())
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_app_branding() -> Value {
    json!({
        "baseName": "Appz Studio",
        "stageLabel": "Dev",
        "displayName": "Appz Studio (Dev)"
    })
}

#[tauri::command]
pub fn reveal_window(app: AppHandle) -> Result<(), String> {
    let window = app
        .get_webview_window("main")
        .ok_or("main window missing")?;
    window.show().map_err(|e| e.to_string())?;
    window.unminimize().map_err(|e| e.to_string())?;
    window.set_focus().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn sync_html_fullscreen(app: AppHandle, fullscreen: bool) -> Result<(), String> {
    let window = app
        .get_webview_window("main")
        .ok_or("main window missing")?;
    window.set_fullscreen(fullscreen).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_window_fullscreen_state(app: AppHandle) -> bool {
    app.get_webview_window("main")
        .and_then(|window| window.is_fullscreen().ok())
        .unwrap_or(false)
}

#[tauri::command]
pub fn get_window_zoom_factor() -> f64 {
    1.0
}

#[tauri::command]
pub fn pick_folder(app: AppHandle) -> Option<String> {
    app.dialog()
        .file()
        .blocking_pick_folder()
        .map(|path| path.to_string())
}

#[tauri::command]
pub fn pick_project_favicon(app: AppHandle) -> Option<String> {
    app.dialog()
        .file()
        .blocking_pick_file()
        .map(|path| path.to_string())
}

#[tauri::command]
pub fn pick_theme_files(app: AppHandle) -> Vec<String> {
    app.dialog()
        .file()
        .blocking_pick_files()
        .unwrap_or_default()
        .iter()
        .map(|path| path.to_string())
        .collect()
}

/// Links handed to the system browser or mail app. Anything else, such as `file:` or another
/// app's protocol, is refused rather than passed to the operating system shell.
const EXTERNAL_SCHEMES: [&str; 3] = ["http", "https", "mailto"];

pub fn external_url(url: &str) -> Option<tauri::Url> {
    tauri::Url::parse(url)
        .ok()
        .filter(|url| EXTERNAL_SCHEMES.contains(&url.scheme()))
}

#[tauri::command]
#[expect(
    deprecated,
    reason = "shell opener is sufficient for this migration slice"
)]
pub fn open_external(app: AppHandle, url: String) -> bool {
    external_url(&url).is_some_and(|url| app.shell().open(url.as_str(), None).is_ok())
}

#[tauri::command]
#[expect(
    deprecated,
    reason = "shell opener is sufficient for this migration slice"
)]
pub fn open_system_settings(app: AppHandle, pane: String) -> bool {
    let uri = match pane.as_str() {
        "network" => "ms-settings:network",
        "notifications" => "ms-settings:notifications",
        "privacy" => "ms-settings:privacy",
        "accessibility" => "ms-settings:easeofaccess",
        _ => "ms-settings:",
    };
    app.shell().open(uri, None).is_ok()
}

#[tauri::command]
pub fn show_context_menu(
    _items: Value,
    _position: Option<Value>,
    _source: Option<String>,
) -> Value {
    Value::Null
}

#[tauri::command]
pub fn read_media(_url: String) -> Value {
    Value::Null
}

#[tauri::command]
pub fn probe_remote_editors() -> Vec<String> {
    Vec::new()
}

#[tauri::command]
pub fn paste_as_text() {}

fn desktop_runtime_arch() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        _ => "other",
    }
}

fn idle_update_state() -> Value {
    json!({
        "enabled": false,
        "status": "idle",
        "channel": "latest",
        "currentVersion": env!("CARGO_PKG_VERSION"),
        "hostArch": desktop_runtime_arch(),
        "appArch": desktop_runtime_arch(),
        "runningUnderArm64Translation": false,
        "availableVersion": null,
        "downloadedVersion": null,
        "releaseNotes": [],
        "omittedReleaseCount": 0,
        "downloadPercent": null,
        "checkedAt": null,
        "message": null,
        "errorContext": null,
        "canRetry": false
    })
}

#[tauri::command]
pub fn get_update_state() -> Value {
    idle_update_state()
}

#[tauri::command]
pub fn set_update_channel(_channel: String, _minimum_version: Option<String>) -> Value {
    idle_update_state()
}

#[tauri::command]
pub fn check_for_update() -> Value {
    json!({"state": idle_update_state()})
}

#[tauri::command]
pub fn download_update() -> Value {
    json!({"accepted": false, "completed": false, "state": idle_update_state()})
}

#[tauri::command]
pub fn install_update(_expected_version: Option<String>) -> Value {
    json!({"accepted": false, "completed": false, "state": idle_update_state()})
}

/// Whether the server is started with Tailscale Serve, and on which HTTPS port.
pub(crate) fn tailscale_serve(state: &DesktopState) -> (bool, u16) {
    let saved = &read_store(state)["tailscaleServe"];
    let port = saved["port"]
        .as_u64()
        .and_then(|port| u16::try_from(port).ok())
        .filter(|port| *port != 0);
    (saved["enabled"] == true, port.unwrap_or(443))
}

/// Saves the Serve choice, returning whether the server must restart to apply it.
fn save_tailscale_serve(
    state: &DesktopState,
    input: &TailscaleServeInput,
) -> Result<bool, String> {
    let saved = tailscale_serve(state);
    let port = input.port.filter(|port| *port != 0).unwrap_or(saved.1);
    if saved == (input.enabled, port) {
        return Ok(false);
    }
    let mut store = read_store(state);
    store["tailscaleServe"] = json!({"enabled": input.enabled, "port": port});
    write_store(state, &store)?;
    Ok(true)
}

/// `DesktopServerExposureState`. This app's server only ever listens on loopback.
fn server_exposure_state(state: &DesktopState) -> Value {
    let (enabled, port) = tailscale_serve(state);
    json!({
        "mode": "local-only",
        "endpointUrl": null,
        "advertisedHost": null,
        "tailscaleServeEnabled": enabled,
        "tailscaleServePort": port,
    })
}

#[tauri::command]
pub fn get_server_exposure_state(state: State<'_, DesktopState>) -> Value {
    server_exposure_state(&state)
}

#[derive(serde::Deserialize)]
pub struct TailscaleServeInput {
    enabled: bool,
    port: Option<u16>,
}

#[tauri::command]
pub fn set_tailscale_serve_enabled(
    input: TailscaleServeInput,
    app: AppHandle,
    state: State<'_, DesktopState>,
) -> Result<Value, String> {
    if save_tailscale_serve(&state, &input)? {
        // The server reads this when it starts. Unlike `restart`, this runs the exit handler,
        // which stops the server and so removes the route.
        app.request_restart();
    }
    Ok(server_exposure_state(&state))
}

/// The Tailscale HTTPS endpoint, asked of the bundled server, which holds the Tailscale code.
/// Offered whether or not Serve is on: there is no network-access mode to turn on first.
#[tauri::command]
pub async fn get_advertised_endpoints(app: AppHandle) -> Value {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<DesktopState>();
        let runtime = state.server.lock().ok()?.clone()?;
        let (enabled, port) = tailscale_serve(&state);
        let mut command = std::process::Command::new(runtime.executable?);
        command
            .arg("__tailscale-endpoints")
            .arg(&runtime.http_base_url)
            .arg(port.to_string())
            .arg(enabled.to_string())
            .stdin(std::process::Stdio::null());
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000);
        serde_json::from_slice(&command.output().ok()?.stdout).ok()
    })
    .await
    .ok()
    .flatten()
    .unwrap_or_else(|| json!([]))
}

#[tauri::command]
pub fn get_wsl_state() -> Value {
    json!({"available":false,"enabled":false,"distro":null,"wslOnly":false})
}

#[tauri::command]
pub fn get_snap_shot_state() -> Value {
    json!({"status":"unsupported","pending":[],"shortcut":null,"shortcutSuppressed":false})
}

#[tauri::command]
pub fn request_snap_shot_permissions(_include_accessibility: bool) {}

#[tauri::command]
pub fn get_cli_command_state() -> Value {
    json!({
        "supported": false,
        "installedPath": null,
        "onPath": false,
        "launcherPath": null
    })
}

#[tauri::command]
pub fn bridge_preview_noop() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::{
        TailscaleServeInput, external_url, read_store, save_tailscale_serve, server_exposure_state,
        tailscale_serve, write_store,
    };
    use crate::DesktopState;
    use serde_json::json;
    use std::sync::Mutex;

    fn test_state(home: std::path::PathBuf) -> DesktopState {
        DesktopState {
            home,
            sidecar: Mutex::new(None),
            server: Mutex::new(None),
            store_cache: Mutex::new(None),
            bearer_cache: Mutex::new(None),
        }
    }

    #[test]
    fn store_cache_serves_reads_without_rereading_disk() {
        let dir = std::env::temp_dir().join(format!("t3-bridge-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state = test_state(dir.clone());
        write_store(&state, &json!({ "clientSettings": { "theme": "dark" } })).expect("write");
        std::fs::remove_file(dir.join("tauri-client-settings.json")).expect("remove");
        let cached = read_store(&state);
        assert_eq!(cached["clientSettings"]["theme"], "dark");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tailscale_serve_is_saved_and_restarts_the_server_only_on_a_change() {
        let dir = std::env::temp_dir().join(format!("t3-bridge-serve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state = test_state(dir.clone());
        assert_eq!(
            server_exposure_state(&state),
            json!({"mode":"local-only","endpointUrl":null,"advertisedHost":null,
                "tailscaleServeEnabled":false,"tailscaleServePort":443})
        );
        let set = |enabled, port| {
            save_tailscale_serve(&state, &TailscaleServeInput { enabled, port }).expect("save")
        };
        assert!(!set(false, None));
        assert!(set(true, Some(8443)));
        assert!(!set(true, Some(8443)));
        // Without a port, and with port 0, the saved one stays.
        assert!(!set(true, Some(0)));
        assert!(set(false, None));
        assert_eq!(tailscale_serve(&test_state(dir.clone())), (false, 8443));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn external_url_accepts_browser_and_mail_links() {
        for url in [
            "https://t3.codes/docs",
            "http://example.com",
            "mailto:hi@example.com",
        ] {
            assert!(external_url(url).is_some(), "{url}");
        }
    }

    #[test]
    fn external_url_refuses_local_files_and_app_protocols() {
        for url in [
            "file:///C:/Windows/System32/calc.exe",
            "ms-settings:network",
            "vscode://file/C:/x",
            "javascript:alert(1)",
            "not a url",
        ] {
            assert!(external_url(url).is_none(), "{url}");
        }
    }
}
