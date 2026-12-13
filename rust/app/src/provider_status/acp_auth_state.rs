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
    let raw = entry["environment"].as_array().cloned().unwrap_or_default();
    let mut environment: Vec<Value> = raw.iter().map(decoded_variable).collect();
    environment.sort_by(|a, b| {
        locale_order(
            a["name"].as_str().unwrap_or(""),
            b["name"].as_str().unwrap_or(""),
        )
    });
    fields.insert("environment".into(), environment.into());
    // Node reads profiles from the launch environment, where instance variables win.
    let configured = |profile: &str| {
        raw.iter()
            .filter(|variable| {
                let name = variable["name"].as_str().unwrap_or("").trim();
                if cfg!(windows) {
                    name.eq_ignore_ascii_case(profile)
                } else {
                    name == profile
                }
            })
            .filter(|variable| variable.get("secret").is_none())
            .last()
            .map(|variable| variable["value"].as_str().unwrap_or("").to_owned())
    };
    fields.insert(
        "profiles".into(),
        PROFILES
            .iter()
            .map(|name| json!(configured(name).or_else(|| profiles(name))))
            .collect(),
    );
    hash(&Value::Object(fields))
}

/// The decoded `ProviderInstanceEnvironmentVariable` Node hashes: schema key order, defaults
/// filled, and a stored secret reference moved into `value`.
fn decoded_variable(stored: &Value) -> Value {
    let mut variable = serde_json::Map::new();
    variable.insert(
        "name".into(),
        json!(stored["name"].as_str().unwrap_or("").trim()),
    );
    let secret = stored.get("secret").filter(|secret| secret.is_object());
    variable.insert(
        "value".into(),
        secret
            .cloned()
            .unwrap_or_else(|| json!(stored["value"].as_str().unwrap_or(""))),
    );
    variable.insert(
        "sensitive".into(),
        json!(secret.is_some() || stored["sensitive"] == true),
    );
    if let Some(redacted) = stored
        .get("valueRedacted")
        .filter(|value| value.is_boolean())
    {
        variable.insert("valueRedacted".into(), redacted.clone());
    }
    Value::Object(variable)
}

/// `String.prototype.localeCompare` (ICU root collation) as far as names and ids need it:
/// punctuation before digits before letters, case second with lower case first.
pub(crate) fn locale_order(a: &str, b: &str) -> std::cmp::Ordering {
    let primary = |text: &str| -> Vec<u32> {
        text.chars()
            .map(|c| match c {
                '0'..='9' => 0x1_0000 + c as u32,
                c if c.is_alphabetic() => 0x2_0000 + c.to_lowercase().next().unwrap_or(c) as u32,
                _ => c as u32,
            })
            .collect()
    };
    let tertiary = |text: &str| -> Vec<bool> { text.chars().map(|c| c.is_uppercase()).collect() };
    primary(a)
        .cmp(&primary(b))
        .then_with(|| tertiary(a).cmp(&tertiary(b)))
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

    /// Expected hashes come from Node's `JSON.stringify` + SHA-256 over the decoded settings,
    /// so a sign-in Node recorded is still honoured.
    #[test]
    fn hashes_match_what_node_recorded() {
        let stored = entry(
            json!({"source":"local","commandArgs":["--acp"],"agentId":" devin ","customModels":["m"]}),
            json!([
                {"sensitive":true,"value":"tok","name":"b_KEY"},
                {"name":"A_B","value":"","secret":{"provider":"onepassword","reference":"op://x/y/z"}},
                {"name":"AB","value":"1"},
                {"name":"HOME","value":"/home/inst"},
            ]),
        );
        let host = |name: &str| match name {
            "HOME" => Some("/home/host".to_owned()),
            "APPDATA" => Some("C:/AppData".to_owned()),
            _ => None,
        };
        assert_eq!(
            binding(&stored, host),
            "6fed9a5ef91a094d4d750b4a605a7495fa5ac4ddcf8d254ac6e9ed895766f922"
        );
        assert!(path(Path::new("/t3/userdata"), "acp_devin").ends_with(
            "acp-auth-8c7323ff3b40ca87b7293cc6e7e4f11cb9cb840d00f5109fe86cde2ce1176c78.json"
        ));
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
