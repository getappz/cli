use std::{env, path::PathBuf, sync::Mutex};
use tauri::{WebviewUrl, WebviewWindowBuilder};

mod activation;
mod bridge;
mod project_view;
mod sidecar;

pub struct DesktopState {
    pub home: PathBuf,
    pub sidecar: Mutex<Option<std::process::Child>>,
    pub server: Mutex<Option<sidecar::ServerRuntime>>,
}

fn home_dir() -> PathBuf {
    if let Ok(value) = env::var("T3CODE_HOME") {
        if !value.trim().is_empty() {
            return PathBuf::from(value.trim());
        }
    }
    #[cfg(windows)]
    {
        if let Ok(value) = env::var("USERPROFILE") {
            return PathBuf::from(value).join(".t3");
        }
    }
    #[cfg(not(windows))]
    {
        if let Ok(value) = env::var("HOME") {
            return PathBuf::from(value).join(".t3");
        }
    }
    PathBuf::from(".t3")
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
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
        bridge::get_wsl_state,
        bridge::get_snap_shot_state,
        bridge::request_snap_shot_permissions,
        bridge::get_cli_command_state,
        bridge::bridge_preview_noop,
        activation::activation_set_ready,
        activation::activation_complete,
        activation::activation_status,
        sidecar::sidecar_start,
        sidecar::sidecar_stop,
        sidecar::sidecar_status,
    ];
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_shell::init())
        .manage(project_view::Session::new())
        .register_asynchronous_uri_scheme_protocol(project_view::SCHEME, project_view::protocol)
        .on_menu_event(project_view::on_menu)
        .manage(DesktopState {
            home: home.clone(),
            sidecar: Mutex::new(None),
            server: Mutex::new(None),
        })
        .manage(activation.clone())
        .invoke_handler(move |request| {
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
            let webview_url = match url {
                Some(url) => WebviewUrl::External(url),
                None => WebviewUrl::App("index.html".into()),
            };
            let mut init_script = String::new();
            if let Some(runtime) = &runtime {
                if runtime.native_rust {
                    init_script.push_str(&format!(
                        "window.__T3_NATIVE_SERVER__ = {};\n",
                        serde_json::to_string(&runtime.http_base_url).expect("server URL")
                    ));
                }
                init_script.push_str(&format!(
                    "window.__T3_BOOTSTRAPS__ = {};\n",
                    serde_json::to_string(&vec![runtime.bootstrap()]).expect("bootstrap json")
                ));
            }
            init_script.push_str(include_str!("bridge/init.js"));
            let window = WebviewWindowBuilder::new(app, "main", webview_url)
                .title("T3 Code")
                .inner_size(1440.0, 900.0)
                .min_inner_size(720.0, 480.0)
                .center()
                .initialization_script(init_script)
                .build()
                .expect("main window");
            project_view::install_menu(app.handle())?;
            let _ = window.set_focus();
            activation.attach(app.handle().clone());
            activation.start(&home);
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running t3 code tauri application");
}
