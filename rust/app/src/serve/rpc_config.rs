use super::{Path, SystemTime, Value, env, fs, json, limit_sources};
use crate::model_selection::{DEFAULT_MODEL_SELECTION, normalize_default};
use crate::project_scripts::{WORKTREE_SETTINGS, normalize_worktree_setting};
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
        // Placeholders that keep the field order; `snapshot` fills them from `state`.
        "keybindings": [],
        "issues": [],
        "providers": if providers_enabled { crate::provider_jobs::catalog(dir, &server_time()) } else { Vec::new() },
        "availableEditors": [],
        "observability": {
            "logsDirectoryPath": crate::observability::logs_dir(dir),
            "localTracingEnabled": crate::observability::enabled(),
            "otlpTracesEnabled": false,
            "otlpMetricsEnabled": false,
            "otlpLogsEnabled": false,
        },
    }))
}

pub(super) fn state(dir: &Path, diagnostics: bool) -> Value {
    let mut saved = fs::read_to_string(dir.join("settings.json"))
        .ok()
        .and_then(|text| crate::theme_cli::parse_settings(&text))
        .unwrap_or_else(|| json!({}));
    let _ = crate::project_scripts::apply_policy(&mut saved);
    let settings = client_settings(&saved);
    let providers = super::usage::client_providers(dir, &saved, &settings, diagnostics);
    let (keybindings, issues) = super::keybindings::load(dir);
    json!({"settings":settings,"providers":providers,"keybindings":keybindings,"issues":issues,
        "editors":super::editors::config()})
}

pub(super) fn client_settings(saved: &Value) -> Value {
    // Send only allowlisted settings to clients so saved secrets and provider config stay on disk.
    let mut settings = json!({
        "workflowsEnabled": saved["workflowsEnabled"].as_bool().unwrap_or(false),
        "linkedEnvironmentsEnabled": saved["linkedEnvironmentsEnabled"].as_bool().unwrap_or(false),
        "addProjectBaseDirectory": saved["addProjectBaseDirectory"].as_str().unwrap_or_default().trim(),
        "providerInstances": super::usage::client_instances(saved),
        "usageLimitSources": super::limit_sources::client_settings(saved),
    });
    crate::project_scripts::expose(saved, &mut settings);
    settings[DEFAULT_MODEL_SELECTION] = normalize_default(&saved[DEFAULT_MODEL_SELECTION]).unwrap_or_default();
    for key in WORKTREE_SETTINGS {
        if let Some(value) = normalize_worktree_setting(key, &saved[key]) {
            settings[key] = value;
        }
    }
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

pub(super) fn settings_error(dir: &Path, operation: &str) -> Value {
    json!({"_tag":"ServerSettingsError","operation":operation,"settingsPath":dir.join("settings.json")})
}

pub(super) fn edit_settings(
    dir: &Path,
    managed_setting: &str,
    authorized: impl Fn() -> bool,
    update: impl Fn(&mut Value) -> Result<(), Value>,
) -> Result<Value, Value> {
    edit_settings_inner(dir, managed_setting, authorized, |settings| {
        update(settings)?;
        Ok(limit_sources::SecretChanges::default())
    })
}

fn edit_settings_inner(
    dir: &Path,
    managed_setting: &str,
    authorized: impl Fn() -> bool,
    update: impl Fn(&mut Value) -> Result<limit_sources::SecretChanges, Value>,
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
        let secrets = update(&mut settings)?;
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
        secrets.commit(&target, &bytes).map_err(|_| error())?;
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
        return Ok(state(dir, false)["settings"].take());
    };
    let _source_lock = patch.contains_key("usageLimitSources").then(limit_sources::lock_settings);
    edit_settings_inner(dir, first_key, authorized, |settings| {
        let mut secrets = limit_sources::SecretChanges::default();
        // An older client may send both maps. Apply its canonical entry last.
        for (key, value) in patch.iter().filter(|(key, _)| *key != "projectSettingsOverrides") {
            match key.as_str() {
                DEFAULT_MODEL_SELECTION => {
                    settings[key] = normalize_default(value).ok_or_else(error)?;
                }
                "addProjectBaseDirectory" => {
                    settings[key] = value.as_str().ok_or_else(error)?.trim().into();
                }
                key if WORKTREE_SETTINGS.contains(&key) => {
                    settings[key] = normalize_worktree_setting(key, value).ok_or_else(error)?;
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
                "usageLimitSources" => {
                    secrets.patch(dir, settings, value).ok_or_else(error)?;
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
        Ok(secrets)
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

pub(super) fn snapshot(dir: &Path, base: &Value, mut state: Value) -> Value {
    let mut config = base.clone();
    // `availableEditors` is followed by the file-manager reveal fields when there are any.
    if let (Some(fields), Some(entries)) = (state["editors"].as_object(), base.as_object()) {
        config = Value::Object(entries.iter().fold(serde_json::Map::new(), |mut map, (key, value)| {
            if key == "availableEditors" {
                map.extend(fields.clone());
            } else {
                map.insert(key.clone(), value.clone());
            }
            map
        }));
    }
    let mut providers = base["providers"].as_array().cloned().unwrap_or_default();
    let mut settings = state["settings"].take();
    for provider in &providers {
        // The picker rebuilds custom rows from settings so a stale catalog cannot restore them.
        let Some(id) = provider["instanceId"].as_str() else { continue };
        let models: Vec<_> = provider["models"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|model| model["isCustom"] == true)
            .map(|model| json!({"slug":model["slug"],"name":model["name"]}))
            .collect();
        if !models.is_empty() {
            let instance = &mut settings["providerInstances"][id];
            if instance["driver"].is_null() {
                instance["driver"] = provider["driver"].clone();
            }
            instance["config"]["customModels"] = json!(models);
        }
    }
    // `base` was built at startup, before any probe had answered. A probe's models come after
    // the custom rows above, which a probe turns into renamed built-ins.
    crate::provider_status::overlay(dir, &mut providers);
    // Usage data belongs to the same instance as its catalog entry, when there is one.
    for usage in state["providers"].take().as_array().into_iter().flatten() {
        match providers.iter_mut().find(|p| p["instanceId"] == usage["instanceId"]) {
            Some(provider) => {
                for key in ["auth", "checkedAt", "usageLimits"] {
                    if let Some(value) = usage.get(key) {
                        provider[key] = value.clone();
                    }
                }
            }
            None => {
                let mut usage = usage.clone();
                if usage.get("auth").is_none() {
                    usage["auth"] = json!({"status":"unknown"});
                }
                providers.push(usage);
            }
        }
    }
    config["providers"] = Value::Array(providers);
    config["settings"] = settings;
    config["keybindings"] = state["keybindings"].take();
    config["issues"] = state["issues"].take();
    config["serverTime"] = server_time().into();
    config
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saving_over_a_non_object_settings_file_is_a_typed_error() {
        let dir = tempfile::tempdir().unwrap();
        for text in ["[]", "\"text\"", "7"] {
            fs::write(dir.path().join("settings.json"), text).unwrap();
            let patch = json!({"patch":{"workflowsEnabled":true}});
            let error = save_settings(dir.path(), &patch, || true).unwrap_err();
            assert_eq!(error["_tag"], "ServerSettingsError", "{text}");
            assert_eq!(
                fs::read_to_string(dir.path().join("settings.json")).unwrap(),
                text
            );
        }
    }
}
