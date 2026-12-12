use super::limit_sources::SecretChanges;
mod codex_shadow_home;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
};

static SETTINGS_WRITE: Mutex<()> = Mutex::new(());

pub(crate) fn lock_settings() -> MutexGuard<'static, ()> {
    SETTINGS_WRITE
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

const MASK: &str = "••••••";
const API_KEY: &str = "apiKey";
const SERVER_PASSWORD: &str = "serverPassword";

fn legacy_path(dir: &Path, slot: &str) -> PathBuf {
    dir.join("secrets").join(format!(
        "provider-{:x}.bin",
        Sha256::digest(slot.as_bytes())
    ))
}

fn path(dir: &Path, slot: &str) -> PathBuf {
    let file = format!("{slot}.bin");
    let directory = dir.join("secrets");
    let canonical = directory.join(&file);
    // An existing Node slot takes precedence over the legacy length cutoff.
    if canonical.exists() {
        if cfg!(windows)
            && !fs::read_dir(&directory).is_ok_and(|entries| {
                entries
                    .flatten()
                    .any(|entry| entry.file_name() == file.as_str())
            })
        {
            return legacy_path(dir, slot);
        }
        return canonical;
    }
    if file.len() > 255 {
        legacy_path(dir, slot)
    } else {
        canonical
    }
}

fn read(dir: &Path, slot: &str) -> Option<String> {
    fs::read_to_string(path(dir, slot))
        .or_else(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                fs::read_to_string(legacy_path(dir, slot))
            } else {
                Err(error)
            }
        })
        .ok()
}

fn stage(secrets: &mut SecretChanges, dir: &Path, slot: &str, value: Option<String>) {
    let mut path = path(dir, slot);
    let legacy = legacy_path(dir, slot);
    if cfg!(windows) && !path.exists() && secrets.contains_case_alias(&path) {
        path = legacy.clone();
    }
    if legacy != path && legacy.exists() {
        secrets.stage(legacy, None);
    }
    secrets.stage(path, value);
}

fn env_slot(id: &str, name: &str) -> String {
    format!(
        "provider-env-{}-{}",
        URL_SAFE_NO_PAD.encode(id),
        URL_SAFE_NO_PAD.encode(name)
    )
}

fn key_slot(id: &str, driver: &str, key: &str) -> String {
    format!(
        "provider-config-{}-{}-{}",
        URL_SAFE_NO_PAD.encode(id),
        URL_SAFE_NO_PAD.encode(driver),
        URL_SAFE_NO_PAD.encode(key)
    )
}

fn name(value: &Value) -> Option<&str> {
    value.as_str().filter(|name| {
        name.len() <= 128
            && name
                .as_bytes()
                .first()
                .is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_')
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    })
}

fn literal(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.contains('\0'))
}

fn reference(value: &Value) -> Option<Value> {
    let provider = value["provider"].as_str()?;
    let reference = value["reference"].as_str()?;
    (provider.len() <= 64
        && provider
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && provider
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        && !reference.is_empty()
        && reference.trim() == reference
        && reference.encode_utf16().count() <= 1024
        && !reference.contains(['\r', '\n', '\0']))
    .then(|| json!({"provider":provider,"reference":reference}))
}

fn rows(environment: &Value) -> impl Iterator<Item = &Value> {
    environment.as_array().into_iter().flatten()
}

