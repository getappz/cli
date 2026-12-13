use super::{Provider, json, provider_run, resolve, settings};
use crate::provider_status::{
    self, AntigravityStatus, ClaudeStatus, FxStatus, KiroStatus, Status,
};
use serde_json::Value;
use std::{
    collections::BTreeSet,
    env,
    path::{Path, PathBuf},
};

pub(super) fn load(dir: &Path, checked_at: &str) -> Vec<Value> {
    let Ok(settings) = settings(dir) else {
        return Vec::new();
    };
    let claude = claude_models(chrono::Utc::now().timestamp_millis());
    from_settings(dir, &settings, &claude, checked_at)
}

/// An instance the catalog lists, as the status probe needs it.
pub(crate) struct Instance {
    pub id: String,
    pub provider: Provider,
    pub enabled: bool,
    /// The configured executable name or path, not yet resolved.
    pub binary: String,
    pub settings: Value,
}

pub(crate) fn instances(dir: &Path) -> Vec<Instance> {
    let Ok(settings) = settings(dir) else {
        return Vec::new();
    };
    listed(dir, &settings)
        .into_iter()
        .map(|(id, provider, executable, enabled)| Instance {
            id: id.to_owned(),
            provider,
            enabled,
            binary: executable.to_string_lossy().into_owned(),
            settings: settings["providerInstances"][id].clone(),
        })
        .collect()
}

/// Node's default instances (one per built-in driver but the ACP registry) and the configured
/// ones that have a usable id and a configuration Rust can run, with whether each is enabled.
fn listed<'a>(dir: &Path, settings: &'a Value) -> Vec<(&'a str, Provider, PathBuf, bool)> {
    let mut instances = BTreeSet::from([
        "codex", "claudeAgent", "cursor", "fx", "opencode", "antigravity", "kiro", "pi", "muse",
    ]);
    if let Some(configured) = settings["providerInstances"].as_object() {
        instances.extend(configured.keys().map(String::as_str));
    }
    instances
        .into_iter()
        .filter(|id| valid_instance_id(id))
        .filter_map(|instance| {
            let (provider, executable) = resolve(settings, instance, true).ok()?;
            let item = &settings["providerInstances"][instance];
            if provider == Provider::Antigravity && !item["config"]["apiKey"].is_object() {
                crate::serve::provider_configuration::antigravity_config(
                    dir, instance, item["config"].clone(),
                ).ok()?;
            }
            let enabled = !super::disabled(item, provider);
            Some((instance, provider, executable, enabled))
        })
        .collect()
}

/// A copy of the manifest Node bundles (apps/server/src/provider/model-manifest.json), so both
/// servers offer the same Claude models and options and classify Codex's models alike. The Rust job checks out only `rust/`;
/// the `providers` scenario of tests/usage_parity.mjs fails when the copies differ.
pub(crate) const MODEL_MANIFEST: &str = include_str!("model-manifest.json");
const NEW_BADGE_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// A model of Node's bundled Claude catalog with the Claude Code versions that can run it
/// (`ClaudeCatalogModel.compatibility`).
pub(crate) struct ClaudeModel {
    pub model: Value,
    pub min_version: Option<String>,
    pub max_version_exclusive: Option<String>,
}

/// The bundled catalog as of now.
pub(crate) fn claude_catalog() -> Vec<ClaudeModel> {
    claude_entries(chrono::Utc::now().timestamp_millis())
}

/// The instance's `customModels`.
pub(crate) fn custom_models(dir: &Path, instance: &str) -> Value {
    settings(dir)
        .map(|settings| settings["providerInstances"][instance]["config"]["customModels"].clone())
        .unwrap_or(Value::Null)
}

/// The instance's `config`.
pub(crate) fn instance_config(dir: &Path, instance: &str) -> Value {
    settings(dir)
        .map(|settings| settings["providerInstances"][instance]["config"].clone())
        .unwrap_or(Value::Null)
}

