use std::{env, path::PathBuf, sync::Mutex};
use tauri::{
    Manager, RunEvent, Url, WebviewUrl, WebviewWindowBuilder, WindowEvent, ipc::CapabilityBuilder,
};

mod activation;
mod bridge;
mod diagnostics;
#[cfg(windows)]
mod native_preview;
mod preview;
#[cfg(windows)]
mod preview_relay;
mod project_view;
mod sidecar;
mod tray;

pub struct DesktopState {
    pub home: PathBuf,
    pub sidecar: Mutex<Option<std::process::Child>>,
    pub server: Mutex<Option<sidecar::ServerRuntime>>,
    pub store_cache: Mutex<Option<serde_json::Value>>,
    pub bearer_cache: Mutex<Option<String>>,
}

fn home_dir() -> PathBuf {
    for key in ["APPZ_HOME", "T3CODE_HOME"] {
        if let Ok(value) = env::var(key) {
            if !value.trim().is_empty() {
                return PathBuf::from(value.trim());
            }
        }
    }
    #[cfg(windows)]
    {
        if let Ok(value) = env::var("USERPROFILE") {
            return PathBuf::from(value).join(".appz");
        }
    }
    #[cfg(not(windows))]
    {
        if let Ok(value) = env::var("HOME") {
            return PathBuf::from(value).join(".appz");
        }
    }
    PathBuf::from(".appz")
}

/// The main window holds the bootstrap token and full bridge access, so it may only show the
/// sidecar's own pages (or the bundled fallback page when no sidecar started).
fn navigation_allowed(sidecar: Option<&Url>, target: &Url) -> bool {
    match sidecar {
        Some(sidecar) => target.origin() == sidecar.origin(),
        None => target.scheme() == "tauri" || target.host_str() == Some("tauri.localhost"),
    }
}

/// `capabilities/default.json` covers the bundled app only. The sidecar picks a free port at
/// launch, so its origin gets the same permissions here instead of every `127.0.0.1` port.
fn sidecar_capability(origin: &Url) -> CapabilityBuilder {
    let default: serde_json::Value =
        serde_json::from_str(include_str!("../capabilities/default.json"))
            .expect("capabilities/default.json");
    let permissions = default["permissions"].as_array().into_iter().flatten();
    permissions
        .filter_map(|permission| permission.as_str())
        .fold(
            CapabilityBuilder::new("desktop-sidecar")
                .local(false)
                .remote(format!("{}/*", origin.origin().ascii_serialization()))
                .window("main"),
            CapabilityBuilder::permission,
        )
}

#[cfg(test)]
mod tests {
    use super::navigation_allowed;
    use tauri::Url;

    fn url(value: &str) -> Url {
        value.parse().expect("test url")
    }

    #[test]
    fn main_window_stays_on_the_sidecar_origin() {
        let sidecar = url("http://127.0.0.1:58418/");
        assert!(navigation_allowed(
            Some(&sidecar),
            &url("http://127.0.0.1:58418/pair")
        ));
        assert!(navigation_allowed(
            Some(&sidecar),
            &url("http://127.0.0.1:58418/#/draft/x")
        ));
        assert!(!navigation_allowed(
            Some(&sidecar),
            &url("http://127.0.0.1:3000/")
        ));
        assert!(!navigation_allowed(
            Some(&sidecar),
            &url("http://localhost:58418/")
        ));
        assert!(!navigation_allowed(
            Some(&sidecar),
            &url("https://example.com/")
        ));
        assert!(!navigation_allowed(Some(&sidecar), &url("file:///C:/")));
    }