pub(super) fn write_environment(
    dir: &Path,
    id: &str,
    input: &Value,
    previous: Option<&Value>,
    secrets: &mut SecretChanges,
) -> Option<Value> {
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for row in input.as_array()? {
        let name = name(&row["name"])?;
        if !seen.insert(if cfg!(windows) {
            name.to_ascii_uppercase()
        } else {
            name.to_owned()
        }) {
            return None;
        }
        let sensitive = row.get("sensitive").map_or(Some(false), Value::as_bool)?;
        let redacted = row
            .get("valueRedacted")
            .map_or(Some(false), Value::as_bool)?;
        let value = row.get("value").map_or(Some(""), literal)?;
        let slot = env_slot(id, name);
        let next = if let Some(secret) = row.get("secret") {
            stage(secrets, dir, &slot, None);
            json!({"name":name,"value":"","sensitive":true,"secret":reference(secret)?})
        } else if redacted {
            let old = rows(previous?).find(|entry| entry["name"] == name)?;
            if !sensitive || old["sensitive"] != true {
                return None;
            }
            if stored_env(old) {
                read(dir, &slot)?;
            } else {
                let old = literal(&old["value"]).filter(|value| !value.is_empty())?;
                stage(secrets, dir, &slot, Some(old.to_owned()));
            }
            json!({"name":name,"value":"","sensitive":true,"valueRedacted":true})
        } else if sensitive && !value.is_empty() {
            stage(secrets, dir, &slot, Some(value.to_owned()));
            json!({"name":name,"value":"","sensitive":true,"valueRedacted":true})
        } else {
            stage(secrets, dir, &slot, None);
            json!({"name":name,"value":value,"sensitive":sensitive})
        };
        result.push(next);
    }
    Some(json!(result))
}

fn stored_env(row: &Value) -> bool {
    row["sensitive"] == true && row["valueRedacted"] == true && row.get("secret").is_none()
}

pub(crate) fn public_option(driver: &str, key: &str, value: &Value) -> bool {
    match key {
        "enabled" => value.is_boolean(),
        "launchArgs" => {
            matches!(driver, "codex" | "claudeAgent" | "pi") && literal(value).is_some()
        }
        "shadowHomePath" => driver == "codex" && literal(value).is_some(),
        "setupMode" => driver == "codex" && matches!(value.as_str(), Some("managed" | "existing")),
        "autoCompactWindow" => {
            driver == "claudeAgent"
                && value.as_str().is_some_and(|text| {
                    let text = text.trim();
                    text.is_empty()
                        || text == "1000000"
                        || (text.len() == 6
                            && !text.starts_with('0')
                            && text.bytes().all(|byte| byte.is_ascii_digit()))
                })
        }
        "idleCompaction" => {
            driver == "claudeAgent"
                && matches!(
                    value.as_str(),
                    Some("default" | "onReturn" | "beforeCacheExpires" | "off"),
                )
        }
        "binaryPath" => literal(value).is_some(),
        "apiEndpoint" => driver == "cursor" && literal(value).is_some(),
        "customModels" => value.as_array().is_some_and(|items| {
            items.iter().all(|item| {
                item.as_str()
                    .or(item["slug"].as_str())
                    .is_some_and(crate::provider_run::valid_model)
            })
        }),
        "source" => driver == "acpRegistry" && matches!(value.as_str(), Some("local" | "registry")),
        "commandPath" | "agentId" | "authMethodId" => {
            driver == "acpRegistry" && literal(value).is_some()
        }
        "commandArgs" => {
            driver == "acpRegistry"
                && value.as_array().is_some_and(|args| {
                    args.len() <= 64 && args.iter().all(|arg| literal(arg).is_some())
                })
        }
        "distribution" => {
            driver == "acpRegistry"
                && matches!(value.as_str(), Some("auto" | "binary" | "npx" | "uvx"))
        }
        "homePath" => matches!(driver, "codex" | "claudeAgent") && literal(value).is_some(),
        "serverUrl" => {
            driver == "opencode"
                && literal(value).is_some_and(|url| {
                    url.trim().is_empty() || crate::provider_run::open_code_url(url).is_some()
                })
        }
        "authMethod" => {
            driver == "antigravity"
                && matches!(
                    value.as_str(),
                    Some("oauth-personal" | "oauth-business" | "gemini-api-key" | "agent-platform")
                )
        }
        "gcpProject" | "gcpLocation" => driver == "antigravity" && literal(value).is_some(),
        _ => false,
    }
}

fn open_code_destination(value: Option<&Value>) -> Option<Value> {
    let value = value?;
    let Some(mut url) = value.as_str().and_then(|url| url::Url::parse(url).ok()) else {
        return Some(value.clone());
    };
    let path = url.path().trim_end_matches('/').to_owned();
    url.set_path(&path);
    Some(url.as_str().into())
}

