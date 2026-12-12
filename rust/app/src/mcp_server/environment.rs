//! MCP `t3_environment_read` and `t3_environment_preferences_update`, as Node's
//! `apps/server/src/mcp/toolkits/environment` serves them.
use super::access::{Failure, unavailable};
use crate::serve::rpc_config::{get_settings, save_settings};
use serde_json::{Map, Value, json};
use std::path::Path;

/// Node's `preferences`: the five preference settings, custom instructions cut to 4000
/// characters.
fn preferences(settings: &Value) -> Value {
    let mut out = Map::new();
    if let Some(mode) = settings
        .get("defaultThreadEnvMode")
        .filter(|v| !v.is_null())
    {
        out.insert("defaultThreadEnvMode".into(), mode.clone());
    }
    for key in ["newWorktreesStartFromOrigin", "enableProviderUpdateChecks"] {
        out.insert(key.into(), settings[key].clone());
    }
    out.insert(
        "backgroundActivity".into(),
        json!({"profile": settings["backgroundActivity"]["profile"]}),
    );
    let mut style = settings["sourceControlWritingStyle"].clone();
    let characters = style["customInstructions"]
        .as_str()
        .unwrap_or_default()
        .chars()
        .collect::<Vec<_>>();
    style["customInstructions"] = json!(characters.iter().take(4000).collect::<String>());
    style["truncated"] = json!(characters.len() > 4000);
    out.insert("sourceControlWritingStyle".into(), style);
    Value::Object(out)
}

/// `t3_environment_read`. `environment` is this server's descriptor.
pub(super) fn read(dir: &Path, environment: &Value) -> Value {
    json!({
        "environmentId": environment["environmentId"],
        "label": environment["label"],
        "serverVersion": environment["serverVersion"],
        "platform": environment["platform"],
        "preferences": preferences(&get_settings(dir)),
    })
}

/// The patch Node's tool schema decodes: known fields only.
fn patch(args: &Value) -> Result<Map<String, Value>, Failure> {
    let invalid = |name: &str| ("invalid_params", format!("Invalid {name}."));
    let mut patch = Map::new();
    for (key, value) in args.as_object().into_iter().flatten() {
        let valid = match key.as_str() {
            "defaultThreadEnvMode" => {
                value.is_null() || matches!(value.as_str(), Some("local" | "worktree"))
            }
            "newWorktreesStartFromOrigin" | "enableProviderUpdateChecks" => value.is_boolean(),
            "backgroundActivity" => matches!(
                value["profile"].as_str(),
                Some("balanced" | "performance" | "battery-saver")
            ),
            "sourceControlWritingStyle" => value.as_object().is_some_and(|style| {
                style.iter().all(|(field, v)| match field.as_str() {
                    "mode" => matches!(
                        v.as_str(),
                        Some("repo_conventions" | "conventional_commits" | "custom")
                    ),
                    "customInstructions" => v.is_string(),
                    "followChangeRequestTemplates" => v.is_boolean(),
                    _ => true,
                })
            }),
            _ => continue,
        };
        if !valid {
            return Err(invalid(key));
        }
        let value = match key.as_str() {
            "backgroundActivity" => json!({"profile": value["profile"]}),
            "sourceControlWritingStyle" => Value::Object(
                value
                    .as_object()
                    .into_iter()
                    .flatten()
                    .filter(|(field, _)| {
                        matches!(
                            field.as_str(),
                            "mode" | "customInstructions" | "followChangeRequestTemplates"
                        )
                    })
                    .map(|(field, v)| (field.clone(), v.clone()))
                    .collect(),
            ),
            _ => value.clone(),
        };
        patch.insert(key.clone(), value);
    }
    Ok(patch)
}

/// `t3_environment_preferences_update`. `check` is Node's `writesEnvironment` caller check.
pub(super) fn update_preferences(
    dir: &Path,
    args: &Value,
    check: impl Fn() -> Result<(), Failure>,
) -> Result<Value, Failure> {
    let patch = patch(args)?;
    check()?;
    let saved = save_settings(dir, &json!({"patch": patch}), || true).map_err(|_| unavailable())?;
    Ok(preferences(&saved))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn reads_and_updates_preferences_as_node_does() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let environment = json!({"environmentId":"env","label":"Box","serverVersion":"1.2.3",
            "platform":{"os":"linux","arch":"x64"},"capabilities":{}});
        let out = read(dir, &environment);
        assert_eq!(
            out,
            json!({"environmentId":"env","label":"Box","serverVersion":"1.2.3",
            "platform":{"os":"linux","arch":"x64"},
            "preferences":{
                "newWorktreesStartFromOrigin":true,
                "enableProviderUpdateChecks":true,
                "backgroundActivity":{"profile":"balanced"},
                "sourceControlWritingStyle":{"mode":"repo_conventions","customInstructions":"",
                    "followChangeRequestTemplates":true,"truncated":false},
            }})
        );

        let long = "é".repeat(4001);
        let updated = update_preferences(
            dir,
            &json!({"environmentId":null,"defaultThreadEnvMode":"worktree",
                "enableProviderUpdateChecks":false,"backgroundActivity":{"profile":"performance"},
                "sourceControlWritingStyle":{"mode":"custom","customInstructions":format!("  {long} ")}}),
            || Ok(()),
        )
        .unwrap();
        assert_eq!(updated["defaultThreadEnvMode"], "worktree");
        assert_eq!(updated["enableProviderUpdateChecks"], false);
        assert_eq!(
            updated["backgroundActivity"],
            json!({"profile":"performance"})
        );
        let style = &updated["sourceControlWritingStyle"];
        assert_eq!(style["mode"], "custom");
        assert_eq!(style["customInstructions"], "é".repeat(4000));
        assert_eq!(style["truncated"], true);
        assert_eq!(read(dir, &environment)["preferences"], updated);
        let saved: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("settings.json")).unwrap()).unwrap();
        assert!(saved.get("environmentId").is_none());

        // `customInstructions: ''` clears it; null inherits the thread mode again.
        let cleared = update_preferences(
            dir,
            &json!({"defaultThreadEnvMode":null,"sourceControlWritingStyle":{"customInstructions":""}}),
            || Ok(()),
        )
        .unwrap();
        assert!(cleared.get("defaultThreadEnvMode").is_none());
        assert_eq!(
            cleared["sourceControlWritingStyle"]["customInstructions"],
            ""
        );
        assert_eq!(cleared["sourceControlWritingStyle"]["mode"], "custom");

        for args in [
            json!({"defaultThreadEnvMode":"remote"}),
            json!({"backgroundActivity":{"profile":"custom"}}),
            json!({"sourceControlWritingStyle":{"mode":"loud"}}),
        ] {
            assert_eq!(
                update_preferences(dir, &args, || Err(("capability_denied", "no".into())))
                    .unwrap_err()
                    .0,
                "invalid_params",
                "{args}"
            );
        }
        assert_eq!(
            update_preferences(dir, &json!({}), || Err(("capability_denied", "no".into())))
                .unwrap_err()
                .0,
            "capability_denied"
        );
    }
}
