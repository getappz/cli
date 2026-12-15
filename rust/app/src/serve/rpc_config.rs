use super::{Path, SystemTime, Value, env, fs, json, limit_sources};
use crate::mcp_server::mcp_servers::settings as mcp_settings;
use crate::model_selection::{DEFAULT_MODEL_SELECTION, normalize_default};
use crate::project_scripts::{
    LEGACY_OVERRIDES, ProjectDefaults, WORKTREE_SETTINGS, normalize_worktree_setting,
};
use chrono::{DateTime, SecondsFormat, Utc};
use std::sync::OnceLock;

use super::provider_configuration;

const ORDINARY_SETTINGS: &[&str] = &[
    "agentFeedback",
    "autoResumeLimitedThreads",
    "continueThreadsAfterServerUpdate",
    "defaultAutoPull",
    "defaultRuntimeMode",
    "deviceOnboardingCompleted",
    "disabledSkills",
    "enableAgentBrowserAccess",
    "enableAgentDeviceAccess",
    "enableDeviceSupport",
    "enableProviderUpdateChecks",
    "fastWorktreeCheckout",
    "favorites",
    "guestSharingEnabled",
    "keepAwakeWhileAgentsWork",
    "leanCtxWorkspaces",
    "offeredSourceControlProviders",
    "promptSuggestionsEnabled",
    "providerModelPreferences",
    "pullRequestMergeMethod",
    "removeAgentCreditsOnMerge",
    "requireConnectDeviceApproval",
    "responseStreamingMode",
    "reviewGuidesEnabled",
    "sidebarAutoSettleAfterDays",
    "sidebarAutoSettleKeepPullRequests",
    "sidebarAutoSettleOnMerge",
    "simlockDeviceHostsEnabled",
    "snoozeLimitedThreads",
    "snoozePresets",
    "speechAcceleration",
    "speechModelId",
    "speechModelUnloadTimeout",
    "speechProjectCustomWords",
    "workflowSkippedRunsKept",
];

const MERGED_SETTINGS: &[&str] = &[
    "storageCleanup",
    "sourceControlWritingStyle",
    "observability",
];
const MODEL_SETTINGS: &[&str] = &[
    DEFAULT_MODEL_SELECTION,
    "fallbackModelSelection",
    "sourceControlWriterModelSelection",
    "speechPostProcessingModelSelection",
    "reviewGuideModelSelection",
];
const TRIMMED_SETTINGS: &[&str] = &[
    "addProjectBaseDirectory",
    "reviewGuideInstructions",
    "threadTitleInstructions",
    "worktreesDirectory",
];
const BACKGROUND_KEYS: [&str; 4] = [
    "backgroundActivity",
    "backgroundActivityProfile",
    "automaticGitFetchInterval",
    "providerHealthRefreshInterval",
];
const MODEL_PREFERENCE_EDITS: [&str; 4] = [
    "migrateModelPreferences",
    "setModelFavorites",
    "setModelsHidden",
    "setProviderModelOrder",
];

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
        "providers": [],
        "providersEnabled": providers_enabled,
        "availableEditors": [],
        "shellThreadFamilies": true,
        "shellOlderSettled": true,
        "threadLinkMetadata": true,
        "threadFind": true,
        "threadFindProgressive": true,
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
    let saved = effective_saved_settings(dir);
    let settings = client_settings(&saved);
    let providers = super::usage::client_providers(dir, &saved, diagnostics);
    let (keybindings, issues) = super::keybindings::load(dir);
    let mut state = json!({"settings":settings,"providers":providers,"keybindings":keybindings,"issues":issues,
        "editors":super::editors::config()});
    super::tailscale::discovery::add_to(&mut state);
    state
}

pub(crate) fn effective_saved_settings(dir: &Path) -> Value {
    let mut saved = fs::read_to_string(dir.join("settings.json"))
        .ok()
        .and_then(|text| crate::theme_cli::parse_settings(&text))
        .unwrap_or_else(|| json!({}));
    let _ = crate::project_scripts::apply_policy(&mut saved);
    saved
}

pub(crate) fn get_settings(dir: &Path) -> Value {
    client_settings(&effective_saved_settings(dir))
}

fn defaults() -> &'static serde_json::Map<String, Value> {
    static DEFAULTS: OnceLock<serde_json::Map<String, Value>> = OnceLock::new();
    DEFAULTS.get_or_init(|| {
        serde_json::from_str(include_str!("../policy/defaults.json"))
            .expect("embedded server settings defaults")
    })
}

fn parse_idle_compaction_mode(value: &Value) -> Option<&str> {
    value.as_str().filter(|mode| matches!(*mode, "off" | "beforeCacheExpires" | "onReturn"))
}

pub(crate) fn idle_compaction_mode(saved: &Value) -> &str {
    for key in ["idleCompaction", "compactIdleThreads"] {
        if let Some(mode) = parse_idle_compaction_mode(&saved[key]) {
            return mode;
        }
    }
    if saved["compactIdleThreads"] == true {
        "beforeCacheExpires"
    } else {
        "onReturn"
    }
}

fn with_defaults(saved: &Value, mut projected: Value) -> Value {
    let mut settings = serde_json::Map::new();
    for (key, default) in defaults() {
        settings.insert(
            key.clone(),
            projected
                .get_mut(key)
                .map(Value::take)
                .unwrap_or_else(|| default.clone()),
        );
        if key == "compactIdleThreads" {
            settings.insert("idleCompaction".into(), idle_compaction_mode(saved).into());
        }
    }
    for key in ["defaultThreadEnvMode", "usageModelFilter"] {
        if let Some(value) = projected.get_mut(key) {
            settings.insert(key.into(), value.take());
        }
    }
    Value::Object(settings)
}