fn private_option(driver: &str, key: &str) -> bool {
    matches!(
        (driver, key),
        ("antigravity", API_KEY) | ("opencode", SERVER_PASSWORD)
    )
}

pub(super) fn write_config(
    dir: &Path,
    id: &str,
    driver: &str,
    input: &Value,
    previous: Option<&Value>,
    secrets: &mut SecretChanges,
) -> Option<Value> {
    let mut next = json!({});
    for (key, value) in input.as_object()? {
        next[key] = if driver == "opencode"
            && key == SERVER_PASSWORD
            && previous.is_some_and(|old| {
                let kept = value == MASK
                    || reference(value).is_some_and(|value| reference(&old[key]) == Some(value));
                kept && open_code_destination(old.get("serverUrl"))
                    != open_code_destination(input.get("serverUrl"))
            }) {
            stage(secrets, dir, &key_slot(id, driver, key), None);
            "".into()
        } else if public_option(driver, key, value) {
            value.clone()
        } else if private_option(driver, key) {
            let slot = key_slot(id, driver, key);
            if let Some(reference) = reference(value) {
                stage(secrets, dir, &slot, None);
                reference
            } else {
                let value = literal(value)?;
                if value == MASK {
                    let old = previous?.get(key)?;
                    if old == MASK {
                        read(dir, &slot)?;
                        MASK.into()
                    } else if let Some(reference) = reference(old) {
                        reference
                    } else {
                        let old = literal(old).filter(|value| !value.is_empty())?;
                        stage(secrets, dir, &slot, Some(old.to_owned()));
                        MASK.into()
                    }
                } else {
                    stage(
                        secrets,
                        dir,
                        &slot,
                        (!value.is_empty()).then(|| value.to_owned()),
                    );
                    if value.is_empty() {
                        "".into()
                    } else {
                        MASK.into()
                    }
                }
            }
        } else {
            return None;
        };
    }
    Some(next)
}

pub(super) fn remove_unused(
    dir: &Path,
    id: &str,
    old: &Value,
    new: &Value,
    secrets: &mut SecretChanges,
) {
    for row in rows(&old["environment"]).filter(|row| stored_env(row)) {
        if let Some(name) = name(&row["name"]) {
            if !rows(&new["environment"]).any(|entry| entry["name"] == name && stored_env(entry)) {
                stage(secrets, dir, &env_slot(id, name), None);
            }
        }
    }
    for (driver, key) in [("antigravity", API_KEY), ("opencode", SERVER_PASSWORD)] {
        if old["driver"] == driver
            && old["config"][key] == MASK
            && !(new["driver"] == driver && new["config"][key] == MASK)
        {
            stage(secrets, dir, &key_slot(id, driver, key), None);
        }
    }
}

pub(super) fn project(instance: &Value, projected: &mut Value) {
    let driver = instance["driver"].as_str().unwrap_or_default();
    if let Some(config) = instance["config"].as_object() {
        let mut result = serde_json::Map::new();
        for (key, value) in config {
            if public_option(driver, key, value) {
                result.insert(key.clone(), value.clone());
            } else if private_option(driver, key) {
                let value = reference(value).unwrap_or_else(|| {
                    if value.as_str().is_some_and(str::is_empty) {
                        "".into()
                    } else {
                        MASK.into()
                    }
                });
                result.insert(key.clone(), value);
            }
        }
        if !result.is_empty() {
            projected["config"] = Value::Object(result);
        }
    }
    if let Some(environment) = instance["environment"].as_array() {
        projected["environment"] = json!(
            environment
                .iter()
                .filter_map(|row| {
                    let name = name(&row["name"])?;
                    let mut output =
                        json!({"name":name,"value":"","sensitive":row["sensitive"] == true});
                    if let Some(secret) = reference(&row["secret"]) {
                        output["secret"] = secret;
                        output["sensitive"] = true.into();
                    } else if row["sensitive"] == true {
                        if stored_env(row)
                            || literal(&row["value"]).is_some_and(|value| !value.is_empty())
                        {
                            output["valueRedacted"] = true.into();
                        }
                    } else {
                        output["value"] = literal(&row["value"]).unwrap_or_default().into();
                    }
                    Some(output)
                })
                .collect::<Vec<_>>()
        );
    }
}

