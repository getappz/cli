use super::{Path, SystemTime, Value, env, fs, json};
use chrono::{DateTime, SecondsFormat, Utc};

pub(super) fn base(
    dir: &Path,
    environment: &Value,
    auth: &Value,
    providers_enabled: bool,
) -> std::io::Result<Value> {
    Ok(json!({
        "environment": environment,
        "auth": auth,
        "cwd": env::current_dir()?,
        "keybindingsConfigPath": dir.join("keybindings.json"),
        "keybindings": [],
        "issues": [],
        "providers": if providers_enabled { crate::provider_jobs::catalog(dir, &server_time()) } else { Vec::new() },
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

pub(super) fn snapshot(base: &Value, mut settings: Value) -> Value {
    let instances = base["providers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|provider| {
            let id = provider["instanceId"].as_str()?;
            // The picker rebuilds custom rows from settings so a stale catalog cannot restore them.
            let models: Vec<_> = provider["models"]
                .as_array()?
                .iter()
                .filter(|model| model["isCustom"] == true)
                .map(|model| json!({"slug":model["slug"],"name":model["name"]}))
                .collect();
            (!models.is_empty()).then(|| {
                (
                    id.to_owned(),
                    json!({
                        "driver":provider["driver"],"config":{"customModels":models}
                    }),
                )
            })
        })
        .collect::<serde_json::Map<String, Value>>();
    settings["providerInstances"] = Value::Object(instances);
    let mut config = base.clone();
    config["settings"] = settings;
    config["serverTime"] = server_time().into();
    config
}
