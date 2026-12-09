use tauri::{
    AppHandle, Manager,
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
};

const MENU_SHOW: &str = "tray-show";
const MENU_DIAGNOSTICS: &str = "tray-diagnostics";
const MENU_QUIT: &str = "tray-quit";

/// Brings the main window back from the tray (or from behind other windows).
pub fn show_main(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

/// Tray icon: left click restores the window, right click opens a menu whose
/// "Quit" entry is the only way to actually exit (closing the window hides it).
pub fn setup(app: &AppHandle) -> tauri::Result<()> {
    let show = MenuItem::with_id(app, MENU_SHOW, "Show Appz Studio", true, None::<&str>)?;
    let diagnostics = MenuItem::with_id(app, MENU_DIAGNOSTICS, "Diagnostics…", true, None::<&str>)?;
    let separator = PredefinedMenuItem::separator(app)?;
    let quit = MenuItem::with_id(app, MENU_QUIT, "Quit Appz Studio", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &diagnostics, &separator, &quit])?;

    let mut builder = TrayIconBuilder::with_id("main")
        .tooltip("Appz Studio")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            MENU_SHOW => show_main(app),
            MENU_DIAGNOSTICS => crate::diagnostics::open(app),
            MENU_QUIT => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    builder.build(app)?;
    Ok(())
}