pub(crate) fn environment(
    dir: &Path,
    id: &str,
    instance: &Value,
) -> Result<Vec<(String, String)>, String> {
    let mut environment = Vec::new();
    let config = &instance["config"];
    let driver = instance["driver"].as_str().unwrap_or(id);
    let managed_codex = driver == "codex" && crate::codex_managed::managed(instance);
    for row in rows(&instance["environment"]) {
        let name = name(&row["name"]).ok_or("Invalid provider environment variable")?;
        if managed_codex && crate::codex_managed::reserved_environment(name) {
            continue;
        }
        let value = environment_value(dir, id, row, name)?;
        let key = if cfg!(windows) {
            name.to_ascii_uppercase()
        } else {
            name.to_owned()
        };
        environment.push((key.clone(), expand_home(&key, &value)));
    }
    if let Some(home) = config["homePath"]
        .as_str()
        .map(str::trim)
        .filter(|home| !home.is_empty())
    {
        if let Some(key) = match driver {
            "codex" => Some("CODEX_HOME"),
            "claudeAgent" => Some("CLAUDE_CONFIG_DIR"),
            _ => None,
        } {
            environment.retain(|(name, _)| name != key);
            environment.push((key.to_owned(), expand_home(key, home)));
        }
    }
    match driver {
        "codex" if !managed_codex => {
            if let Some(shadow) = config["shadowHomePath"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let shadow = codex_shadow_home::materialize(
                    &codex_home(&environment),
                    &expand_home_path(shadow),
                )?;
                environment.retain(|(name, _)| name != "CODEX_HOME");
                environment.push(("CODEX_HOME".into(), shadow));
            }
        }
        "claudeAgent" => {
            if let Some(window) = config["autoCompactWindow"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !public_option(
                    "claudeAgent",
                    "autoCompactWindow",
                    &config["autoCompactWindow"],
                ) {
                    return Err("Invalid Claude auto-compaction window".into());
                }
                let key = "CLAUDE_CODE_AUTO_COMPACT_WINDOW";
                environment.retain(|(name, _)| name != key);
                environment.push((key.into(), window.into()));
            }
        }
        _ => {}
    }
    Ok(environment)
}

fn codex_home(environment: &[(String, String)]) -> String {
    let home = environment
        .iter()
        .rev()
        .find(|(name, _)| name == "CODEX_HOME")
        .map(|(_, value)| value.clone())
        .or_else(|| std::env::var("CODEX_HOME").ok())
        .filter(|home| !home.trim().is_empty());
    expand_home_path(home.as_deref().unwrap_or("~/.codex"))
}

pub(crate) fn managed_codex_home(dir: &Path, id: &str, instance: &Value) -> Result<String, String> {
    let config = &instance["config"];
    let configured_home = config["homePath"]
        .as_str()
        .map(str::trim)
        .filter(|path| !path.is_empty());
    let shared = expand_home_path(configured_home.unwrap_or("~/.codex"));
    let shadow = config["shadowHomePath"]
        .as_str()
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(expand_home_path)
        .or_else(|| {
            (id != "codex").then(|| {
                dir.join("providers")
                    .join("codex")
                    .join(id)
                    .join("shadow")
                    .to_string_lossy()
                    .into_owned()
            })
        });
    if let Some(shadow) = shadow {
        return codex_shadow_home::materialize(&shared, &shadow);
    }
    fs::create_dir_all(&shared)
        .and_then(|_| fs::canonicalize(&shared))
        .map(|home| home.to_string_lossy().into_owned())
        .map_err(|_| "Could not prepare the managed Codex runtime.".into())
}

