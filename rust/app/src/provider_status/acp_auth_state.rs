//! Node's `makeAcpRegistryAuthenticationState`: probes cannot prove an ACP agent is signed in,
//! so an explicit sign-in is remembered per instance until the account binding changes.
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

const PROFILES: [&str; 6] = [
    "HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "APPDATA",
    "LOCALAPPDATA",
];

fn hash(value: &Value) -> String {
    Sha256::digest(value.to_string().as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn path(dir: &Path, instance: &str) -> PathBuf {
    let caches = dir.parent().unwrap_or(dir).join("caches");
    caches.join(format!("acp-auth-{}.json", hash(&json!(instance))))
}

/// Cosmetic settings and model discovery do not change the account binding.
fn binding(entry: &Value, profiles: impl Fn(&str) -> Option<String>) -> String {
    let config = &entry["config"];
    let text =
        |key: &str, default: &str| json!(config[key].as_str().map(str::trim).unwrap_or(default));
    let mut fields = serde_json::Map::new();
    if config["source"] == "local" {
        fields.insert("source".into(), "local".into());
        fields.insert(
            "commandArgs".into(),
            json!(
                config["commandArgs"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
            ),
        );
    }
    fields.insert("agentId".into(), text("agentId", ""));
    fields.insert("commandPath".into(), text("commandPath", ""));
    fields.insert("distribution".into(), text("distribution", "auto"));
    fields.insert("authMethodId".into(), text("authMethodId", ""));
    let mut environment = entry["environment"].as_array().cloned().unwrap_or_default();
    environment.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    fields.insert("environment".into(), environment.into());
    fields.insert(
        "profiles".into(),
        PROFILES.iter().map(|name| json!(profiles(name))).collect(),
    );
    hash(&Value::Object(fields))
}

fn current_binding(dir: &Path, instance: &str) -> String {
    let settings = crate::serve::rpc_config::get_settings(dir);
    binding(&settings["providerInstances"][instance], |name| {
        std::env::var(name).ok()
    })
}

fn persist(file: &Path, binding: &str, authenticated: bool) {
    let contents = json!({"binding":binding,"authenticated":authenticated}).to_string();
    let temporary = file.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let written = file
        .parent()
        .is_some_and(|parent| std::fs::create_dir_all(parent).is_ok())
        && std::fs::write(&temporary, contents).is_ok()
        && std::fs::rename(&temporary, file).is_ok();
    if !written {
        let _ = std::fs::remove_file(&temporary);
        eprintln!("Could not save ACP sign-in confirmation.");
    }
}

fn read(file: &Path, binding: &str) -> bool {
    let Some(saved) = std::fs::read(file)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .filter(|saved| saved["binding"].is_string() && saved["authenticated"].is_boolean())
    else {
        return false;
    };
    if saved["binding"] != binding {
        // A changed binding forgets the sign-in, even if the settings change back.
        persist(file, binding, false);
        return false;
    }
    saved["authenticated"] == true
}

pub(crate) fn get(dir: &Path, instance: &str) -> bool {
    read(&path(dir, instance), &current_binding(dir, instance))
}

pub(crate) fn set(dir: &Path, instance: &str, authenticated: bool) {
    persist(
        &path(dir, instance),
        &current_binding(dir, instance),
        authenticated,
    );
}

/// `withLiveRuntimeState`: a signed-out probe forgets the sign-in, and an unknown one
/// reports a remembered sign-in.
pub(super) fn apply(dir: &Path, instance: &str, entry: &mut serde_json::Map<String, Value>) {
    match entry.get("auth").and_then(|auth| auth["status"].as_str()) {
        Some("unauthenticated") => set(dir, instance, false),
        Some("unknown")
            if entry.get("enabled") != Some(&Value::Bool(false))
                && entry.get("installed") == Some(&Value::Bool(true))
                && get(dir, instance) =>
        {
            entry["auth"]["status"] = "authenticated".into();
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(config: Value, environment: Value) -> Value {
        json!({"config":config,"environment":environment})
    }

    #[test]
    fn a_confirmation_survives_cosmetic_changes_but_not_binding_changes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("acp-auth-x.json");
        let home = |name: &str| (name == "HOME").then(|| "/home/test".to_owned());
        let base = entry(
            json!({"agentId":"devin"}),
            json!([{"name":"DEVIN_TOKEN","value":"test-only-token","sensitive":true}]),
        );
        let signed_in = binding(&base, home);
        persist(&file, &signed_in, true);
        let cosmetic = entry(
            json!({"agentId":"devin","customModels":["new"],"displayName":"D"}),
            base["environment"].clone(),
        );
        assert!(read(&file, &binding(&cosmetic, home)));
        assert!(
            !std::fs::read_to_string(&file)
                .unwrap()
                .contains("test-only-token")
        );

        for changed in [
            binding(
                &entry(
                    json!({"agentId":"other-agent"}),
                    base["environment"].clone(),
                ),
                home,
            ),
            binding(
                &entry(
                    json!({"agentId":"devin","authMethodId":"enterprise"}),
                    base["environment"].clone(),
                ),
                home,
            ),
            binding(
                &entry(
                    json!({"agentId":"devin","commandPath":"/other/devin"}),
                    base["environment"].clone(),
                ),
                home,
            ),
            binding(
                &entry(
                    json!({"agentId":"devin"}),
                    json!([{"name":"DEVIN_TOKEN","value":"different","sensitive":true}]),
                ),
                home,
            ),
            binding(&base, |name| {
                (name == "HOME").then(|| "/home/other".to_owned())
            }),
        ] {
            persist(&file, &signed_in, true);
            assert!(!read(&file, &changed));
            assert!(!read(&file, &signed_in), "a changed binding is forgotten");
        }
    }

    #[test]
    fn damaged_confirmation_is_ignored_and_instances_stay_apart() {
        let dir = tempfile::tempdir().unwrap();
        let userdata = dir.path().join("userdata");
        assert_ne!(path(&userdata, "acp_devin"), path(&userdata, "acp_other"));
        assert!(path(&userdata, "acp_devin").starts_with(dir.path().join("caches")));
        let file = path(&userdata, "acp_devin");
        persist(&file, "b", true);
        assert!(read(&file, "b"));
        std::fs::write(&file, "invalid").unwrap();
        assert!(!read(&file, "b"));
    }

    #[test]
    fn only_an_unknown_installed_enabled_entry_reports_a_remembered_sign_in() {
        let dir = tempfile::tempdir().unwrap();
        let userdata = dir.path().join("userdata");
        set(&userdata, "acp_devin", true);
        let mut unknown = json!({"installed":true,"enabled":true,"auth":{"status":"unknown"}});
        apply(&userdata, "acp_devin", unknown.as_object_mut().unwrap());
        assert_eq!(unknown["auth"]["status"], "authenticated");
        let mut missing = json!({"installed":false,"auth":{"status":"unknown"}});
        apply(&userdata, "acp_devin", missing.as_object_mut().unwrap());
        assert_eq!(missing["auth"]["status"], "unknown");
        let mut signed_out = json!({"installed":true,"auth":{"status":"unauthenticated"}});
        apply(&userdata, "acp_devin", signed_out.as_object_mut().unwrap());
        assert!(!get(&userdata, "acp_devin"));
    }
}
