use super::{Provider, json, provider_run, resolve, settings};
use crate::provider_status::{self, Status};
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
    let claude = claude_models(chrono::Utc::now().timestamp_millis());
    let mut providers = from_settings(&settings, &cache, &claude, checked_at);
    // A Codex instance reports what its last probe found, as soon as there is one.
    provider_status::overlay(dir, &mut providers);
    providers
}

/// A Codex instance the catalog lists, as the status probe needs it.
pub(crate) struct CodexInstance {
    pub id: String,
    pub enabled: bool,
    /// The configured executable name or path, not yet resolved.
    pub binary: String,
}

pub(crate) fn codex_instances(dir: &Path) -> Vec<CodexInstance> {
    let Ok(settings) = settings(dir) else {
        return Vec::new();
    };
    listed(&settings)
        .into_iter()
        .filter(|(_, provider, ..)| *provider == Provider::Codex)
        .map(|(id, _, executable, enabled)| CodexInstance {
            id: id.to_owned(),
            enabled,
            binary: executable.to_string_lossy().into_owned(),
        })
        .collect()
}

/// Node's two default instances and the configured ones that have a usable id and a
/// configuration Rust can run, with whether each is enabled.
fn listed(settings: &Value) -> Vec<(&str, Provider, PathBuf, bool)> {
    let mut instances = BTreeSet::from(["codex", "claudeAgent"]);
    if let Some(configured) = settings["providerInstances"].as_object() {
        instances.extend(configured.keys().map(String::as_str));
    }
    instances
        .into_iter()
        .filter(|id| valid_instance_id(id))
        .filter_map(|instance| {
            let (provider, executable) = resolve(settings, instance, true).ok()?;
            let enabled = !super::disabled(&settings["providerInstances"][instance]);
            Some((instance, provider, executable, enabled))
        })
        .collect()
}

fn codex_home() -> Option<PathBuf> {
    env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| env::home_dir().map(|home| home.join(".codex")))
}

/// A copy of the manifest Node bundles (apps/server/src/provider/model-manifest.json), so both
/// servers offer the same Claude models and options. The Rust job checks out only `rust/`;
/// the `providers` scenario of tests/usage_parity.mjs fails when the copies differ.
const MODEL_MANIFEST: &str = include_str!("model-manifest.json");
const NEW_BADGE_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// Node's bundled Claude catalog: `resolveProviderCatalog`, then `catalogServerModel` and
/// `withUltracodeToggle`. Like Node, a malformed catalog yields no built-in models.
fn claude_models(now_ms: i64) -> Vec<Value> {
    let manifest: Value = serde_json::from_str(MODEL_MANIFEST).unwrap_or(Value::Null);
    let catalog = &manifest["providers"]["claudeAgent"];
    let default = catalog["defaults"]["chat"].as_str();
    let mut seen = BTreeSet::new();
    let mut models = Vec::new();
    for entry in catalog["models"].as_array().into_iter().flatten() {
        let Some(slug) = entry["slug"].as_str() else {
            return Vec::new();
        };
        if !seen.insert(slug) {
            return Vec::new();
        }
        let profile = match entry["profile"].as_str() {
            Some(name) => match catalog["profiles"].get(name) {
                Some(profile) => profile,
                None => return Vec::new(),
            },
            None => &Value::Null,
        };
        let released = entry["releasedAt"]
            .as_str()
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
            .map(|at| at.timestamp_millis());
        let mut model = json!({"slug":slug,"name":entry["name"]});
        for key in ["shortName", "subProvider"] {
            if entry[key].as_str().is_some_and(|v| !v.is_empty()) {
                model[key] = entry[key].clone();
            }
        }
        if entry["aliases"].is_array() {
            model["aliases"] = entry["aliases"].clone();
        }
        if entry["status"] == "current"
            && released.is_some_and(|at| now_ms >= at && now_ms - at < NEW_BADGE_MS)
        {
            model["badge"] = json!("new");
        }
        model["isCustom"] = json!(false);
        if default == Some(slug) {
            model["isDefault"] = json!(true);
        }
        if entry["status"] == "legacy" {
            model["isLegacy"] = json!(true);
        }
        model["capabilities"] = with_ultracode_toggle(profile["capabilities"].clone());
        models.push(model);
    }
    if default.is_some_and(|slug| !seen.contains(slug)) {
        return Vec::new();
    }
    models
}