fn environment_value(dir: &Path, id: &str, row: &Value, name: &str) -> Result<String, String> {
    let value = if let Some(secret) = row.get("secret") {
        super::provider_secret_reference::read(dir, secret)
            .ok_or("Provider environment secret reference is unavailable")?
    } else if stored_env(row) {
        read(dir, &env_slot(id, name)).ok_or("Provider environment secret is unavailable")?
    } else {
        literal(&row["value"]).unwrap_or_default().to_owned()
    };
    if value.contains('\0') {
        return Err("Invalid provider environment value".into());
    }
    Ok(value)
}

pub(crate) fn path_environment(
    dir: &Path,
    id: &str,
    instance: &Value,
) -> Result<Option<(String, String)>, String> {
    rows(&instance["environment"])
        .filter_map(|row| {
            let name = name(&row["name"])?;
            (name == "PATH" || (cfg!(windows) && name.eq_ignore_ascii_case("PATH")))
                .then_some((row, name))
        })
        .last()
        .map(|(row, name)| {
            environment_value(dir, id, row, name).map(|value| ("PATH".into(), value))
        })
        .transpose()
}

pub(crate) fn check_executable(
    dir: &Path,
    id: &str,
    instance: &Value,
    provider: crate::provider_run::Provider,
    executable: PathBuf,
) -> Result<(), String> {
    if provider == crate::provider_run::Provider::Codex && crate::codex_managed::managed(instance) {
        crate::codex_managed::installed(dir)?;
        return crate::codex_managed::auth(dir, id)
            .map(drop)
            .map_err(str::to_owned);
    }
    let environment = path_environment(dir, id, instance)?;
    match provider {
        crate::provider_run::Provider::Antigravity => {
            let base = dir.parent().unwrap_or(dir);
            crate::provider_status::antigravity_executable(
                base,
                &executable.to_string_lossy(),
                environment.as_slice(),
            )
            .map(drop)
        }
        _ => crate::provider_run::check_executable(provider, executable, environment.as_slice()),
    }
}

fn expand_home(name: &str, value: &str) -> String {
    if matches!(name, "CODEX_HOME" | "CLAUDE_CONFIG_DIR" | "GROK_HOME") {
        expand_home_path(value)
    } else {
        value.to_owned()
    }
}

pub(crate) fn expand_home_path(value: &str) -> String {
    if let Some(home) = std::env::home_dir() {
        if value == "~" {
            return home.to_string_lossy().into_owned();
        }
        if let Some(suffix) = value
            .strip_prefix("~/")
            .or_else(|| value.strip_prefix("~\\"))
        {
            return home.join(suffix).to_string_lossy().into_owned();
        }
    }
    value.to_owned()
}

pub(crate) fn antigravity_config(dir: &Path, id: &str, mut config: Value) -> Result<Value, String> {
    if config[API_KEY] == MASK {
        config[API_KEY] = read(dir, &key_slot(id, "antigravity", API_KEY))
            .ok_or("Antigravity API key is unavailable")?
            .into();
    } else if config[API_KEY].is_object() {
        return Err("Antigravity API key reference requires provider execution".into());
    }
    Ok(config)
}

