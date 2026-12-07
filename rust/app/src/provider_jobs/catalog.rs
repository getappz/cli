use super::{Provider, driver, json, provider_run, settings};
use serde_json::Value;
use std::{
    collections::BTreeSet,
    env,
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

pub(super) fn load(dir: &Path, checked_at: &str) -> Vec<Value> {
    let Ok(settings) = settings(dir) else {
        return Vec::new();
    };
    let cache = codex_home()
        .and_then(|home| File::open(home.join("models_cache.json")).ok())
        .and_then(|file| serde_json::from_reader(file.take(4 * 1024 * 1024)).ok())
        .unwrap_or(Value::Null);
    from_settings(&settings, &cache, checked_at)
}

fn codex_home() -> Option<PathBuf> {
    env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| env::home_dir().map(|home| home.join(".codex")))
}

fn from_settings(settings: &Value, cache: &Value, checked_at: &str) -> Vec<Value> {
    let mut instances = BTreeSet::from(["codex", "claudeAgent"]);
    if let Some(configured) = settings["providerInstances"].as_object() {
        instances.extend(configured.keys().map(String::as_str));
    }
    instances.into_iter().filter(|id| valid_instance_id(id)).filter_map(|instance| {
        let (provider, executable) = driver(settings, instance).ok()?;
        provider_run::binary(&executable).ok()?;
        let (kind, name) = match provider {
            Provider::Codex => ("codex", "Codex"),
            Provider::Claude => ("claudeAgent", "Claude Code"),
        };
        let item = &settings["providerInstances"][instance];
        let mut models = vec![json!({"slug":"default","name":"Provider default",
            "isDefault":true,"isCustom":false,"capabilities":null})];
        let configured = item["config"]["customModels"].as_array().into_iter().flatten();
        for model in configured {
            add_model(&mut models, model.as_str().or_else(|| model["slug"].as_str()), model["name"].as_str(), true);
        }
        if provider == Provider::Codex {
            for model in cache["models"].as_array().into_iter().flatten() {
                if model["visibility"] == "list" && model["supported_in_api"] != false {
                    add_model(&mut models, model["slug"].as_str(), model["display_name"].as_str(), false);
                }
            }
        } else {
            for alias in ["sonnet", "opus", "haiku"] {
                add_model(&mut models, Some(alias), None, false);
            }
        }
        Some(json!({
            "instanceId":instance,"driver":kind,
            "displayName":item["displayName"].as_str().filter(|s| !s.trim().is_empty()).unwrap_or(name),
            "enabled":true,"installed":true,"version":null,"status":"ready","availability":"available",
            "auth":{"status":"unknown"},"checkedAt":checked_at,"models":models,
            "slashCommands":[],"skills":[],"supportsTextGeneration":false,"showInteractionModeToggle":false
        }))
    }).collect()
}

fn valid_instance_id(id: &str) -> bool {
    id.len() <= 64
        && id.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn add_model(models: &mut Vec<Value>, slug: Option<&str>, name: Option<&str>, custom: bool) {
    let Some(slug) = slug
        .map(str::trim)
        .filter(|slug| provider_run::valid_model(slug))
    else {
        return;
    };
    if !models.iter().any(|model| model["slug"] == slug) {
        let name = name
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(slug);
        models.push(json!({"slug":slug,"name":name,"isCustom":custom,"capabilities":null}));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_unrunnable_instances_and_lists_configured_models() {
        let exe = std::env::current_exe().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let settings = json!({"providerInstances":{
            "codex":{"driver":"codex","enabled":false},
            "claudeAgent":{"driver":"claudeAgent","config":{"binaryPath":dir.path().join("missing.exe")}},
            "custom":{"driver":"codex","displayName":"Local Codex","config":{
                "binaryPath":exe,"customModels":["fixture-model",{"slug":"second","name":"Second"}]
            }},
            "other":{"driver":"cursor","config":{"binaryPath":exe}},
            "3 invalid":{"driver":"codex","config":{"binaryPath":exe}},
            "unsupported":{"driver":"codex","environment":[{"name":"EXTRA","value":"value"}]}
        }});
        let providers = from_settings(&settings, &Value::Null, "2026-12-07T00:00:00.000Z");
        assert_eq!(providers.len(), 1);
        let provider = &providers[0];
        assert_eq!(provider["instanceId"], "custom");
        assert_eq!(provider["displayName"], "Local Codex");
        assert_eq!(provider["models"][0]["slug"], "default");
        assert_eq!(provider["models"][1]["slug"], "fixture-model");
        assert_eq!(provider["models"][2]["name"], "Second");
    }
}
