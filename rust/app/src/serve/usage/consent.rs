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
        .filter_map(|(id, entry)| {
            // Only instances with real data are sent: a placeholder would read as a warning.
            if !(entry["enabled"] == true && diagnostics) {
                return None;
            }
            let limits = super::limits::get(dir, id, &saved["providerInstances"][id])?;
            let mut provider = json!({
                "instanceId":id,"driver":entry["driver"],"enabled":true,"installed":true,
                "status":"ready","version":null,
                "checkedAt":limits["usageLimits"]["checkedAt"],
                "usageLimits":limits["usageLimits"],"models":[],
            });
            if let Some(auth) = limits.get("auth") {
                provider["auth"] = auth.clone();
            }
            for key in ["displayName", "accentColor"] {
                if let Some(value) = entry.get(key) {
                    provider[key] = value.clone();
                }
            }
            Some(provider)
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
            if !settings["providerInstances"].is_null()
                && !settings["providerInstances"].is_object()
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn providers_without_resolved_data_are_not_sent_as_placeholders() {
        let dir = tempfile::tempdir().unwrap();
        let saved = json!({"providerInstances":{"codex":{"driver":"codex"},"claudeAgent":{"driver":"claudeAgent"}}});
        let settings = crate::serve::rpc_config::client_settings(&saved);
        assert!(
            !settings["providerInstances"]
                .as_object()
                .unwrap()
                .is_empty()
        );
        for diagnostics in [false, true] {
            let providers = client_providers(dir.path(), &saved, &settings, diagnostics);
            assert_eq!(providers, json!([]));
        }
    }

    #[test]
    fn consent_over_malformed_provider_instances_is_a_typed_error() {
        let dir = tempfile::tempdir().unwrap();
        let mutation =
            json!({"instanceId":"codex","instance":{"driver":"codex","usageAccess":"allowed"}});
        for text in [
            r#"{"providerInstances":"text"}"#,
            r#"{"providerInstances":[]}"#,
        ] {
            fs::write(dir.path().join("settings.json"), text).unwrap();
            let error = save_consent(dir.path(), &mutation, || true).unwrap_err();
            assert_eq!(error["_tag"], "ServerSettingsError", "{text}");
            assert_eq!(
                fs::read_to_string(dir.path().join("settings.json")).unwrap(),
                text
            );
        }
    }
}