pub(crate) fn open_code_config(dir: &Path, id: &str, mut config: Value) -> Result<Value, String> {
    if config[SERVER_PASSWORD] == MASK {
        config[SERVER_PASSWORD] = read(dir, &key_slot(id, "opencode", SERVER_PASSWORD))
            .ok_or("OpenCode server password is unavailable")?
            .into();
    } else if config[SERVER_PASSWORD].is_object() {
        return Err("OpenCode server password reference requires provider execution".into());
    }
    Ok(config)
}
/// Resolving a reference can start an unlock, so only the turn path uses this helper.
pub(crate) fn launch_config(
    dir: &Path,
    id: &str,
    driver: &str,
    mut config: Value,
) -> Result<Value, String> {
    let field = match driver {
        "antigravity" => API_KEY,
        "opencode" => SERVER_PASSWORD,
        _ => return Ok(config),
    };
    if config[field].is_object() {
        config[field] = super::provider_secret_reference::read(dir, &config[field])
            .ok_or("Provider configuration secret reference is unavailable")?
            .into();
    }
    match driver {
        "antigravity" => antigravity_config(dir, id, config),
        _ => open_code_config(dir, id, config),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_managed_codex_ignores_auth_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let instance = json!({
            "driver": "codex",
            "config": {"setupMode": "managed"},
            "environment": [
                {"name": "OPENAI_API_KEY", "value": "fixture-override"},
                {"name": "T3CODE_CODEX_LAUNCH_ARGS", "value": "--oss"},
                {"name": "KEEP", "value": "fixture-value"}
            ]
        });
        assert_eq!(
            environment(dir.path(), "codex", &instance).unwrap(),
            vec![("KEEP".into(), "fixture-value".into())]
        );
    }

    #[test]
    fn provider_secrets_use_node_slot_names() {
        let dir = tempfile::tempdir().unwrap();
        let mut secrets = SecretChanges::default();
        write_environment(
            dir.path(),
            "fixture",
            &json!([{"name":"TOKEN","value":"fixture-secret","sensitive":true}]),
            None,
            &mut secrets,
        )
        .unwrap();
        assert_eq!(
            path(dir.path(), &env_slot("fixture", "TOKEN")),
            dir.path()
                .join("secrets/provider-env-Zml4dHVyZQ-VE9LRU4.bin")
        );
    }

    #[test]
    fn rotates_and_removes_existing_node_slots() {
        let dir = tempfile::tempdir().unwrap();
        let directory = dir.path().join("secrets");
        fs::create_dir(&directory).unwrap();
        for slot in [
            env_slot("fixture", "TOKEN"),
            env_slot(&"a".repeat(120), &"B".repeat(50)),
        ] {
            let canonical = directory.join(format!("{slot}.bin"));
            let legacy = legacy_path(dir.path(), &slot);
            fs::write(&canonical, "from-node").unwrap();
            fs::write(&legacy, "old-rust-copy").unwrap();
            let settings = dir.path().join("settings.json");
            assert_eq!(read(dir.path(), &slot).as_deref(), Some("from-node"));
            let mut changes = SecretChanges::default();
            stage(&mut changes, dir.path(), &slot, Some("rotated".into()));
            changes.commit(&settings, b"{}").unwrap();
            assert_eq!(fs::read_to_string(&canonical).unwrap(), "rotated");
            assert!(!legacy.exists());
            let mut changes = SecretChanges::default();
            stage(&mut changes, dir.path(), &slot, None);
            assert!(changes.commit(&directory, b"{}").is_err());
            assert_eq!(fs::read_to_string(&canonical).unwrap(), "rotated");
            let mut changes = SecretChanges::default();
            stage(&mut changes, dir.path(), &slot, None);
            changes.commit(&settings, b"{}").unwrap();
            assert!(!canonical.exists());
            assert!(read(dir.path(), &slot).is_none());
        }
    }

    #[test]
    fn changing_open_code_address_clears_kept_passwords() {
        let dir = tempfile::tempdir().unwrap();
        for password in [
            json!(MASK),
            json!({"provider":"work","reference":"op://vault/item/field"}),
        ] {
            let old = json!({"serverUrl":"https://original.example/", "serverPassword":password});
            let next = json!({"serverUrl":"https://different.example", "serverPassword":password});
            let written = write_config(
                dir.path(),
                "open",
                "opencode",
                &next,
                Some(&old),
                &mut SecretChanges::default(),
            )
            .unwrap();
            assert_eq!(written["serverPassword"], "");
        }
    }

    #[test]
    fn pi_settings_keep_launch_args() {
        let dir = tempfile::tempdir().unwrap();
        let mut secrets = SecretChanges::default();
        let input = json!({"launchArgs":"--skill \"two words\""});
        assert_eq!(
            write_config(dir.path(), "pi", "pi", &input, None, &mut secrets),
            Some(input)
        );
    }
}