    #[test]
    fn without_a_sidecar_only_bundled_pages_load() {
        assert!(navigation_allowed(
            None,
            &url("http://tauri.localhost/index.html")
        ));
        assert!(navigation_allowed(
            None,
            &url("tauri://localhost/index.html")
        ));
        assert!(!navigation_allowed(None, &url("http://127.0.0.1:3000/")));
        assert!(!navigation_allowed(None, &url("https://example.com/")));
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    diagnostics::mark_started();
    let home = home_dir();
    let activation = activation::Activation::new();
    let invoke: fn(tauri::ipc::Invoke<tauri::Wry>) -> bool = tauri::generate_handler![
        bridge::get_client_settings,
        bridge::set_client_settings,
        bridge::get_connection_catalog,
        bridge::set_connection_catalog,
        bridge::get_local_environment_bearer_token,
        bridge::get_local_environment_enabled,
        bridge::set_local_environment_enabled,
        bridge::get_local_environment_bootstraps,
        bridge::get_host_environment_id,
        bridge::get_database_migration_progress,
        bridge::get_relay_telemetry_enabled,
        bridge::set_notification_badge,
        bridge::get_app_branding,
        bridge::reveal_window,
        bridge::sync_html_fullscreen,
        bridge::get_window_fullscreen_state,
        bridge::get_window_zoom_factor,
        bridge::pick_folder,
        bridge::pick_project_favicon,
        bridge::pick_theme_files,
        bridge::open_external,
        bridge::open_system_settings,
        bridge::show_context_menu,
        bridge::read_media,
        bridge::probe_remote_editors,
        bridge::paste_as_text,
        bridge::get_update_state,
        bridge::set_update_channel,
        bridge::check_for_update,
        bridge::download_update,
        bridge::install_update,
        bridge::get_server_exposure_state,
        bridge::set_tailscale_serve_enabled,
        bridge::get_advertised_endpoints,
        bridge::get_wsl_state,
        bridge::get_snap_shot_state,
        bridge::request_snap_shot_permissions,
        bridge::get_cli_command_state,
        bridge::bridge_preview_noop,
        preview::preview_get_config,
        preview::preview_create_tab,
        preview::preview_register_webview,
        preview::preview_spa_state,
        preview::preview_set_bounds_by_webcontents,
        preview::preview_navigate_by_webcontents,
        preview::preview_reload_by_webcontents,
        preview::preview_go_back_by_webcontents,
        preview::preview_go_forward_by_webcontents,
        preview::preview_navigate,
        preview::preview_close_tab,
        preview::preview_set_shown,
        preview::preview_go_back,
        preview::preview_go_forward,
        preview::preview_refresh,
        preview::preview_stop_loading,
        preview::preview_zoom_in,
        preview::preview_zoom_out,
        preview::preview_reset_zoom,
        preview::preview_set_zoom_factor,
        preview::preview_hard_reload,
        preview::preview_set_color_scheme,
        preview::preview_set_audio_muted,
        preview::preview_find_in_page,
        preview::preview_stop_find_in_page,
        preview::preview_set_capture_drawn,
        preview::preview_open_devtools,
        preview::preview_clear_cookies,
        preview::preview_clear_cache,
        preview::preview_resolve_tunnel_access,
        preview::preview_set_forwarded_shortcuts,
        preview::preview_set_annotation_theme,
        preview::preview_set_annotation_send_enabled,
        preview::preview_pick_element,
        preview::preview_cancel_pick_element,
        preview::preview_capture_screenshot,
        preview::preview_reveal_artifact,
        preview::preview_copy_artifact,
        preview::preview_start_display_media_capture,
        preview::preview_stop_display_media_capture,
        preview::preview_start_annotation_voice,
        preview::preview_stop_annotation_voice,
        preview::preview_forward_port,
        preview::preview_stop_port_forward,
        preview::preview_list_port_forwards,
        preview::preview_shares_loopback,
        preview::preview_list_browser_import_sources,
        preview::preview_import_browser_cookies,
        preview::preview_picture_in_picture_open,
        preview::preview_picture_in_picture_close,
        preview::preview_recording_start,
        preview::preview_recording_stop,
        preview::preview_recording_save,
        preview::preview_read_artifact,
        preview::preview_annotation_voice_update,
        activation::activation_set_ready,
        activation::activation_complete,
        activation::activation_status,
        sidecar::sidecar_start,
        sidecar::sidecar_stop,
        sidecar::sidecar_status,
    ];
    let builder = tauri::Builder::default()
        // Must be registered first: a second launch hands off to this process and exits
        // before it spawns its own window or sidecar.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            tray::show_main(app);
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_shell::init())
        .register_uri_scheme_protocol(diagnostics::SCHEME, diagnostics::handle)
        .manage(project_view::Session::new())
        .register_asynchronous_uri_scheme_protocol(project_view::SCHEME, project_view::protocol)
        .on_menu_event(project_view::on_menu)
        .manage(DesktopState {
            home: home.clone(),
            sidecar: Mutex::new(None),
            server: Mutex::new(None),
            store_cache: Mutex::new(None),
            bearer_cache: Mutex::new(None),
        })
        .manage(preview::PreviewState::default())
        .manage(activation.clone());
    #[cfg(windows)]
    let builder = builder
        .manage(preview_relay::RelayState::default())
        .manage(native_preview::Gates::default());
    builder
        .invoke_handler(move |request| {
            // The Design preview shows the user's own app, which must not reach T3 commands.
            if request.message.webview().label() == project_view::PREVIEW {
                request
                    .resolver
                    .reject("T3 commands are unavailable in Design preview.");
                return true;
            }
            invoke(request)
        })
        .setup(move |app| {
            let runtime = sidecar::start_blocking(app.handle(), &home);
            let url = runtime
                .as_ref()
                .and_then(|runtime| runtime.http_base_url.parse::<tauri::Url>().ok());
            if let Some(url) = &url {
                app.add_capability(sidecar_capability(url))?;
            }
            app.add_capability(
                CapabilityBuilder::new("preview-guest")
                    .local(false)
                    .remote("http://*/*".into())
                    .remote("https://*/*".into())
                    .webview("pv-*")
                    .permission("allow-preview-spa-state"),
            )?;
            let webview_url = match &url {
                Some(url) => WebviewUrl::External(url.clone()),
                None => WebviewUrl::App("index.html".into()),
            };
            let handle = app.handle().clone();
            let on_navigation = move |target: &Url| {
                let allowed = navigation_allowed(url.as_ref(), target);
                if !allowed {
                    // Links leaving the app open in the system browser (if their scheme is safe).
                    bridge::open_external(handle.clone(), target.to_string());
                }
                allowed
            };
            let mut init_script = String::new();
            if let Some(runtime) = &runtime {
                init_script.push_str(&format!(
                    "window.__T3_BOOTSTRAPS__ = {};\n",
                    serde_json::to_string(&vec![runtime.bootstrap()]).expect("bootstrap json")
                ));
                init_script.push_str(&format!(
                    "window.__T3_NATIVE_SERVER__ = {};\n",
                    serde_json::to_string(&runtime.http_base_url).expect("server URL")
                ));
                init_script.push_str("window.__T3_DESKTOP_MANAGED__ = true;\n");
                if runtime.preview_relay {
                    init_script.push_str("window.__T3_TAURI_PREVIEW_RELAY__ = true;\n");
                }
                init_script.push_str("try{localStorage.setItem('t3code:desktop.localEnvironmentEnabled.v1','1');}catch{}\n");
            }
            init_script.push_str(include_str!("bridge/init.js"));
            let window = WebviewWindowBuilder::new(app, "main", webview_url)
                .title("Appz Studio")
                .inner_size(1440.0, 900.0)
                .min_inner_size(720.0, 480.0)
                .center()
                .initialization_script(init_script)
                .on_navigation(on_navigation)
                .build()
                .expect("main window");
            let _ = window.set_focus();
            project_view::install_menu(app.handle())?;
            tray::setup(app.handle())?;
            activation.attach(app.handle().clone());
            activation.start(&home);
            Ok(())
        })
        // Closing the main window hides it to the tray; "Quit" in the tray menu exits.
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                if window.label() == "main" {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building t3 code tauri application")
        .run(|app, event| {
            if let RunEvent::Exit = event {
                let state = app.state::<DesktopState>();
                let child = state.sidecar.lock().ok().and_then(|mut guard| guard.take());
                if let Some(child) = child {
                    sidecar::stop_server(child);
                }
            }
        });
}