pub(super) fn client_settings(saved: &Value) -> Value {
    // Send only allowlisted settings to clients so saved secrets and provider config stay on disk.
    let instances: serde_json::Map<String, Value> = saved["providerInstances"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(id, instance)| {
            let driver = provider_slug(&instance["driver"])?;
            let mut projected = json!({"driver": driver});
            for key in ["displayName", "accentColor", "usageAccess"] {
                if let Some(value) = instance[key].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    projected[key] = value.into();
                }
            }
            let enabled = instance["enabled"].as_bool();
            let legacy = instance["config"]["enabled"].as_bool();
            if let Some(enabled) = if legacy == Some(false) { legacy } else { enabled.or(legacy) } {
                projected["enabled"] = enabled.into();
            }
            provider_configuration::project(instance, &mut projected);
            Some((id.clone(), projected))
        })
        .collect();
    let mut settings = json!({
        "workflowsEnabled": saved["workflowsEnabled"].as_bool().unwrap_or(false),
        "linkedEnvironmentsEnabled": saved["linkedEnvironmentsEnabled"].as_bool().unwrap_or(false),
        "addProjectBaseDirectory": saved["addProjectBaseDirectory"].as_str().unwrap_or_default().trim(),
        "ghqCloneLayout": saved["ghqCloneLayout"].as_bool().unwrap_or(false),
        "hideTaggedThreads": saved["hideTaggedThreads"].as_bool().unwrap_or(false),
        "hiddenThreadTags": saved["hiddenThreadTags"].as_array().into_iter().flatten()
            .filter_map(Value::as_str).collect::<Vec<_>>(),
        "providerInstances": instances,
        "secretProviders": super::provider_secret_reference::project(saved),
        "usageLimitSources": limit_sources::client_settings(saved),
        "textGenerators": super::models::client_generators(saved),
        "compactIdleThreads": idle_compaction_mode(saved) == "beforeCacheExpires",
    });
    for key in [
        "defaultTheme",
        "defaultThemeSetAt",
        "defaultAppearance",
        "defaultAppearanceSetAt",
    ] {
        if let Some(value) = saved[key].as_str() {
            settings[key] = value.into();
        }
    }
    crate::project_scripts::expose(saved, &mut settings);
    mcp_settings::expose(saved, &mut settings);
    for &key in ORDINARY_SETTINGS.iter().chain(MERGED_SETTINGS) {
        if let Some(value) = saved
            .get(key)
            .and_then(|value| ordinary_setting(key, value))
        {
            settings[key] = value;
        }
    }
    for &key in MODEL_SETTINGS {
        settings[key] = normalize_default(&saved[key]).unwrap_or_default();
    }
    if let Some(selection) =
        crate::model_selection::normalize(&saved["textGenerationModelSelection"])
    {
        settings["textGenerationModelSelection"] = selection;
    }
    for &key in TRIMMED_SETTINGS {
        if let Some(text) = saved[key].as_str() {
            settings[key] = text.trim().into();
        }
    }
    if let Some(value) = saved.get("defaultThreadEnvMode").and_then(thread_env_mode) {
        settings["defaultThreadEnvMode"] = value;
    }
    if let Some(value) = saved.get("environmentIcon").and_then(environment_icon) {
        settings["environmentIcon"] = value;
    }
    update_background(&mut settings, background_settings(saved, &json!({})));
    if let Some(value) = saved
        .get("worktreeCleanup")
        .and_then(|value| crate::policy_cli::validate_setting("worktreeCleanup", value))
    {
        settings["worktreeCleanup"] = value;
    }
    if let Some(value) = saved.get("previousWorktreesDirectories").and_then(|value| {
        crate::policy_cli::validate_setting("previousWorktreesDirectories", value)
    }) {
        settings["previousWorktreesDirectories"] = value;
    }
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
    with_defaults(saved, settings)
}

fn ordinary_setting(key: &str, value: &Value) -> Option<Value> {
    // The persisted policy schema accepts null for some defaulted fields. The RPC
    // accepts null only for fields whose settings contract allows it.
    if key != "sidebarAutoSettleAfterDays"
        && value.is_null()
        && defaults()
            .get(key)
            .is_some_and(|default| !default.is_null())
    {
        return None;
    }
    if key == "leanCtxWorkspaces"
        && !value.as_array()?.iter().all(|root| root.as_str().is_some_and(|path| Path::new(path).is_absolute()))
    {
        return None;
    }
    if key == "speechAcceleration"
        && !value.as_str().is_some_and(|value| {
            matches!(value, "auto" | "cpu")
                || value
                    .strip_prefix("gpu:")
                    .is_some_and(|id| !id.is_empty() && !id.contains(['\n', '\r']))
        })
    {
        return None;
    }
    let mut normalized = crate::policy_cli::validate_setting(key, value)?;
    if MERGED_SETTINGS.contains(&key) {
        let mut merged = defaults().get(key)?.as_object()?.clone();
        for (field, value) in normalized.as_object_mut()? {
            let default = merged.get(field)?;
            if !default.is_null() && value.is_null() {
                return None;
            }
            if matches!(key, "sourceControlWritingStyle" | "observability")
                && let Some(text) = value.as_str()
            {
                *value = text.trim().into();
            }
            merged.insert(field.clone(), value.take());
        }
        normalized = Value::Object(merged);
    }
    Some(normalized)
}

fn thread_env_mode(value: &Value) -> Option<Value> {
    (value.is_null() || matches!(value.as_str(), Some("local" | "worktree"))).then(|| value.clone())
}

fn environment_icon(value: &Value) -> Option<Value> {
    (value.is_null()
        || matches!(
            value.as_str(),
            Some("server" | "cloud" | "linux" | "desktop" | "laptop" | "mac-mini" | "mac-studio")
        ))
    .then(|| value.clone())
}

fn background_preset(profile: &str) -> Option<Value> {
    let (git, provider, active, idle, low_power, on_battery) = match profile {
        "balanced" => (30_000, 300_000, 30_000, 300_000, true, false),
        "performance" => (15_000, 60_000, 30_000, 120_000, false, false),
        "battery-saver" => (0, 900_000, 60_000, 600_000, true, true),
        _ => return None,
    };
    Some(json!({
        "automaticGitFetchInterval":git, "providerHealthRefreshInterval":provider,
        "hostPowerMonitorActiveInterval":active, "hostPowerMonitorIdleInterval":idle,
        "pauseWhenHostLocked":true, "pauseWhenHostLowPower":low_power,
        "pauseWhenClientLowPower":low_power, "pauseWhenOnBattery":on_battery,
    }))
}

fn background_settings(saved: &Value, patch: &Value) -> Option<(Value, Value)> {
    let current = saved
        .get("backgroundActivity")
        .filter(|value| value.is_object());
    let mut next = current
        .cloned()
        .unwrap_or_else(|| defaults()["backgroundActivity"].clone());
    if current.is_none()
        && BACKGROUND_KEYS[1..]
            .iter()
            .any(|key| saved.get(*key).is_some())
    {
        next = background_settings(&json!({}), saved)?.0;
    }
    if let Some(activity) = patch.get("backgroundActivity") {
        next.as_object_mut()?.extend(activity.as_object()?.clone());
    } else if BACKGROUND_KEYS[1..]
        .iter()
        .any(|key| patch.get(*key).is_some())
    {
        let base = patch
            .get("backgroundActivityProfile")
            .map(Value::as_str)
            .unwrap_or_else(|| {
                let field = if next["profile"] == "custom" {
                    "baseProfile"
                } else {
                    "profile"
                };
                next[field].as_str()
            })?
            .to_owned();
        let intervals: serde_json::Map<_, _> = BACKGROUND_KEYS[2..]
            .iter()
            .filter_map(|key| Some(((*key).to_owned(), patch.get(*key)?.clone())))
            .collect();
        if intervals.is_empty() {
            next = json!({"schemaVersion":1,"profile":base,"overrides":{}});
        } else {
            if next["profile"] != "custom" || patch.get("backgroundActivityProfile").is_some() {
                next["overrides"] = json!({});
            }
            next["profile"] = "custom".into();
            next["baseProfile"] = base.into();
            next["overrides"].as_object_mut()?.extend(intervals);
        }
    }
    let validated = crate::policy_cli::validate_setting("backgroundActivity", &next)?;
    if validated["schemaVersion"] != 1 {
        return None;
    }
    let profile = validated["profile"].as_str()?;
    let base = if profile == "custom" {
        validated["baseProfile"].as_str().unwrap_or("balanced")
    } else {
        profile
    };
    let preset = background_preset(base)?;
    let mut resolved = preset.as_object()?.clone();
    if profile == "custom" {
        for (key, value) in validated["overrides"].as_object()? {
            if !resolved.contains_key(key) || (value.is_number() && value.as_f64()? < 0.0) {
                return None;
            }
            resolved.insert(key.clone(), value.clone());
        }
    }
    let resolved = Value::Object(resolved);
    for profile in [base, "balanced", "performance", "battery-saver"] {
        if background_preset(profile).as_ref() == Some(&resolved) {
            return Some((
                json!({"schemaVersion":1,"profile":profile,"overrides":{}}),
                resolved,
            ));
        }
    }
    let overrides: serde_json::Map<_, _> = resolved
        .as_object()?
        .iter()
        .filter(|(key, value)| preset.get(*key) != Some(*value))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    Some((
        json!({"schemaVersion":1,"profile":"custom","baseProfile":base,"overrides":overrides}),
        resolved,
    ))
}