/// Node's `withUltracodeToggle`: the manifest's Ultracode effort level becomes its own toggle.
/// Ultracode ran at Extra High, so a model offering it keeps that level, made the default when
/// Ultracode was.
fn with_ultracode_toggle(mut capabilities: Value) -> Value {
    let Some(descriptors) = capabilities["optionDescriptors"].as_array_mut() else {
        return capabilities;
    };
    let Some(index) = descriptors.iter().position(|d| {
        d["id"] == "effort"
            && d["type"] == "select"
            && d["options"]
                .as_array()
                .is_some_and(|options| options.iter().any(|o| o["id"] == "ultracode"))
    }) else {
        return capabilities;
    };
    let mut effort = descriptors.remove(index);
    let options = effort["options"].as_array().cloned().unwrap_or_default();
    let default = effort["currentValue"].as_str().or_else(|| {
        options
            .iter()
            .find(|o| o["isDefault"] == true)
            .and_then(|o| o["id"].as_str())
    });
    let ultracode_default = default == Some("ultracode");
    let has_xhigh = options.iter().any(|o| o["id"] == "xhigh");
    let mut next = Vec::new();
    for mut option in options {
        let was_default = option
            .as_object_mut()
            .and_then(|o| o.remove("isDefault"))
            .is_some_and(|flag| flag == true);
        if option["id"] == "ultracode" {
            if !has_xhigh {
                let mut xhigh = json!({"id":"xhigh","label":"Extra High"});
                if was_default {
                    xhigh["isDefault"] = json!(true);
                }
                next.push(xhigh);
            }
            continue;
        }
        if (ultracode_default && option["id"] == "xhigh") || (was_default && !ultracode_default) {
            option["isDefault"] = json!(true);
        }
        next.push(option);
    }
    effort["options"] = Value::Array(next);
    if effort["currentValue"] == "ultracode" {
        effort["currentValue"] = json!("xhigh");
    }
    let mut toggle = json!({"id":"ultracode","label":"Ultracode","type":"boolean"});
    if ultracode_default {
        toggle["currentValue"] = json!(true);
    }
    descriptors.splice(index..index, [effort, toggle]);
    capabilities
}

/// Node's `providerModelsFromSettings`: a custom name renames a built-in model, and other custom
/// slugs follow the built-ins with `fallback` as their options.
fn with_custom_models(mut models: Vec<Value>, custom: &Value, fallback: &Value) -> Vec<Value> {
    let mut seen = BTreeSet::new();
    let mut extra = Vec::new();
    for raw in custom.as_array().into_iter().flatten() {
        let slug = raw.as_str().or_else(|| raw["slug"].as_str()).map(str::trim);
        let Some(slug) = slug.filter(|slug| provider_run::valid_model(slug)) else {
            continue;
        };
        if !seen.insert(slug.to_owned()) {
            continue;
        }
        let name = raw["name"]
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(slug);
        if let Some(model) = models.iter_mut().find(|model| model["slug"] == slug) {
            if name != slug {
                if let Some(model) = model.as_object_mut() {
                    model.remove("shortName");
                }
                model["name"] = json!(name);
            }
            continue;
        }
        let capabilities = if raw["capabilities"].is_object() {
            raw["capabilities"].clone()
        } else {
            fallback.clone()
        };
        extra.push(json!({"slug":slug,"name":name,"isCustom":true,"capabilities":capabilities}));
    }
    models.extend(extra);
    models
}