/// What a probed Claude instance lists: Node's `claudeProviderModels` over the models `version`
/// can run, with the instance's custom models.
pub(crate) fn claude_models_for(
    dir: &Path,
    instance: &str,
    catalog: &[ClaudeModel],
    version: Option<&str>,
) -> Vec<Value> {
    let custom = custom_models(dir, instance);
    let supported = catalog
        .iter()
        .filter(|entry| provider_status::claude_supports(entry, version))
        .map(|entry| entry.model.clone())
        .collect();
    with_custom_models(supported, &custom, &json!({"optionDescriptors":[]}))
}

fn claude_models(now_ms: i64) -> Vec<Value> {
    claude_entries(now_ms)
        .into_iter()
        .map(|entry| entry.model)
        .collect()
}

/// Node's bundled Claude catalog: `resolveProviderCatalog`, then `catalogServerModel` and
/// `withUltracodeToggle`. Like Node, a malformed catalog yields no built-in models.
fn claude_entries(now_ms: i64) -> Vec<ClaudeModel> {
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
        let compatibility = &entry["adapter"]["claudeCode"];
        let version = |key: &str| {
            compatibility[key]
                .as_str()
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
        };
        models.push(ClaudeModel {
            model,
            min_version: version("minVersion"),
            max_version_exclusive: version("maxVersionExclusive"),
        });
    }
    if default.is_some_and(|slug| !seen.contains(slug)) {
        return Vec::new();
    }
    models
}

/// Node's `resolveClaudeReportedModelSlug`: the catalog slug for the id Claude reports,
/// with or without its date, else the id itself. The catalog includes the instance's
/// `customModels`, whose slugs take their names back from built-in aliases.
pub(crate) fn claude_reported_slug(custom: &Value, reported: &str) -> String {
    let models = claude_models(0);
    let custom: Vec<&Value> = custom.as_array().into_iter().flatten().collect();
    let slug = |raw: &Value| raw.as_str().or_else(|| raw["slug"].as_str()).map(|slug| slug.trim().to_owned());
    let taken = |alias: &str| custom.iter().any(|raw| slug(raw).is_some_and(|slug| slug.eq_ignore_ascii_case(alias)));
    let undated = reported
        .rsplit_once('-')
        .filter(|(_, date)| date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()))
        .map(|(id, _)| id);
    [Some(reported), undated]
        .into_iter()
        .flatten()
        .find_map(|id| {
            let described = custom
                .iter()
                .any(|raw| raw["capabilities"].is_object() && slug(raw).as_deref() == Some(id));
            if described || models.iter().any(|model| model["slug"] == id) {
                return Some(id.to_owned());
            }
            models
                .iter()
                .find(|model| {
                    model["aliases"].as_array().is_some_and(|aliases| {
                        aliases
                            .iter()
                            .filter_map(Value::as_str)
                            .any(|alias| alias.eq_ignore_ascii_case(id) && !taken(alias))
                    })
                })
                .and_then(|model| model["slug"].as_str())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| reported.to_owned())
}

