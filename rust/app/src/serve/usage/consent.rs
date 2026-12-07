use super::{PROVIDERS, Path, Value, enabled, instances, json};
use crate::serve::rpc_config;

pub(in crate::serve) fn client_instances(saved: &Value) -> Value {
    let mut projected = json!({});
    for (driver, _) in PROVIDERS {
        for (id, instance) in instances(saved, driver) {
            let mut entry = json!({"driver":driver,"enabled":enabled(&instance)});
            for key in ["displayName", "accentColor", "usageAccess"] {
                if let Some(value) = instance[key]
                    .as_str()
                    .filter(|value| !value.trim().is_empty())
                {
                    entry[key] = value.trim().into();
                }
            }
            projected[id] = entry;
        }
    }
    projected
}

pub(in crate::serve) fn client_providers(
    dir: &Path,
    saved: &Value,
    settings: &Value,
    diagnostics: bool,
) -> Value {
    let providers: Vec<_> = settings["providerInstances"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(id, entry)| {
            let enabled = entry["enabled"] == true;
            let mut provider = json!({
                "instanceId":id,"driver":entry["driver"],"enabled":enabled,"installed":false,
                "status":if enabled { "warning" } else { "disabled" },"version":null,
                "auth":{"status":"unknown"},"checkedAt":"1970-01-01T00:00:00.000Z","models":[],
            });
            for key in ["displayName", "accentColor"] {
                if let Some(value) = entry.get(key) {
                    provider[key] = value.clone();
                }
            }
            if enabled && diagnostics && entry["driver"] == "codex" {
                if let Some(limits) = super::limits::get(dir, id, &saved["providerInstances"][id]) {
                    provider["installed"] = true.into();
                    provider["status"] = "ready".into();
                    provider["auth"] = limits["auth"].clone();
                    provider["checkedAt"] = limits["usageLimits"]["checkedAt"].clone();
                    provider["usageLimits"] = limits["usageLimits"].clone();
                }
            }
            provider
        })
        .collect();
    json!(providers)
}

pub(in crate::serve) fn is_consent_request(payload: &Value) -> bool {
    let mutation = &payload["providerInstanceMutation"];
    payload["patch"]
        .as_object()
        .is_some_and(serde_json::Map::is_empty)
        && mutation["operation"] == "upsert"
        && matches!(
            mutation["instance"]["usageAccess"].as_str(),
            Some("allowed" | "denied")
        )
}

pub(in crate::serve) fn save_consent(
    dir: &Path,
    mutation: &Value,
    authorized: impl Fn() -> bool,
) -> Result<Value, Value> {
    let error = || rpc_config::settings_error(dir, "write-file");
    let id = mutation["instanceId"]
        .as_str()
        .filter(|id| {
            id.len() <= 64
                && id.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        })
        .ok_or_else(error)?;
    let driver = mutation["instance"]["driver"]
        .as_str()
        .filter(|driver| PROVIDERS.iter().any(|(known, _)| known == driver))
        .ok_or_else(error)?;
    rpc_config::edit_settings(
        dir,
        &format!("providerInstances.{id}.usageAccess"),
        authorized,
        |settings| {
            let existing = settings["providerInstances"].get(id);
            if existing.is_some_and(|item| item["driver"] != driver || !enabled(item))
                || (existing.is_none() && id != driver)
            {
                return Err(error());
            }
            if existing.is_none() {
                settings["providerInstances"][id] = json!({"driver":driver});
            }
            settings["providerInstances"][id]["usageAccess"] =
                mutation["instance"]["usageAccess"].clone();
            Ok(())
        },
    )
}
