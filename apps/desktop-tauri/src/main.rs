#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--attach")
    {
        return t3_native_http::run_attached();
    }
    t3_desktop_tauri_lib::run();
    Ok(())
}
