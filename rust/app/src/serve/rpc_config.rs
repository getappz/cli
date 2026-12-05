use super::{Path, SystemTime, Value, env, fs, json};
use chrono::{DateTime, SecondsFormat, Utc};

pub(super) fn base(dir: &Path, environment: &Value, auth: &Value) -> std::io::Result<Value> {
    Ok(json!({
        "environment": environment,
        "auth": auth,
        "cwd": env::current_dir()?,
        "keybindingsConfigPath": dir.join("keybindings.json"),
        "keybindings": [],
        "issues": [],
        "providers": [],
        "availableEditors": [],
        "observability": {
            "logsDirectoryPath": dir.join("logs"),
            "localTracingEnabled": false,
            "otlpTracesEnabled": false,
            "otlpMetricsEnabled": false,
            "otlpLogsEnabled": false,
        },
    }))
}

pub(super) fn settings(dir: &Path) -> Value {
    let saved = fs::read_to_string(dir.join("settings.json"))
        .ok()
        .and_then(|text| crate::theme_cli::parse_settings(&text))
        .unwrap_or_default();
    // shortcut: expose only supported booleans until the full secret-redacting settings port.
    json!({
        "workflowsEnabled": saved["workflowsEnabled"].as_bool().unwrap_or(false),
        "linkedEnvironmentsEnabled": saved["linkedEnvironmentsEnabled"].as_bool().unwrap_or(false),
    })
}

pub(super) fn server_time() -> String {
    DateTime::<Utc>::from(SystemTime::now()).to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub(super) fn snapshot(base: &Value, settings: Value) -> Value {
    let mut config = base.clone();
    config["settings"] = settings;
    config["serverTime"] = server_time().into();
    config
}