fn update_background(settings: &mut Value, background: Option<(Value, Value)>) {
    if let Some((activity, mut resolved)) = background {
        settings["backgroundActivityProfile"] = activity
            .get("baseProfile")
            .unwrap_or(&activity["profile"])
            .clone();
        for key in &BACKGROUND_KEYS[2..] {
            settings[*key] = resolved[*key].take();
        }
        settings["backgroundActivity"] = activity;
    }
}

fn worktree_cleanup(settings: &Value, patch: &Value) -> Option<Value> {
    if patch["mode"] != "custom" {
        return crate::policy_cli::validate_setting("worktreeCleanup", patch);
    }
    let storage = ordinary_setting(
        "storageCleanup",
        settings
            .get("storageCleanup")
            .unwrap_or(&defaults()["storageCleanup"]),
    )?;
    let mut rules: serde_json::Map<_, _> = storage
        .as_object()?
        .iter()
        .filter(|(key, _)| key.starts_with("worktree"))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    if let Some(saved) = settings["worktreeCleanup"]["rules"].as_object() {
        rules.extend(saved.clone());
    }
    rules.extend(patch["rules"].as_object()?.clone());
    crate::policy_cli::validate_setting("worktreeCleanup", &json!({"mode":"custom","rules":rules}))
}

pub(super) fn settings_error(dir: &Path, operation: &str) -> Value {
    json!({"_tag":"ServerSettingsError","settingsPath":dir.join("settings.json"),"operation":operation})
}

pub(super) fn provider_slug(value: &Value) -> Option<&str> {
    value.as_str().filter(|slug| {
        slug.len() <= 64
            && slug.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            && slug.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    })
}

fn mutate_provider_instance(
    dir: &Path, settings: &mut Value, mutation: &Value, secrets: &mut limit_sources::SecretChanges,
) -> Result<(), Value> {
    let error = || settings_error(dir, "normalize");
    let id = provider_slug(&mutation["instanceId"]).ok_or_else(error)?;
    if settings.get("providerInstances").is_none() {
        settings["providerInstances"] = json!({});
    }
    let instances = settings["providerInstances"].as_object_mut().ok_or_else(error)?;
    let existing = instances.get(id);
    match mutation["operation"].as_str() {
        Some("create") if existing.is_some() => {
            let mut failure = settings_error(dir, "create-provider-instance");
            failure["providerInstanceId"] = id.into();
            Err(failure)
        }
        Some("create" | "upsert") => {
            let instance = &mutation["instance"];
            let mut updated = provider_instance_envelope(instance).ok_or_else(error)?;
            let previous = existing.filter(|entry| entry["driver"] == updated["driver"]);
            if let Some(entry) = previous {
                for key in ["config", "environment", "usageAccess"] {
                    if instance.get(key).is_none() {
                        if let Some(value) = entry.get(key) {
                            updated[key] = value.clone();
                        }
                    }
                }
            }
            if let Some(config) = instance.get("config") {
                updated["config"] = provider_configuration::write_config(
                    dir, id, updated["driver"].as_str().unwrap(), config,
                    previous.and_then(|entry| entry.get("config")), secrets,
                ).ok_or_else(error)?;
            }
            if let Some(environment) = instance.get("environment") {
                updated["environment"] = provider_configuration::write_environment(
                    dir, id, environment, previous.and_then(|entry| entry.get("environment")), secrets,
                ).ok_or_else(error)?;
            }
            if let Some(existing) = existing {
                provider_configuration::remove_unused(dir, id, existing, &updated, secrets);
            }
            instances.insert(id.into(), updated);
            Ok(())
        }
        Some("remove") => {
            let removed = instances.shift_remove(id);
            if let Some(entry) = &removed {
                provider_configuration::remove_unused(dir, id, entry, &Value::Null, secrets);
            }
            if let Some(entry) = removed {
                if entry["driver"] != id {
                    if let Some(overrides) = settings.get_mut("projectSettingsOverrides").and_then(Value::as_object_mut) {
                        for entry in overrides.values_mut() {
                            if let Some(instances) = entry.get_mut("providerInstances").and_then(Value::as_object_mut) {
                                instances.shift_remove(id);
                            }
                        }
                    }
                }
            }
            Ok(())
        }
        _ => Err(error()),
    }
}

pub(super) fn write_scopes(payload: &Value) -> Vec<&'static str> {
    let patch = &payload["patch"];
    let has_mutation = payload.get("providerInstanceMutation").is_some();
    let (mut settings, mut providers, mut access) = (false, false, false);
    for (key, _) in patch.as_object().into_iter().flatten() {
        match key.as_str() {
            "requireConnectDeviceApproval" | "enablePreviewTunnel" => access = true,
            "providers" | "providerInstances" | "usageLimitSources" | "textGenerators"
            | "secretProviders" | "mcpServers" => providers = true,
            _ => settings = true,
        }
    }
    let overrides = &patch["projectSettingsOverrides"];
    settings |= entries(&patch["secretProviders"]).any(Value::is_null);
    providers |= entries(overrides)
        .flat_map(|entry| entries(&entry["mcpServers"]))
        .any(|server| server.get("transport").is_some())
        || contains_secret_reference(patch);
    let scripts = patch.get("defaultProjectScripts").is_some()
        || entries(&patch["projectScriptOverrides"]).any(|entry| !entry.is_null())
        || entries(overrides).any(|entry| entry.get("defaultProjectScripts").is_some());

    let mut scopes = Vec::new();
    if settings || (!providers && !access && !has_mutation) {
        scopes.push("settings:write");
    }
    if providers {
        scopes.push("providers:manage");
    }
    if access {
        scopes.push("access:write");
    }
    if scripts {
        scopes.push("orchestration:operate");
    }
    if has_mutation && !providers {
        scopes.push("providers:manage");
    }
    scopes
}