/// The capabilities and effort map Node's `scopeClaudeModelCatalog` holds for a slug or alias,
/// with the instance's `customModels`; `None` for a model it does not describe.
pub(crate) fn claude_model_options(custom: &Value, model: &str) -> Option<(Value, Value)> {
    let custom: Vec<&Value> = custom.as_array().into_iter().flatten().collect();
    let slug = |raw: &Value| raw.as_str().or_else(|| raw["slug"].as_str()).map(|slug| slug.trim().to_owned());
    let models = claude_models(chrono::Utc::now().timestamp_millis());
    let built_in = models.iter().find(|entry| entry["slug"] == model);
    if built_in.is_none()
        && let Some(raw) = custom
            .iter()
            .find(|raw| raw["capabilities"].is_object() && slug(raw).as_deref() == Some(model))
    {
        return Some((with_ultracode_toggle(raw["capabilities"].clone()), Value::Null));
    }
    // A custom slug takes its name back from a built-in model's aliases.
    let taken = |alias: &str| custom.iter().any(|raw| slug(raw).is_some_and(|slug| slug.eq_ignore_ascii_case(alias)));
    let entry = built_in.or_else(|| {
        models.iter().find(|entry| {
            entry["aliases"].as_array().into_iter().flatten().filter_map(Value::as_str)
                .any(|alias| alias.eq_ignore_ascii_case(model) && !taken(alias))
        })
    })?;
    let manifest: Value = serde_json::from_str(MODEL_MANIFEST).unwrap_or(Value::Null);
    let catalog = &manifest["providers"]["claudeAgent"];
    let profile = catalog["models"].as_array().into_iter().flatten()
        .find(|item| item["slug"] == entry["slug"])
        .and_then(|item| item["profile"].as_str())
        .map_or(&Value::Null, |name| &catalog["profiles"][name]);
    Some((entry["capabilities"].clone(), profile["adapter"]["claudeCode"]["effortMap"].clone()))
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
pub(crate) fn with_custom_models(mut models: Vec<Value>, custom: &Value, fallback: &Value) -> Vec<Value> {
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
/// Configured launch environments use an instance-specific group.
fn continuation_key(provider: Provider, instance: &str, item: &Value) -> Option<String> {
    if item.get("environment").is_some() || item["config"]["homePath"].as_str().is_some_and(|home| !home.is_empty()) {
        return Some(format!("{}:instance:{instance}", provider.driver()));
    }
    let home = env::home_dir()?;
    Some(match provider {
        // Kiro keeps its sessions per instance (`kiro:instance:<id>`).
        Provider::Kiro | Provider::Fx | Provider::Antigravity | Provider::LocalAcp | Provider::Cursor | Provider::OpenCode | Provider::Pi | Provider::Muse => {
            format!("{}:instance:{instance}", provider.driver())
        }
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
pub(crate) fn strip_verbatim(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    text.strip_prefix(r"\\?\")
        .map_or_else(|| path.clone(), PathBuf::from)
}

/// Node's `orderProviderSnapshots`.
fn order_snapshots(providers: &mut [Value]) {
    use crate::provider_status::acp_auth_state::locale_order;
    const DRIVER_ORDER: [&str; 7] =
        ["codex", "claudeAgent", "cursor", "opencode", "antigravity", "fx", "kiro"];
    let text = |provider: &Value, key: &str| provider[key].as_str().unwrap_or("").to_owned();
    let rank = |driver: &str| DRIVER_ORDER.iter().position(|d| *d == driver).unwrap_or(DRIVER_ORDER.len());
    providers.sort_by(|left, right| {
        let (l, r) = (text(left, "driver"), text(right, "driver"));
        rank(&l)
            .cmp(&rank(&r))
            .then_with(|| locale_order(&l, &r))
            .then_with(|| locale_order(&text(left, "displayName"), &text(right, "displayName")))
            .then_with(|| locale_order(&text(left, "instanceId"), &text(right, "instanceId")))
    });
}

fn from_settings(dir: &Path, settings: &Value, claude: &[Value], checked_at: &str) -> Vec<Value> {
    let mut providers = entries(dir, settings, claude, checked_at);
    order_snapshots(&mut providers);
    providers
}

fn entries(dir: &Path, settings: &Value, claude: &[Value], checked_at: &str) -> Vec<Value> {
    // An instance is always listed, to say why it cannot run.
    listed(dir, settings).into_iter().map(|(instance, provider, executable, enabled)| {
        let kind = provider.driver();
        let name = match provider {
            Provider::Codex => "Codex",
            Provider::Claude => "Claude",
            Provider::Kiro => "Kiro",
            Provider::Fx => "fx",
            Provider::Antigravity => "Antigravity",
            Provider::LocalAcp => "ACP Registry",
            Provider::Cursor => "Grok Build",
            Provider::OpenCode => "OpenCode",
            Provider::Pi => "Pi",
            Provider::Muse => "Muse Code",
        };
        let item = &settings["providerInstances"][instance];
        let custom = &item["config"]["customModels"];
        let registry_agent = provider == Provider::LocalAcp && item["config"]["source"] != "local";
        let models = match provider {
            // Node's `emptyCodexModelsFromSettings`: Codex's own models come with its probe.
            Provider::Codex => with_custom_models(Vec::new(), custom, &Value::Null),
            Provider::Claude => {
                with_custom_models(claude.to_vec(), custom, &json!({"optionDescriptors":[]}))
            }
            Provider::Kiro => KiroStatus::pending(enabled).models(custom),
            Provider::Fx => FxStatus::pending(enabled).models(custom),
            // Its status brings the models sessions reported.
            Provider::Antigravity => Vec::new(),
            Provider::LocalAcp if !registry_agent => with_custom_models(Vec::new(), custom, &Value::Null),
            Provider::LocalAcp | Provider::Pi | Provider::Muse | Provider::Cursor | Provider::OpenCode => {
                let name = if provider == Provider::Pi { "Pi default" } else { "Provider default" };
                let default = json!({"slug":"default","name":name,"isCustom":false,
                    "isDefault":true,"capabilities":{"optionDescriptors":[]}});
                with_custom_models(vec![default], custom, &Value::Null)
            }
        };
        let mut entry = json!({
            "instanceId":instance,"driver":kind,
            "displayName":item["displayName"].as_str().filter(|s| !s.trim().is_empty()).unwrap_or(name),
            "enabled":enabled,"models":models,
            "slashCommands":[],"skills":[],"showInteractionModeToggle":true,
            "reportsContextWindow":true,"setup":{"canAuthenticate":false,"canInstall":false}
        });
        if provider == Provider::Codex && crate::codex_managed::managed(item) {
            entry["setup"]["canAuthenticate"] = json!(true);
            entry["setup"]["canInstall"] = json!(crate::codex_install::managed::default_binary(item)
                && matches!(crate::policy_cli::installed_policy(), Ok(None)));
        }
        let status = match provider {
            // Rust has not probed the instance yet; `provider_status::overlay` adds what it finds.
            Provider::Codex => Status::pending(enabled).fields(enabled, checked_at),
            Provider::Claude => ClaudeStatus::pending(enabled).fields(enabled, checked_at),
            Provider::Kiro => KiroStatus::pending(enabled).fields(enabled, checked_at),
            Provider::Fx => FxStatus::pending(enabled).fields(enabled, checked_at),
            Provider::Cursor => {
                let installed = provider_run::cursor::worker_available();
                json!({"installed":installed,"version":null,"auth":{"status":"unknown"},
                    // `provider_status` replaces this once the catalog answers.
                    "status":if !enabled {"disabled"} else if installed {"warning"} else {"error"},
                    "message":if !enabled {None} else if installed {Some("Checking Cursor SDK availability...")} else {Some("Grok Build SDK worker is unavailable. Use the CLI archive or check T3CODE_CURSOR_SDK_WORKER.")},
                    "checkedAt":checked_at})
            }
            Provider::LocalAcp | Provider::OpenCode | Provider::Pi | Provider::Muse => {
                let remote = provider == Provider::OpenCode
                    && item["config"]["serverUrl"].as_str().and_then(provider_run::open_code_url).is_some();
                let installed = remote || (!executable.as_os_str().is_empty()
                    && crate::serve::provider_configuration::check_executable(
                        dir, instance, item, provider, executable.clone(),
                    ).is_ok());
                let mut status = json!({"installed":installed,"version":null,"auth":{"status":"unknown"},
                    "status":if !enabled {"disabled"} else if installed {"ready"}
                        else if registry_agent && executable.as_os_str().is_empty() {"warning"}
                        else {"error"},
                    "checkedAt":checked_at});
                // Rust does not probe these, so it names the missing CLI as Node's probe does.
                let missing = match provider {
                    Provider::Pi => Some("Pi CLI (`pi`) is not installed or not on PATH. Install with `npm install -g --ignore-scripts @earendil-works/pi-coding-agent`."),
                    Provider::OpenCode => Some("OpenCode CLI (`opencode`) is not installed or not on PATH."),
                    Provider::Muse => Some("Muse Code CLI (`muse`) was not found. Install Muse Code and run `muse login` on this T3 server host."),
                    _ => None,
                };
                if let Some(message) = missing.filter(|_| enabled && !installed) {
                    status["message"] = message.into();
                }
                status
            }
            Provider::Antigravity => {
                let config = crate::serve::provider_configuration::antigravity_config(
                    dir, instance, item["config"].clone(),
                ).unwrap_or_else(|_| item["config"].clone());
                AntigravityStatus::pending().fields(dir, instance, &config, enabled, checked_at)
            }
        };
        if matches!(provider, Provider::Kiro | Provider::Fx | Provider::Antigravity | Provider::LocalAcp | Provider::Cursor | Provider::OpenCode | Provider::Pi | Provider::Muse) {
            // None reports a context window, and only Grok Build has a plan mode; fx's status brings
            // its runtime modes (`FX_SUPPORTED_RUNTIME_MODES`) and has no slash commands.
            entry["showInteractionModeToggle"] = (provider == Provider::Cursor).into();
            if matches!(provider, Provider::LocalAcp | Provider::Cursor | Provider::OpenCode | Provider::Pi | Provider::Muse) {
                // Grok Build lists no modes, as Node's `CURSOR_PRESENTATION`, so clients offer every one.
                if provider != Provider::Cursor {
                    entry["supportedRuntimeModes"] = match provider {
                        Provider::Pi => json!(["approval-required", "auto-accept-edits", "full-access"]),
                        Provider::Muse => json!(["approval-required", "full-access"]),
                        // External and T3-started OpenCode servers share the server API.
                        Provider::OpenCode => json!(["approval-required", "auto-accept-edits", "full-access"]),
                        _ => json!(["approval-required"]),
                    };
                }
                entry["supportsConversationRollback"] = (provider == Provider::Cursor).into();
                entry["supportsTextGeneration"] = false.into();
            }
            if provider == Provider::Kiro {
                // `KIRO_SUPPORTED_RUNTIME_MODES`.
                entry["supportedRuntimeModes"] = json!(provider_status::KIRO_RUNTIME_MODES);
                entry["slashCommands"] = provider_status::kiro_slash_commands();
            }
            if let Some(entry) = entry.as_object_mut() {
                entry.remove("reportsContextWindow");
            }
        }
        if let (Some(entry), Some(status)) = (entry.as_object_mut(), status.as_object()) {
            entry.extend(status.clone());
        }
        // Node's OpenCode, Muse and Grok Build list only custom models until a probe answers, and
        // only Muse states runtime modes. Rust cannot probe OpenCode or Muse, so an enabled,
        // installed one keeps its placeholder.
        let unprobed = !enabled || entry["installed"] != true;
        if matches!(provider, Provider::OpenCode | Provider::Muse | Provider::Cursor) && unprobed {
            entry["models"] = with_custom_models(Vec::new(), custom, &Value::Null).into();
            if provider != Provider::Muse {
                if let Some(entry) = entry.as_object_mut() {
                    entry.remove("supportedRuntimeModes");
                }
            }
        }
        if let Some(key) = continuation_key(provider, instance, item) {
            entry["continuation"] = json!({"groupKey":key});
        }
        entry
    }).collect()
}

pub(crate) fn valid_instance_id(id: &str) -> bool {
    id.len() <= 64
        && id.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reported_claude_model_becomes_its_catalog_slug() {
        let none = Value::Null;
        assert_eq!(claude_reported_slug(&none, "claude-opus-4-6-20260205"), "claude-opus-4-6");
        assert_eq!(claude_reported_slug(&none, "someones-model"), "someones-model");
        assert_ne!(claude_reported_slug(&none, "opus"), "opus");
        assert_eq!(claude_reported_slug(&json!(["opus"]), "opus"), "opus");
        let custom = json!([{"slug":"mine","capabilities":{}}]);
        assert_eq!(claude_reported_slug(&custom, "mine-20260101"), "mine");
    }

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
            "other":{"driver":"unknown","config":{"binaryPath":exe}},
            "3 invalid":{"driver":"codex","config":{"binaryPath":exe}},
            "withEnv":{"driver":"codex","environment":[{"name":"EXTRA","value":"value"}]}
        }});
        let providers = from_settings(Path::new("catalog-test"), &settings, &[], "2026-12-07T00:00:00.000Z");
        // An instance is listed disabled or not runnable, to say so.
        let ids: Vec<_> = providers
            .iter()
            .map(|p| p["instanceId"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            [
                "codex", "codexMissing", "withEnv", "custom", "claudeAgent", "claudeOff", "cursor",
                "opencode", "antigravity", "fx", "kiro", "muse", "pi"
            ]
        );
        assert_eq!(providers[2]["continuation"]["groupKey"], "codex:instance:withEnv");
        // Claude says the same, and a missing binary is the probe's to report.
        assert_eq!(providers[5]["status"], "disabled");
        assert_eq!(
            providers[5]["message"],
            "Claude is disabled in Appz Studio settings."
        );
        assert_eq!(providers[4]["status"], "warning");
        assert_eq!(
            providers[4]["message"],
            "Claude provider status has not been checked in this session yet."
        );
        let disabled = &providers[0];
        assert_eq!(disabled["instanceId"], "codex");
        assert_eq!(disabled["enabled"], false);
        assert_eq!(disabled["status"], "disabled");
        assert_eq!(disabled["installed"], false);
        assert_eq!(
            disabled["message"],
            "Codex is disabled in Appz Studio settings."
        );
        let provider = &providers[3];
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
        // Until a probe answers, Codex lists only the custom models, as Node does.
        assert_eq!(
            provider["models"],
            json!([{"slug":"fixture-model","name":"fixture-model","isCustom":true,"capabilities":null},
                {"slug":"second","name":"Second","isCustom":true,"capabilities":null}])
        );
    }

    #[test]
    fn a_missing_cli_without_a_probe_is_named_as_node_names_it() {
        let gone = Path::new("catalog-test").join("no-such-cli");
        let settings = json!({"providerInstances":{
            "muse":{"driver":"muse","enabled":true,"config":{"binaryPath":gone}},
            "opencode":{"driver":"opencode","enabled":true,"config":{"binaryPath":gone}},
            "pi":{"driver":"pi","enabled":true,"config":{"binaryPath":gone}},
            "piOff":{"driver":"pi","enabled":false,"config":{"binaryPath":gone}}
        }});
        let providers = from_settings(Path::new("catalog-test"), &settings, &[], "2026-12-08T00:00:00.000Z");
        let message = |id: &str| {
            providers.iter().find(|p| p["instanceId"] == id).unwrap()["message"].clone()
        };
        assert!(message("muse").as_str().unwrap().starts_with("Muse Code CLI (`muse`) was not found."));
        assert_eq!(message("opencode"), "OpenCode CLI (`opencode`) is not installed or not on PATH.");
        assert!(message("pi").as_str().unwrap().starts_with("Pi CLI (`pi`) is not installed"));
        assert_eq!(message("piOff"), Value::Null);
    }

    #[test]
    fn fx_is_opt_in_with_its_runtime_modes_and_its_own_continuation_group() {
        let exe = std::env::current_exe().unwrap();
        let settings = json!({"providerInstances":{
            "fx":{"driver":"fx","enabled":true,"config":{"binaryPath":exe,"customModels":["mine"]}},
            "fxOff":{"driver":"fx","config":{"binaryPath":exe}},
            "fxArgs":{"driver":"fx","enabled":true,"config":{"binaryPath":exe,"launchArgs":"--x"}}
        }});
        let providers = from_settings(Path::new("catalog-test"), &settings, &[], "2026-12-08T00:00:00.000Z");
        let ids: Vec<_> = providers.iter().map(|p| p["instanceId"].as_str().unwrap()).collect();
        // Provider-specific options Rust cannot run keep an instance out of the list.
        assert_eq!(ids, ["codex", "claudeAgent", "cursor", "opencode", "antigravity", "fx", "fxOff", "kiro", "muse", "pi"]);
        let fx = &providers[5];
        assert_eq!(fx["driver"], "fx");
        assert_eq!(fx["displayName"], "fx");
        assert_eq!(fx["status"], "warning");
        assert_eq!(fx["message"], "Checking fx CLI availability...");
        assert_eq!(fx["showInteractionModeToggle"], false);
        assert_eq!(fx["supportedRuntimeModes"], json!(["approval-required", "auto"]));
        assert_eq!(fx["supportsTextGeneration"], false);
        assert!(fx.get("reportsContextWindow").is_none());
        assert_eq!(fx["continuation"]["groupKey"], "fx:instance:fx");
        let slugs: Vec<_> = fx["models"].as_array().unwrap().iter().map(|m| m["slug"].as_str().unwrap()).collect();
        assert_eq!(slugs, ["default", "mine"]);
        // fx is off unless enabled.
        assert_eq!(providers[6]["status"], "disabled");
        assert_eq!(providers[6]["message"], "fx is disabled in Appz Studio settings.");
    }

    #[test]
    fn grok_build_offers_plan_mode_and_rollback() {
        let settings = json!({"providerInstances":{"grok":{"driver":"cursor","enabled":true}}});
        let providers = from_settings(Path::new("catalog-test"), &settings, &[], "2026-12-08T00:00:00.000Z");
        let grok = providers.iter().find(|p| p["instanceId"] == "grok").unwrap();
        // Node's `CURSOR_PRESENTATION`.
        assert_eq!(grok["showInteractionModeToggle"], true);
        assert_eq!(grok["supportsConversationRollback"], true);
    }

    #[test]
    fn an_enabled_grok_build_lists_no_runtime_modes() {
        let settings = json!({"providerInstances":{"grok":{"driver":"cursor","enabled":true}}});
        let providers = from_settings(Path::new("catalog-test"), &settings, &[], "2026-12-08T00:00:00.000Z");
        let grok = providers.iter().find(|p| p["instanceId"] == "grok").unwrap();
        assert_eq!(grok["enabled"], true);
        assert!(grok.get("supportedRuntimeModes").is_none(), "{grok}");
    }

    #[test]
    fn antigravity_is_opt_in_and_keeps_out_keys_it_cannot_read() {
        let settings = json!({"providerInstances":{
            "ag":{"driver":"antigravity","enabled":true,
                "config":{"authMethod":"oauth-business","gcpProject":"p","gcpLocation":"l"}},
            "agOff":{"driver":"antigravity"},
            "agKey":{"driver":"antigravity","enabled":true,
                "config":{"authMethod":"gemini-api-key","apiKey":"literal"}},
            "agSecret":{"driver":"antigravity","enabled":true,
                "config":{"authMethod":"gemini-api-key","apiKey":crate::provider_status::ANTIGRAVITY_SECRET_REDACTED}},
            "agOther":{"driver":"antigravity","enabled":true,"config":{"launchArgs":"--x"}}
        }});
        let providers = from_settings(Path::new("catalog-test"), &settings, &[], "2026-12-08T00:00:00.000Z");
        let ids: Vec<_> = providers.iter().map(|p| p["instanceId"].as_str().unwrap()).collect();
        // A key in the secret store, and options Rust cannot run, keep an instance out.
        assert_eq!(ids, ["codex", "claudeAgent", "cursor", "opencode", "ag", "agKey", "agOff", "antigravity", "fx", "kiro", "muse", "pi"]);
        let ag = &providers[4];
        assert_eq!(ag["driver"], "antigravity");
        assert_eq!(ag["displayName"], "Antigravity");
        assert_eq!(ag["status"], "warning");
        assert_eq!(ag["message"], "Checking Antigravity availability.");
        assert_eq!(ag["auth"], json!({"status":"unknown","type":"oauth-business"}));
        assert_eq!(ag["supportedRuntimeModes"], json!(["approval-required", "auto-accept-edits", "full-access"]));
        assert_eq!(ag["models"], json!([]));
        assert_eq!(ag["continuation"]["groupKey"], "antigravity:instance:ag");
        assert_eq!(providers[6]["status"], "disabled");
        assert_eq!(providers[6]["message"], "Antigravity is disabled in Appz Studio settings.");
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
