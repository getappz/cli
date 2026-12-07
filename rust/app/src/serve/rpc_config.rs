use super::{Path, SystemTime, Value, env, fs, json};
use chrono::{DateTime, SecondsFormat, Utc};
use std::sync::Mutex;

static SETTINGS_WRITE: Mutex<()> = Mutex::new(());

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
    let mut saved = fs::read_to_string(dir.join("settings.json"))
        .ok()
        .and_then(|text| crate::theme_cli::parse_settings(&text))
        .unwrap_or_else(|| json!({}));
    let _ = crate::project_scripts::apply_policy(&mut saved);
    client_settings(&saved)
}

fn client_settings(saved: &Value) -> Value {
    // Send only allowlisted settings to clients so saved secrets stay on disk.
    let mut settings = json!({
        "workflowsEnabled": saved["workflowsEnabled"].as_bool().unwrap_or(false),
        "linkedEnvironmentsEnabled": saved["linkedEnvironmentsEnabled"].as_bool().unwrap_or(false),
        "addProjectBaseDirectory": saved["addProjectBaseDirectory"].as_str().unwrap_or_default().trim(),
    });
    crate::project_scripts::expose(saved, &mut settings);
    for key in [
        "usageHistoryRetentionDays",
        "usagePriceOverrides",
        "usageModelAliases",
        "usageModelFilter",
    ] {
        if let Some(value) = saved.get(key) {
            settings[key] = value.clone();
        }
    }
    settings
}

fn settings_error(dir: &Path, operation: &str) -> Value {
    json!({"_tag":"ServerSettingsError","operation":operation,"settingsPath":dir.join("settings.json")})
}

fn edit_settings(
    dir: &Path,
    managed_setting: &str,
    authorized: impl Fn() -> bool,
    update: impl Fn(&mut Value) -> Result<(), Value>,
) -> Result<Value, Value> {
    let path = dir.join("settings.json");
    let error = || settings_error(dir, "write-file");
    let _saving = SETTINGS_WRITE.lock().unwrap_or_else(|e| e.into_inner());
    // The standalone server does not yet evaluate per-setting policy locks.
    if !matches!(crate::policy_cli::installed_policy(), Ok(None)) {
        let mut error = settings_error(dir, "write-managed-setting");
        error["managedSetting"] = managed_setting.into();
        return Err(error);
    }
    let read = || match fs::read_to_string(&path) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e),
    };
    for _ in 0..5 {
        let before = read().map_err(|_| error())?;
        let mut settings = crate::theme_cli::parse_settings(&before).ok_or_else(error)?;
        update(&mut settings)?;
        let bytes = serde_json::to_vec_pretty(&settings).map_err(|_| error())?;
        if read().map_err(|_| error())? != before {
            continue;
        }
        if !authorized() {
            return Err(error());
        }
        let target = if fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_symlink()) {
            fs::canonicalize(&path).map_err(|_| error())?
        } else {
            path.clone()
        };
        crate::theme_cli::atomic(&target, &bytes).map_err(|_| error())?;
        return Ok(client_settings(&settings));
    }
    Err(error())
}

pub(super) fn save_settings(
    dir: &Path,
    payload: &Value,
    authorized: impl Fn() -> bool,
) -> Result<Value, Value> {
    let error = || settings_error(dir, "normalize");
    let patch = payload["patch"].as_object().ok_or_else(error)?;
    if payload.get("providerInstanceMutation").is_some() {
        return Err(error());
    }
    let Some(first_key) = patch.keys().next() else {
        return Ok(settings(dir));
    };
    edit_settings(dir, first_key, authorized, |settings| {
        // An older client may send both maps. Apply its canonical entry last.
        for (key, value) in patch.iter().filter(|(key, _)| *key != "projectSettingsOverrides") {
            match key.as_str() {
                "addProjectBaseDirectory" => {
                    settings[key] = value.as_str().ok_or_else(error)?.trim().into();
                }
                "workflowsEnabled" | "linkedEnvironmentsEnabled" if value.is_boolean() => {
                    settings[key] = value.clone();
                }
                "usageHistoryRetentionDays"
                    if value == "unlimited"
                        || value
                            .as_u64()
                            .is_some_and(|days| (1..=9_007_199_254_740_991).contains(&days)) =>
                {
                    settings[key] = value.clone();
                }
                "usageModelAliases" | "usagePriceOverrides" => {
                    let entries = value.as_object().ok_or_else(error)?;
                    let entry = settings
                        .as_object_mut()
                        .ok_or_else(error)?
                        .entry(key.clone());
                    let saved = entry
                        .or_insert_with(|| json!({}))
                        .as_object_mut()
                        .ok_or_else(error)?;
                    for (model, value) in entries {
                        if model.is_empty() || model.trim() != model {
                            return Err(error());
                        }
                        if value.is_null() {
                            saved.remove(model);
                        } else {
                            let valid = if key == "usageModelAliases" {
                                value
                                    .as_str()
                                    .is_some_and(|alias| !alias.is_empty() && alias.trim() == alias)
                            } else {
                                usage_price(value)
                            };
                            if !valid {
                                return Err(error());
                            }
                            saved.insert(model.clone(), value.clone());
                        }
                    }
                }
                "defaultProjectScripts" | "projectScriptOverrides" => {
                    crate::project_scripts::patch(settings, key, value).ok_or_else(error)?;
                }
                // shortcut: only settings the standalone server already reads are writable.
                _ => return Err(error()),
            }
        }
        if let Some(value) = patch.get("projectSettingsOverrides") {
            crate::project_scripts::patch(settings, "projectSettingsOverrides", value).ok_or_else(error)?;
        }
        Ok(())
    })
}

fn usage_price(value: &Value) -> bool {
    const REQUIRED: [&str; 2] = ["inputCostPerMillionTokens", "outputCostPerMillionTokens"];
    const OPTIONAL: [&str; 2] = [
        "cacheReadCostPerMillionTokens",
        "cacheWriteCostPerMillionTokens",
    ];
    value.as_object().is_some_and(|rates| {
        REQUIRED.iter().all(|key| rates.contains_key(*key))
            && rates.iter().all(|(key, value)| {
                (REQUIRED.contains(&key.as_str()) || OPTIONAL.contains(&key.as_str()))
                    && value
                        .as_f64()
                        .is_some_and(|rate| rate.is_finite() && rate >= 0.0)
            })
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