/// Node's continuation group: instances sharing a provider home can resume each other's sessions.
/// `driver` refuses a `homePath`, so a listed instance always uses the default home.
fn continuation_key(provider: Provider) -> Option<String> {
    let home = env::home_dir()?;
    Some(match provider {
        Provider::Codex => format!(
            "codex:home:{}",
            std::path::absolute(home.join(".codex")).ok()?.display()
        ),
        Provider::Claude => {
            let inherited = env::var("CLAUDE_CONFIG_DIR")
                .ok()
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty());
            let path =
                std::path::absolute(inherited.map_or_else(|| home.join(".claude"), PathBuf::from))
                    .ok()?;
            let real = std::fs::canonicalize(&path).map_or(path, strip_verbatim);
            format!("claude:home:{}", real.display())
        }
    })
}

/// `canonicalize` returns `\\?\C:\…` on Windows, where Node's `realPath` returns `C:\…`.
fn strip_verbatim(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    text.strip_prefix(r"\\?\")
        .map_or_else(|| path.clone(), PathBuf::from)
}

fn from_settings(
    settings: &Value,
    cache: &Value,
    claude: &[Value],
    checked_at: &str,
) -> Vec<Value> {
    listed(settings).into_iter().filter(|(_, provider, executable, enabled)| {
        // A Codex instance is always listed, to say why it cannot run; Claude's only when it can.
        *provider == Provider::Codex || (*enabled && provider_run::binary(executable).is_ok())
    }).map(|(instance, provider, _, enabled)| {
        let (kind, name) = match provider {
            Provider::Codex => ("codex", "Codex"),
            Provider::Claude => ("claudeAgent", "Claude"),
        };
        let item = &settings["providerInstances"][instance];
        let custom = &item["config"]["customModels"];
        let models = match provider {
            Provider::Codex => {
                // Rust does not list Codex's models from a probe: "default" leaves the model to it, then its cached list.
                let mut models = vec![json!({"slug":"default","name":"Provider default",
                    "isDefault":true,"isCustom":false,"capabilities":null})];
                for model in cache["models"].as_array().into_iter().flatten() {
                    if model["visibility"] == "list" && model["supported_in_api"] != false {
                        add_model(&mut models, model["slug"].as_str(), model["display_name"].as_str());
                    }
                }
                with_custom_models(models, custom, &Value::Null)
            }
            Provider::Claude => {
                with_custom_models(claude.to_vec(), custom, &json!({"optionDescriptors":[]}))
            }
        };
        let mut entry = json!({
            "instanceId":instance,"driver":kind,
            "displayName":item["displayName"].as_str().filter(|s| !s.trim().is_empty()).unwrap_or(name),
            "enabled":enabled,"models":models,
            "slashCommands":[],"skills":[],"showInteractionModeToggle":true,
            "reportsContextWindow":true,"setup":{"canAuthenticate":false,"canInstall":false}
        });
        let status = match provider {
            // Rust has not probed the instance yet; `provider_status::overlay` adds what it finds.
            Provider::Codex => Status::pending(enabled).fields(enabled, checked_at),
            Provider::Claude => json!({"installed":true,"version":null,"status":"ready",
                "auth":{"status":"unknown"},"checkedAt":checked_at}),
        };
        if let (Some(entry), Some(status)) = (entry.as_object_mut(), status.as_object()) {
            entry.extend(status.clone());
        }
        if let Some(key) = continuation_key(provider) {
            entry["continuation"] = json!({"groupKey":key});
        }
        entry
    }).collect()
}

fn valid_instance_id(id: &str) -> bool {
    id.len() <= 64
        && id.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn add_model(models: &mut Vec<Value>, slug: Option<&str>, name: Option<&str>) {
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
        models.push(json!({"slug":slug,"name":name,"isCustom":false,"capabilities":null}));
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
            "claudeOff":{"driver":"claudeAgent","enabled":false,"config":{"binaryPath":exe}},
            "codexMissing":{"driver":"codex","config":{"binaryPath":dir.path().join("missing.exe")}},
            "custom":{"driver":"codex","displayName":"Local Codex","config":{
                "binaryPath":exe,"customModels":["fixture-model",{"slug":"second","name":"Second"}]
            }},
            "other":{"driver":"cursor","config":{"binaryPath":exe}},
            "3 invalid":{"driver":"codex","config":{"binaryPath":exe}},
            "unsupported":{"driver":"codex","environment":[{"name":"EXTRA","value":"value"}]}
        }});
        let providers = from_settings(&settings, &Value::Null, &[], "2026-12-07T00:00:00.000Z");
        // Codex is listed disabled or not runnable, to say so; Claude's unrunnable instance is not.
        let ids: Vec<_> = providers
            .iter()
            .map(|p| p["instanceId"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["codex", "codexMissing", "custom"]);
        let disabled = &providers[0];
        assert_eq!(disabled["instanceId"], "codex");
        assert_eq!(disabled["enabled"], false);
        assert_eq!(disabled["status"], "disabled");
        assert_eq!(disabled["installed"], false);
        assert_eq!(
            disabled["message"],
            "Codex is disabled in T3 Code settings."
        );
        let provider = &providers[2];
        assert_eq!(provider["enabled"], true);
        assert_eq!(provider["status"], "warning");
        assert_eq!(provider["installed"], false);
        assert_eq!(provider["version"], Value::Null);
        assert_eq!(provider["auth"], json!({"status":"unknown"}));
        assert_eq!(
            provider["message"],
            "Codex provider status has not been checked in this session yet."
        );
        assert_eq!(provider["displayName"], "Local Codex");
        assert_eq!(provider["models"][0]["slug"], "default");
        assert_eq!(provider["models"][1]["slug"], "fixture-model");
        assert_eq!(provider["models"][1]["isCustom"], true);
        assert_eq!(provider["models"][2]["name"], "Second");
    }

    #[test]
    fn claude_catalog_carries_the_manifest_options() {
        let models = claude_models(0);
        assert!(!models.is_empty());
        let default: Vec<_> = models.iter().filter(|m| m["isDefault"] == true).collect();
        assert_eq!(default.len(), 1);
        for model in &models {
            let descriptors = model["capabilities"]["optionDescriptors"]
                .as_array()
                .unwrap();
            // Ultracode is a toggle, never an effort level, as in Node's picker.
            for effort in descriptors.iter().filter(|d| d["id"] == "effort") {
                let options = effort["options"].as_array().unwrap();
                assert!(options.iter().all(|o| o["id"] != "ultracode"));
                assert!(options.iter().filter(|o| o["isDefault"] == true).count() <= 1);
            }
        }
        let effort = &default[0]["capabilities"]["optionDescriptors"][0];
        assert_eq!(effort["id"], "effort");
        assert!(
            effort["options"]
                .as_array()
                .unwrap()
                .iter()
                .any(|o| o["id"] == "max")
        );
    }

    #[test]
    fn ultracode_default_moves_to_extra_high() {
        let caps =
            with_ultracode_toggle(json!({"optionDescriptors":[{"id":"effort","type":"select",
            "label":"Reasoning","options":[{"id":"high","label":"High"},
            {"id":"ultracode","label":"Ultracode","isDefault":true}]}]}));
        assert_eq!(
            caps["optionDescriptors"],
            json!([{"id":"effort","type":"select","label":"Reasoning","options":[
                {"id":"high","label":"High"},{"id":"xhigh","label":"Extra High","isDefault":true}]},
                {"id":"ultracode","label":"Ultracode","type":"boolean","currentValue":true}])
        );
    }

    #[test]
    fn custom_names_rename_built_ins_and_custom_slugs_get_the_fallback() {
        let built_in = vec![json!({"slug":"a","name":"A","shortName":"a","isCustom":false})];
        let models = with_custom_models(
            built_in,
            &json!([{"slug":"a","name":"Renamed"},"b"," b "]),
            &json!({"optionDescriptors":[]}),
        );
        assert_eq!(
            models[0],
            json!({"slug":"a","name":"Renamed","isCustom":false})
        );
        assert_eq!(
            models[1],
            json!({"slug":"b","name":"b","isCustom":true,"capabilities":{"optionDescriptors":[]}})
        );
        assert_eq!(models.len(), 2);
    }
}