fn entries(value: &Value) -> impl Iterator<Item = &Value> {
    value
        .as_object()
        .into_iter()
        .flat_map(serde_json::Map::values)
}

fn contains_secret_reference(value: &Value) -> bool {
    let provider = value["provider"].as_str().is_some_and(|provider| {
        !provider.is_empty()
            && provider.len() <= 64
            && provider.as_bytes()[0].is_ascii_alphanumeric()
            && provider
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    });
    let reference = value["reference"].as_str().is_some_and(|reference| {
        !reference.is_empty()
            && reference.trim() == reference
            && reference.encode_utf16().count() <= 1024
            && !reference.contains(['\r', '\n'])
    });
    (provider && reference)
        || entries(value).any(contains_secret_reference)
        || value
            .as_array()
            .is_some_and(|items| items.iter().any(contains_secret_reference))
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

/// `update` returns the secrets (`secrets/<name>.bin`) to write or remove with the settings.
pub(crate) fn edit_settings_with_secrets(
    dir: &Path,
    managed_setting: &str,
    update: impl Fn(&mut Value) -> Result<Vec<(String, Option<String>)>, ()>,
) -> Result<Value, Value> {
    edit_settings_inner(dir, managed_setting, || true, |settings| {
        let mut secrets = limit_sources::SecretChanges::default();
        for (name, value) in update(settings).map_err(|()| settings_error(dir, "normalize"))? {
            secrets.stage(dir.join("secrets").join(format!("{name}.bin")), value);
        }
        Ok(secrets)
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
    let _saving = provider_configuration::lock_settings();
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
        let before = read().map_err(|_| settings_error(dir, "read-file"))?;
        let mut settings = crate::theme_cli::parse_settings(&before).ok_or_else(|| {
            let mut failure = settings_error(dir, "read-file");
            if serde_json::from_str::<Value>(&before).is_ok_and(|value| !value.is_object()) {
                failure["cause"] = json!({"name":"SchemaError","message":"Expected object"});
            }
            failure
        })?;
        let secrets = update(&mut settings)?;
        let mut bytes = serde_json::to_vec_pretty(&settings).map_err(|_| error())?;
        bytes.push(b'\n');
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

/// Project defaults resolve from Settings once folded, so a project mutation saves them there too.
pub(crate) fn save_project_settings(
    dir: &Path,
    project: &str,
    defaults: Option<ProjectDefaults>,
) -> Result<(), String> {
    let Some(defaults) = defaults else {
        return Ok(());
    };
    // Forgetting a project removes its MCP servers' secrets with them.
    let written = edit_settings_with_secrets(dir, "projectSettingsOverrides", |settings| {
        let before = settings.clone();
        crate::project_scripts::save_project(settings, project, &defaults).ok_or(())?;
        mcp_settings::plan(dir, &before, settings).map_err(drop)
    });
    match defaults {
        // Cleanup after a deletion is best-effort, as in Node.
        ProjectDefaults::Forget => Ok(()),
        ProjectDefaults::Set(_) => written
            .map(drop)
            .map_err(|_| "The project was saved, but its settings could not be written.".into()),
    }
}

/// As Node does when it starts: a deletion's best-effort cleanup can leave overrides behind.
pub(super) fn sweep_project_settings(dir: &Path) -> Result<(), String> {
    let Some(saved) = fs::read_to_string(dir.join("settings.json"))
        .ok()
        .and_then(|text| crate::theme_cli::parse_settings(&text))
    else {
        return Ok(());
    };
    let db = rusqlite::Connection::open_with_flags(
        dir.join("statev2.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .map_err(|e| e.to_string())?;
    let deleted: std::collections::HashMap<String, bool> = db
        .prepare("SELECT project_id, deleted_at IS NOT NULL FROM projection_projects")
        .and_then(|mut query| {
            query
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect()
        })
        .map_err(|e| e.to_string())?;
    let sweep = |settings: &mut Value| {
        let ids: Vec<String> = settings["projectSettingsOverrides"]
            .as_object()
            .map(|overrides| overrides.keys().cloned().collect())
            .unwrap_or_default();
        for id in ids {
            match deleted.get(&id) {
                Some(false) => {}
                Some(true) => {
                    crate::project_scripts::save_project(settings, &id, &ProjectDefaults::Forget);
                }
                None => {
                    if let Some(overrides) = settings["projectSettingsOverrides"].as_object_mut() {
                        overrides.shift_remove(&id);
                    }
                }
            }
        }
    };
    let mut swept = saved.clone();
    sweep(&mut swept);
    if swept == saved {
        return Ok(());
    }
    edit_settings_with_secrets(dir, "projectSettingsOverrides", |settings| {
        let before = settings.clone();
        sweep(settings);
        mcp_settings::plan(dir, &before, settings).map_err(drop)
    })
    .map(drop)
    .map_err(|error| error.to_string())
}

pub(crate) fn save_settings(
    dir: &Path,
    payload: &Value,
    authorized: impl Fn() -> bool,
) -> Result<Value, Value> {
    let error = || settings_error(dir, "normalize");
    let patch = payload["patch"].as_object().ok_or_else(error)?;
    let mutation = payload.get("providerInstanceMutation");
    let first_key = match (patch.keys().next(), mutation) {
        (Some(key), _) => key.as_str(),
        (None, Some(_)) => "providerInstances",
        (None, None) => return Ok(get_settings(dir)),
    };
    let _source_lock = (patch.contains_key("usageLimitSources")
        || patch.contains_key("textGenerators"))
    .then(limit_sources::lock_settings);
    edit_settings_inner(dir, first_key, authorized, |settings| {
        let mut secrets = limit_sources::SecretChanges::default();
        let before = settings.clone();
        // An older client may send both maps. Apply its canonical entry last.
        for (key, value) in patch.iter().filter(|(key, _)| {
            !matches!(key.as_str(), "projectSettingsOverrides" | "worktreeCleanup")
                && !BACKGROUND_KEYS.contains(&key.as_str())
                && !MODEL_PREFERENCE_EDITS.contains(&key.as_str())
        }) {
            match key.as_str() {
                key if MODEL_SETTINGS.contains(&key) => {
                    settings[key] = normalize_default(value).ok_or_else(error)?;
                }
                "textGenerationModelSelection" => {
                    let current = settings.get(key).unwrap_or(&defaults()[key]);
                    settings[key] =
                        edit_text_generation_selection(current, value).ok_or_else(error)?;
                }
                key if TRIMMED_SETTINGS.contains(&key) => {
                    let text = value.as_str().ok_or_else(error)?.trim();
                    if key == "worktreesDirectory" {
                        let previous = settings[key].as_str().unwrap_or_default();
                        if previous != text {
                            let mut directories = settings["previousWorktreesDirectories"]
                                .as_array()
                                .cloned()
                                .unwrap_or_default();
                            directories.retain(|directory| directory != text);
                            if !previous.is_empty()
                                && !directories.iter().any(|dir| dir == previous)
                            {
                                directories.push(previous.into());
                            }
                            settings["previousWorktreesDirectories"] = directories.into();
                        }
                    }
                    settings[key] = text.into();
                }
                "defaultThreadEnvMode" => {
                    settings[key] = thread_env_mode(value).ok_or_else(error)?;
                }
                "environmentIcon" => {
                    settings[key] = environment_icon(value).ok_or_else(error)?;
                }
                "idleCompaction" | "compactIdleThreads" => {
                    if key == "compactIdleThreads" && patch.contains_key("idleCompaction") {
                        continue;
                    }
                    let mode = match (key.as_str(), value.as_str(), value.as_bool()) {
                        (_, Some("off" | "beforeCacheExpires" | "onReturn"), _) => value.clone(),
                        ("compactIdleThreads", _, Some(true)) => "beforeCacheExpires".into(),
                        ("compactIdleThreads", _, Some(false))
                            if idle_compaction_mode(settings) == "off" =>
                        {
                            "off".into()
                        }
                        ("compactIdleThreads", _, Some(false)) => "onReturn".into(),
                        _ => return Err(error()),
                    };
                    settings["idleCompaction"] = mode;
                    settings
                        .as_object_mut()
                        .ok_or_else(error)?
                        .shift_remove("compactIdleThreads");
                }
                key if MERGED_SETTINGS.contains(&key) => {
                    let mut merged = settings[key].as_object().cloned().unwrap_or_default();
                    merged.extend(value.as_object().ok_or_else(error)?.clone());
                    settings[key] =
                        ordinary_setting(key, &Value::Object(merged)).ok_or_else(error)?;
                }
                "offeredSourceControlProviders" => {
                    let mut offered = settings[key].as_object().cloned().unwrap_or_default();
                    let patch = ordinary_setting(key, value).ok_or_else(error)?;
                    offered.extend(patch.as_object().ok_or_else(error)?.clone());
                    settings[key] = Value::Object(offered);
                }
                key if ORDINARY_SETTINGS.contains(&key) => {
                    settings[key] = ordinary_setting(key, value).ok_or_else(error)?;
                }
                key if WORKTREE_SETTINGS.contains(&key) => {
                    settings[key] = normalize_worktree_setting(key, value).ok_or_else(error)?;
                }
                "workflowsEnabled"
                | "linkedEnvironmentsEnabled"
                | "ghqCloneLayout"
                | "hideTaggedThreads"
                    if value.is_boolean() =>
                {
                    settings[key] = value.clone();
                }
                "hiddenThreadTags"
                    if value
                        .as_array()
                        .is_some_and(|tags| tags.iter().all(Value::is_string)) =>
                {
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
                "secretProviders" => {
                    super::provider_secret_reference::patch(settings, value).ok_or_else(error)?;
                }
                "providerInstances" => {
                    let mut instances = serde_json::Map::new();
                    for (id, instance) in value.as_object().ok_or_else(error)? {
                        let id =
                            provider_instance_id(&Value::from(id.as_str())).ok_or_else(error)?;
                        mutate_provider_instance(dir, settings, &json!({
                            "operation":"upsert", "instanceId":id, "instance":instance,
                        }), &mut secrets)?;
                        instances.insert(id.clone(), settings[key][&id].clone());
                    }
                    if let Some(old) = settings[key].as_object() {
                        for (id, entry) in old {
                            if !instances.contains_key(id) && provider_slug(&Value::from(id.as_str())).is_some() {
                                provider_configuration::remove_unused(dir, id, entry, &Value::Null, &mut secrets);
                            }
                        }
                    }
                    settings[key] = Value::Object(instances);
                }
                "mcpServers" => {
                    mcp_settings::patch(settings, value).ok_or_else(error)?;
                }
                "textGenerators" => {
                    super::models::patch_generators(dir, settings, value, &mut secrets)
                        .ok_or_else(error)?;
                }
                "defaultProjectScripts" => {
                    crate::project_scripts::patch(settings, key, value).ok_or_else(error)?;
                }
                key if LEGACY_OVERRIDES.iter().any(|(legacy, _)| *legacy == key) => {
                    let mut entries = value.as_object().ok_or_else(error)?.clone();
                    entries.retain(|id, _| {
                        payload["patch"]["projectSettingsOverrides"]
                            .get(id)
                            .is_none()
                    });
                    crate::project_scripts::patch(settings, key, &Value::Object(entries))
                        .ok_or_else(error)?;
                }
                // shortcut: only settings the standalone server already reads are writable.
                _ => return Err(error()),
            }
        }
        if BACKGROUND_KEYS.iter().any(|key| patch.contains_key(*key)) {
            let background = background_settings(settings, &payload["patch"]).ok_or_else(error)?;
            update_background(settings, Some(background));
        }
        if let Some(value) = patch.get("worktreeCleanup") {
            settings["worktreeCleanup"] = worktree_cleanup(settings, value).ok_or_else(error)?;
        }
        if let Some(value) = patch.get("projectSettingsOverrides") {
            crate::project_scripts::patch(settings, "projectSettingsOverrides", value)
                .ok_or_else(error)?;
        }
        if MODEL_PREFERENCE_EDITS
            .iter()
            .any(|key| patch.contains_key(*key))
        {
            edit_model_preferences(settings, &payload["patch"]).ok_or_else(error)?;
        }
        if let Some(mutation) = mutation {
            mutate_provider_instance(dir, settings, mutation, &mut secrets)?;
        }
        if let Some(providers) = patch.get("secretProviders") {
            super::provider_secret_reference::remove_provider_references(settings, providers);
        }
        for (name, value) in mcp_settings::plan(dir, &before, settings)
            .map_err(|_| settings_error(dir, "write-file"))?
        {
            secrets.stage(dir.join("secrets").join(format!("{name}.bin")), value);
        }
        let idle_compaction = idle_compaction_mode(settings).to_owned();
        settings["idleCompaction"] = idle_compaction.into();
        let saved = settings.as_object_mut().ok_or_else(error)?;
        for key in patch.keys() {
            if defaults()
                .get(key)
                .is_some_and(|default| saved.get(key) == Some(default))
            {
                saved.shift_remove(key);
            }
        }
        Ok(secrets)
    })
}

fn edit_model_preferences(settings: &mut Value, patch: &Value) -> Option<()> {
    let migrate = &patch["migrateModelPreferences"];
    if patch.get("migrateModelPreferences").is_some() {
        migrate.as_object()?;
        for key in ["favorites", "providerModelPreferences"] {
            if let Some(value) = migrate.get(key) {
                let normalized = ordinary_setting(key, value)?;
                if settings[key].is_null() {
                    settings[key] = normalized;
                }
            }
        }
    }
    if let Some(changes) = patch.get("setModelFavorites") {
        let mut favorites = settings["favorites"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        for change in changes.as_array()? {
            let provider = provider_instance_id(&change["provider"])?;
            let model = crate::model_selection::trimmed(&change["model"])?;
            let favorite = json!({"provider":provider,"model":model});
            if change["favorite"].as_bool()? {
                if !favorites.contains(&favorite) {
                    favorites.push(favorite);
                }
            } else {
                favorites.retain(|saved| saved != &favorite);
            }
        }
        settings["favorites"] = favorites.into();
    }
    if let Some(changes) = patch.get("setModelsHidden") {
        for change in changes.as_array()? {
            let provider = provider_instance_id(&change["provider"])?;
            let model = crate::model_selection::trimmed(&change["model"])?;
            let entry = model_preferences(settings, provider)?;
            let hidden = entry["hiddenModels"].as_array_mut()?;
            hidden.retain(|saved| saved != &model);
            if change["hidden"].as_bool()? {
                hidden.push(model.into());
            }
        }
    }
    if let Some(order) = patch.get("setProviderModelOrder") {
        let provider = provider_instance_id(&order["provider"])?;
        let models = order["modelOrder"]
            .as_array()?
            .iter()
            .map(|model| model.as_str().map(str::trim))
            .collect::<Option<Vec<_>>>()?;
        model_preferences(settings, provider)?["modelOrder"] = json!(models);
    }
    Some(())
}

pub(super) fn provider_instance_id(value: &Value) -> Option<String> {
    crate::model_selection::trimmed(value).filter(|id| instance_slug(id))
}

fn edit_text_generation_selection(current: &Value, patch: &Value) -> Option<Value> {
    let mut selection = crate::model_selection::normalize(current)?;
    let patch = patch.as_object()?;
    let replace = patch.contains_key("instanceId") || patch.contains_key("model");
    for key in ["instanceId", "model"] {
        if let Some(value) = patch.get(key) {
            selection[key] = value.clone();
        }
    }
    if replace {
        selection.as_object_mut()?.shift_remove("options");
    }
    if let Some(options) = patch.get("options") {
        if options.as_array()?.is_empty() {
            selection.as_object_mut()?.shift_remove("options");
        } else {
            let mut merged = serde_json::Map::new();
            for option in selection["options"]
                .as_array()
                .into_iter()
                .flatten()
                .chain(options.as_array()?)
            {
                let id = crate::model_selection::trimmed(&option["id"])?;
                merged.insert(id, option["value"].clone());
            }
            selection["options"] = json!(
                merged
                    .into_iter()
                    .map(|(id, value)| json!({"id":id,"value":value}))
                    .collect::<Vec<_>>()
            );
        }
    }
    crate::model_selection::normalize(&selection)
}

fn model_preferences(settings: &mut Value, provider: String) -> Option<&mut Value> {
    if settings["providerModelPreferences"].is_null() {
        settings["providerModelPreferences"] = json!({});
    }
    let entry = settings["providerModelPreferences"]
        .as_object_mut()?
        .entry(provider)
        .or_insert_with(|| json!({}));
    let fields = entry.as_object_mut()?;
    for key in ["hiddenModels", "modelOrder"] {
        fields.entry(key).or_insert_with(|| json!([]));
    }
    Some(entry)
}

fn provider_instance_envelope(instance: &Value) -> Option<Value> {
    let driver = provider_instance_id(&instance["driver"])?;
    let mut next = json!({"driver":driver});
    for key in ["enabled", "usageAccess", "displayName", "accentColor"] {
        if let Some(value) = instance.get(key) {
            next[key] = match key {
                "enabled" if value.is_boolean() => value.clone(),
                "usageAccess" if matches!(value.as_str(), Some("allowed" | "denied")) => {
                    value.clone()
                }
                "displayName" | "accentColor" => crate::model_selection::trimmed(value)?.into(),
                _ => return None,
            };
        }
    }
    Some(next)
}

fn instance_slug(value: &str) -> bool {
    value.len() <= 64
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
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
        config = Value::Object(entries.iter().fold(
            serde_json::Map::new(),
            |mut map, (key, value)| {
                if key == "availableEditors" {
                    map.extend(fields.clone());
                } else {
                    map.insert(key.clone(), value.clone());
                }
                map
            },
        ));
    }
    config.as_object_mut().unwrap().shift_remove("providersEnabled");
    let mut providers = if base["providersEnabled"] == true {
        crate::provider_jobs::catalog(dir, &server_time())
    } else {
        base["providers"].as_array().cloned().unwrap_or_default()
    };
    let mut settings = state["settings"].take();
    for provider in &providers {
        // The picker rebuilds custom rows from settings so a stale catalog cannot restore them.
        let Some(id) = provider["instanceId"].as_str() else {
            continue;
        };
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
        match providers
            .iter_mut()
            .find(|p| p["instanceId"] == usage["instanceId"])
        {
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
    for key in ["remoteOpenTargets", "directEndpoints"] {
        if let Some(found) = state.get_mut(key) {
            config[key] = found.take();
        }
    }
    config["serverTime"] = server_time().into();
    config
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_keeps_only_what_live_and_deleted_projects_still_need() {
        let dir = tempfile::tempdir().unwrap();
        let db = rusqlite::Connection::open(dir.path().join("statev2.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE projection_projects (project_id TEXT, deleted_at TEXT);
             INSERT INTO projection_projects VALUES ('live', NULL), ('kept', 'x'), ('gone', 'x');",
        )
        .unwrap();
        let path = dir.path().join("settings.json");
        let entry = json!({"defaultAutoPull":true});
        let cleanup = json!({"mode":"off"});
        let saved = json!({"projectSettingsOverrides":{
            "live": entry,
            "kept": {"defaultAutoPull":true,"worktreeCleanup":cleanup},
            "gone": entry,
            "unknown": {"worktreeCleanup":cleanup},
        }});
        fs::write(&path, saved.to_string()).unwrap();
        sweep_project_settings(dir.path()).unwrap();
        let swept: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            swept["projectSettingsOverrides"],
            json!({"live": entry, "kept": {"worktreeCleanup":cleanup}})
        );
    }

    #[test]
    fn lean_ctx_workspace_settings_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let key = "leanCtxWorkspaces";
        let save = |paths| save_settings(dir.path(), &json!({"patch":{(key):paths}}), || true);
        assert_eq!(get_settings(dir.path())[key], json!([]));
        let paths = json!([dir.path()]);
        assert_eq!(save(paths.clone()).unwrap()[key], paths);
        assert!(save(json!(["relative"])).is_err());
        assert_eq!(get_settings(dir.path())[key], paths);
        assert_eq!(save(json!([])).unwrap()[key], json!([]));
    }

    #[test]
    fn provider_environment_secrets_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let base = base(dir.path(), &json!({}), &json!({}), true).unwrap();
        let catalog = || snapshot(dir.path(), &base, state(dir.path(), false));
        let has_fixture = |value: &Value| value["providers"].as_array().unwrap().iter()
            .any(|provider| provider["instanceId"] == "fixture");
        let payload = |operation, instance| json!({"patch":{},"providerInstanceMutation":{
            "instanceId":"fixture", "operation":operation, "instance":instance,
        }});
        let instance = |environment| json!({"driver":"codex","environment":environment});
        let first = payload("create", instance(json!([
            {"name":"CODEX_HOME","value":"/example","sensitive":false},
            {"name":"PARITY_TOKEN","value":"fixture-token","sensitive":true},
        ])));
        assert!(save_settings(dir.path(), &first, || false).is_err());
        assert!(!dir.path().join("secrets").exists());
        let view = save_settings(dir.path(), &first, || true).unwrap();
        assert!(has_fixture(&catalog()));
        let stored = fs::read_to_string(dir.path().join("settings.json")).unwrap();
        assert!(!stored.contains("fixture-token"));
        assert!(!view.to_string().contains("fixture-token"));
        let rows = &view["providerInstances"]["fixture"]["environment"];
        assert_eq!(rows[0]["value"], "/example");
        assert_eq!(rows[1], json!({"name":"PARITY_TOKEN","value":"","sensitive":true,"valueRedacted":true}));
        save_settings(dir.path(), &payload("upsert", instance(rows.clone())), || true).unwrap();
        let saved = effective_saved_settings(dir.path());
        let env = provider_configuration::environment(dir.path(), "fixture", &saved["providerInstances"]["fixture"]).unwrap();
        assert_eq!(env[1], ("PARITY_TOKEN".into(), "fixture-token".into()));
        let bad = payload("upsert", instance(json!([{"name":"a=b","value":"bad"}])));
        assert!(save_settings(dir.path(), &bad, || true).is_err());
        save_settings(dir.path(), &payload("remove", Value::Null), || true).unwrap();
        assert!(!has_fixture(&catalog()));
        assert_eq!(fs::read_dir(dir.path().join("secrets")).unwrap().count(), 0);
    }

    #[test]
    fn provider_api_key_rotation_is_private_and_instance_scoped() {
        let dir = tempfile::tempdir().unwrap();
        let patch = |id, key| json!({"patch":{},"providerInstanceMutation":{
            "operation":"upsert","instanceId":id,"instance":{
                "driver":"antigravity","enabled":true,"config":{"authMethod":"gemini-api-key","apiKey":key},
            },
        }});
        for key in ["first-fixture-key", "rotated-fixture-key"] {
            let output = save_settings(dir.path(), &patch("fixture", key), || true).unwrap();
            let saved = effective_saved_settings(dir.path());
            let config = output["providerInstances"]["fixture"]["config"].clone();
            assert_eq!(config["apiKey"], "••••••");
            assert!(!saved.to_string().contains(key));
            let recovered = provider_configuration::antigravity_config(dir.path(), "fixture", config.clone()).unwrap();
            assert_eq!(recovered["apiKey"], key);
            assert!(provider_configuration::antigravity_config(dir.path(), "other", config).is_err());
        }
        let before = fs::read(dir.path().join("settings.json")).unwrap();
        assert!(save_settings(dir.path(), &patch("other", "••••••"), || true).is_err());
        assert_eq!(fs::read(dir.path().join("settings.json")).unwrap(), before);
    }

    #[test]
    fn open_code_remote_password_is_private_and_instance_scoped() {
        let dir = tempfile::tempdir().unwrap();
        let upsert = |id, url, password| json!({"patch":{},"providerInstanceMutation":{
            "operation":"upsert","instanceId":id,"instance":{
                "driver":"opencode","enabled":true,"config":{"serverUrl":url,"serverPassword":password},
            },
        }});
        let url = "http://127.0.0.1:4096/gateway";
        for password in ["fixture-secret", "rotated-fixture-secret", "••••••"] {
            let output = save_settings(dir.path(), &upsert("open-code", url, password), || true).unwrap();
            let config = output["providerInstances"]["open-code"]["config"].clone();
            assert_eq!(config["serverPassword"], "••••••");
            assert_eq!(config["serverUrl"], url);
            assert!(!effective_saved_settings(dir.path()).to_string().contains("fixture-secret"));
            let recovered = provider_configuration::open_code_config(dir.path(), "open-code", config.clone()).unwrap();
            assert_eq!(recovered["serverPassword"], if password == "••••••" { "rotated-fixture-secret" } else { password });
            assert!(provider_configuration::open_code_config(dir.path(), "other", config).is_err());
        }
        assert!(save_settings(dir.path(), &upsert("open-code", "http://name:password@127.0.0.1", ""), || true).is_err());
    }

    #[test]
    fn open_code_password_follows_node_destination_rules() {
        let original = "https://original.example/gateway";
        let moved = "https://different.example/gateway";
        let mask = json!("••••••");
        let reference = json!({"provider":"work","reference":"op://vault/item/field"});
        let replacement = json!({"provider":"work","reference":"op://vault/new/field"});
        let stored = json!("stored-fixture");
        let mut echoed_reference = reference.clone();
        echoed_reference["label"] = json!("Work");
        for (url, saved, incoming, expected) in [
            ("HTTPS://ORIGINAL.example:443/gateway//", stored.clone(), mask.clone(), mask.clone()),
            (moved, stored.clone(), mask.clone(), json!("")),
            ("https://original.example:8443/gateway", stored.clone(), mask.clone(), json!("")),
            ("https://original.example/other", stored.clone(), mask.clone(), json!("")),
            (moved, reference.clone(), mask.clone(), json!("")),
            (moved, reference.clone(), reference.clone(), json!("")),
            (moved, reference.clone(), echoed_reference, json!("")),
            (moved, reference.clone(), replacement.clone(), replacement),
            (moved, stored, json!("new-fixture"), mask),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let save = |url, password| {
                let payload = json!({"patch":{"providerInstances":{"open-code":{
                    "driver":"opencode","config":{"serverUrl":url,"serverPassword":password},
                }}}});
                save_settings(dir.path(), &payload, || true).unwrap()
            };
            save(original, saved);
            let output = save(url, incoming);
            let config = &output["providerInstances"]["open-code"]["config"];
            assert_eq!(config["serverPassword"], expected, "{url}");
            if expected == "" {
                let saved = effective_saved_settings(dir.path());
                let config = saved["providerInstances"]["open-code"]["config"].clone();
                let launched =
                    provider_configuration::launch_config(dir.path(), "open-code", "opencode", config)
                        .unwrap();
                assert_eq!(launched["serverPassword"], "");
                assert!(
                    !dir.path().join("secrets").read_dir().is_ok_and(|mut files| files.next().is_some())
                );
            }
        }
    }

    #[test]
    fn existing_provider_options_round_trip_and_use_the_instance_path() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join(if cfg!(windows) { "parity-fixture.exe" } else { "parity-fixture" });
        fs::copy(std::env::current_exe().unwrap(), binary).unwrap();
        let codex = json!({"setupMode":"managed","shadowHomePath":"~/shadow",
            "launchArgs":"--enable fixture","binaryPath":"parity-fixture"});
        let claude = json!({"launchArgs":"--chrome","autoCompactWindow":"300000",
            "idleCompaction":"beforeCacheExpires","binaryPath":"parity-fixture"});
        let payload = json!({"patch":{"providerInstances":{
            "codex-fixture":{"driver":"codex","config":codex,
                "environment":[{"name":"PATH","value":dir.path()}]},
            "claude-fixture":{"driver":"claudeAgent","config":claude,
                "environment":[{"name":"PATH","value":dir.path()}]},
        }}});
        // Exercise settings originally written by Node as well as a Rust save.
        fs::write(dir.path().join("settings.json"), payload["patch"].to_string()).unwrap();
        let projected = client_settings(&effective_saved_settings(dir.path()));
        assert_eq!(projected["providerInstances"]["codex-fixture"]["config"], codex);
        assert_eq!(projected["providerInstances"]["claude-fixture"]["config"], claude);
        let saved = save_settings(dir.path(), &payload, || true).unwrap();
        assert_eq!(saved["providerInstances"], projected["providerInstances"]);
        crate::provider_jobs::validate_project_provider(dir.path(), "claude-fixture").unwrap();
    }

    #[test]
    fn provider_secret_references_materialize_from_settings_without_storing_values() {
        const RUN: &str = "T3_TEST_PROVIDER_SECRET_STATE";
        let Some(state) = std::env::var_os(RUN) else {
            let dir = tempfile::tempdir().unwrap();
            let vault = dir.path().join(format!("vault{}", std::env::consts::EXE_SUFFIX));
            crate::provider_run::compiler::copy_fixture("provider", &vault);
            let script = dir.path().join("read-secret.cjs");
            fs::write(&script, r#"
const assert = require("node:assert/strict");
const fs = require("node:fs");
assert.deepEqual(JSON.parse(fs.readFileSync(0)), {action: "read", names: ["fixture"]});
process.stdout.write(JSON.stringify({values: ["fixture resolved value"]}));
"#).unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "serve::rpc_config::tests::provider_secret_references_materialize_from_settings_without_storing_values"])
                .env(RUN, dir.path())
                .env("T3CODE_VAULT_PATH", vault)
                .env("T3_PARITY_SCRIPT", script)
                .output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
            return;
        };
        let dir = Path::new(&state);
        let reference = json!({"provider":"T3CodeBuiltInVault","reference":"vault://fixture"});
        let payload = json!({"patch":{"providerInstances":{
            "open":{"driver":"opencode","config":{"serverUrl":"https://example.test","serverPassword":reference},
                "environment":[{"name":"FIXTURE","secret":reference}]},
            "ag":{"driver":"antigravity","enabled":true,
                "config":{"authMethod":"gemini-api-key","apiKey":reference}},
        }}});
        let projected = save_settings(dir, &payload, || true).unwrap();
        assert_eq!(projected["providerInstances"]["open"]["config"]["serverPassword"], reference);
        assert_eq!(projected["providerInstances"]["ag"]["config"]["apiKey"], reference);
        let saved = effective_saved_settings(dir);
        let open = &saved["providerInstances"]["open"];
        assert_eq!(provider_configuration::environment(dir, "open", open).unwrap(),
            [("FIXTURE".into(), "fixture resolved value".into())]);
        for (id, driver, key) in [("open", "opencode", "serverPassword"), ("ag", "antigravity", "apiKey")] {
            let config = saved["providerInstances"][id]["config"].clone();
            let actual = provider_configuration::launch_config(dir, id, driver, config).unwrap();
            assert_eq!(actual[key], "fixture resolved value");
        }
        assert!(!fs::read_to_string(dir.join("settings.json")).unwrap().contains("fixture resolved value"));
        assert!(!projected.to_string().contains("fixture resolved value"));
        assert!(crate::provider_jobs::instances(dir).iter().any(|item| item.id == "ag"));
    }

    #[test]
    fn provider_metadata_update_preserves_private_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let config = json!({"apiKey":"private"});
        fs::write(&path, json!({"providerInstances":{"fixture":{
            "driver":"codex", "config":config, "usageAccess":"denied"
        }}}).to_string()).unwrap();
        let update = |instance| json!({"patch":{},"providerInstanceMutation":{
            "operation":"upsert", "instanceId":"fixture", "instance":instance
        }});
        let payload = update(json!({"driver":"codex","displayName":"Renamed"}));
        let settings = save_settings(dir.path(), &payload, || true).unwrap();
        assert_eq!(settings["providerInstances"]["fixture"], json!({
            "driver":"codex", "displayName":"Renamed", "usageAccess":"denied"
        }));
        let saved = fs::read_to_string(&path).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&saved).unwrap()["providerInstances"]["fixture"]["config"], config);
        let unsupported = update(json!({"driver":"codex","config":{"apiKey":"new"}}));
        assert!(save_settings(dir.path(), &unsupported, || true).is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), saved);
    }

    #[test]
    fn saves_idle_compaction_from_current_and_legacy_clients() {
        let dir = tempfile::tempdir().unwrap();
        for (patch, mode, compact) in [
            (json!({"idleCompaction":"off","compactIdleThreads":true}), "off", false),
            (json!({"compactIdleThreads":true}), "beforeCacheExpires", true),
            (json!({"compactIdleThreads":"onReturn"}), "onReturn", false),
        ] {
            let settings = save_settings(dir.path(), &json!({"patch": patch}), || true).unwrap();
            assert_eq!(settings["idleCompaction"], mode);
            assert_eq!(settings["compactIdleThreads"], compact);
            assert_eq!(get_settings(dir.path())["idleCompaction"], mode);
        }
        let error = save_settings(dir.path(), &json!({"patch":{"idleCompaction":"invalid"}}), || true)
            .unwrap_err();
        assert_eq!(error["operation"], "normalize");
        assert_eq!(get_settings(dir.path())["idleCompaction"], "onReturn");
    }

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

    #[test]
    fn rejected_settings_patch_keeps_the_entire_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let original = r#"{"compactIdleThreads":"off","futureSetting":true}"#;
        fs::write(&path, original).unwrap();
        let payload =
            json!({"patch":{"promptSuggestionsEnabled":true,"storageCleanup":{"logsAfterDays":0}}});
        let error = save_settings(dir.path(), &payload, || true).unwrap_err();
        assert_eq!(error["operation"], "normalize");
        assert_eq!(fs::read_to_string(&path).unwrap(), original);

        let payload = json!({"patch":{"compactIdleThreads":false}});
        let updated = save_settings(dir.path(), &payload, || true).unwrap();
        assert_eq!(updated["idleCompaction"], "off");
        assert_eq!(updated["compactIdleThreads"], false);
        let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["futureSetting"], true);
        assert_eq!(saved["idleCompaction"], "off");
        assert!(saved.get("compactIdleThreads").is_none());
    }
}
