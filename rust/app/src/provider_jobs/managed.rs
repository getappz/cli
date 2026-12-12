use super::{Provider, Result, rank, resolve_instance, settings};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub(super) struct ExecutionPolicy {
    document: Value,
    pub(super) settings: Value,
}

impl ExecutionPolicy {
    pub(super) fn read(dir: &Path) -> Result<Self> {
        let document =
            crate::policy_cli::installed_policy()?.map_or(Value::Null, |(_, document)| document);
        let mut settings = settings(dir)?;
        if let Some(entries) = document["settings"].as_object() {
            if !settings.is_object() {
                return Err("Provider settings must be an object".into());
            }
            for locked in [false, true] {
                for (key, entry) in entries {
                    if entry["locked"] != locked {
                        continue;
                    }
                    let path: Vec<_> = key.split('.').collect();
                    if !matches!(
                        path[0],
                        "providerInstances"
                            | "defaultRuntimeMode"
                            | "defaultModelSelection"
                            | "fallbackModelSelection"
                    ) {
                        continue;
                    }
                    set_path(&mut settings, &path, &entry["value"], locked);
                    if locked
                        && path[0] != "providerInstances"
                        && let Some(projects) = settings
                            .get_mut("projectSettingsOverrides")
                            .and_then(Value::as_object_mut)
                    {
                        for project in projects
                            .values_mut()
                            .filter(|project| project.get(path[0]).is_some())
                        {
                            set_path(project, &path, &entry["value"], true);
                        }
                    }
                }
            }
        }
        Ok(Self { document, settings })
    }

    fn ceiling(&self) -> Option<&str> {
        self.document["limits"]["maxRuntimeMode"].as_str()
    }

    pub(super) fn default_mode<'a>(&'a self, mode: &'a str) -> Result<&'a str> {
        Ok(match self.ceiling() {
            Some(ceiling) if rank(mode)? > rank(ceiling)? => ceiling,
            _ => mode,
        })
    }

    pub(super) fn check_mode(&self, mode: &str) -> Result<()> {
        if let Some(ceiling) = self.ceiling() {
            let limit = rank(ceiling)?;
            if rank(mode)? > limit {
                let labels = ["Supervised", "Auto-accept edits", "Auto", "Full access"];
                return Err(format!(
                    "{} limits threads to {}.",
                    self.organization(),
                    labels[limit]
                )
                .into());
            }
        }
        Ok(())
    }

    fn organization(&self) -> &str {
        self.document["organization"]
            .as_str()
            .unwrap_or("Managed policy")
    }

    pub(super) fn allows_preview(&self) -> bool {
        self.document["limits"]["previewTunnel"] != false
    }

    /// The instance's provider and executable, plus the instance settings after the policy's
    /// pins, so launch configuration and environment come from the policy-adjusted item.
    pub(super) fn driver(&self, instance: &str) -> Result<(Provider, PathBuf, Value)> {
        let resolve = |item: &Value| {
            let (provider, executable) = resolve_instance(item, instance, false)?;
            Ok((provider, executable, item.clone()))
        };
        let item = &self.settings["providerInstances"][instance];
        let kind = item["driver"].as_str().unwrap_or(instance);
        let limits = &self.document["limits"]["providers"];
        if limits["allowedDrivers"]
            .as_array()
            .is_some_and(|drivers| !drivers.iter().any(|allowed| allowed == kind))
        {
            return Err(format!(
                "{}'s policy does not allow the {kind} provider.",
                self.organization()
            )
            .into());
        }
        let pin = &limits["instances"][kind];
        let owns_launch = self.ceiling().is_some();
        if !owns_launch && pin.is_null() {
            return resolve(item);
        }
        let locked = pin["locked"] == true;
        let mut item = item.as_object().cloned().unwrap_or_default();
        let mut config = match item.remove("config") {
            Some(Value::Object(config)) => config,
            _ => Default::default(),
        };
        if owns_launch {
            // A wrapper, launch arguments, or an instance environment could bypass the ceiling.
            for key in [
                "binaryPath",
                "launchArgs",
                "homePath",
                "shadowHomePath",
                "commandPath",
                "commandArgs",
                "serverUrl",
            ] {
                config.remove(key);
            }
            item.remove("environment");
        }
        if kind == "codex" && !pin.is_null() && (owns_launch || locked) {
            config.remove("setupMode");
        }
        for key in ["binaryPath", "launchArgs"] {
            if let Some(value) = pin.get(key)
                && (owns_launch || locked || unset(config.get(key)))
            {
                config.insert(key.into(), value.clone());
            }
        }
        if pin["environment"]
            .as_array()
            .is_some_and(|vars| !vars.is_empty())
        {
            // The standalone adapters cannot yet apply per-instance environment variables.
            return Err(
                "Managed provider environment overrides are unsupported by the native server"
                    .into(),
            );
        }
        item.insert("config".into(), Value::Object(config));
        let resolved = resolve(&Value::Object(item))?;
        // Refuse pinned arguments the adapter would reject, before a job is queued.
        let supervised = self
            .ceiling()
            .is_some_and(|ceiling| ceiling != "full-access");
        if pin.get("launchArgs").is_some()
            && crate::provider_run::launch_args(resolved.0, &resolved.2["config"], &[], supervised)
                .is_err()
        {
            return Err("Managed provider configuration requires an unsupported option".into());
        }
        Ok(resolved)
    }
}

fn unset(value: Option<&Value>) -> bool {
    value.is_none_or(|value| value.is_null() || value.as_str() == Some(""))
}

pub(crate) fn set_path(tree: &mut Value, path: &[&str], value: &Value, locked: bool) {
    let [head, tail @ ..] = path else { return };
    if tail.is_empty() {
        if locked || tree.get(*head).is_none() {
            tree[*head] = value.clone();
        }
    } else if tree.get(*head).is_none_or(Value::is_object) || locked {
        if !tree[*head].is_object() {
            tree[*head] = json!({});
        }
        set_path(&mut tree[*head], tail, value, locked);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adapter_launch_config_uses_the_managed_binary() {
        let mut policy = ExecutionPolicy {
            document: json!({"limits": {"maxRuntimeMode": "approval-required"}}),
            settings: json!({"providerInstances": {"custom": {
                "driver": "antigravity",
                "enabled": true,
                "config": {"binaryPath": "user-binary", "authMethod": "oauth-personal"}
            }}}),
        };
        let (_, executable, item) = policy.driver("custom").unwrap();
        let config = &item["config"];
        assert!(executable.as_os_str().is_empty());
        assert!(config.get("binaryPath").is_none());
        assert_eq!(config["authMethod"], "oauth-personal");
        policy.document["limits"]["providers"]["instances"]["antigravity"] =
            json!({"locked": true, "binaryPath": "admin-binary"});
        let (_, executable, item) = policy.driver("custom").unwrap();
        let config = &item["config"];
        assert_eq!(executable, Path::new("admin-binary"));
        assert_eq!(config["binaryPath"], "admin-binary");
    }

    #[test]
    fn pinned_launch_args_the_adapter_rejects_are_refused() {
        let mut policy = ExecutionPolicy {
            document: json!({"limits": {"providers": {"instances": {"codex": {
                "locked": true, "launchArgs": "--enable fixture"
            }}}}}),
            settings: json!({"providerInstances": {"codex": {"driver": "codex", "enabled": true}}}),
        };
        let (_, _, item) = policy.driver("codex").unwrap();
        assert_eq!(item["config"]["launchArgs"], "--enable fixture");
        policy.document["limits"]["providers"]["instances"]["codex"]["launchArgs"] =
            json!("--fixture-unsupported");
        assert_eq!(
            policy.driver("codex").unwrap_err().to_string(),
            "Managed provider configuration requires an unsupported option"
        );
    }

    #[test]
    fn ceiling_strips_user_launch_settings_from_the_launched_instance() {
        let policy = ExecutionPolicy {
            document: json!({"limits": {"maxRuntimeMode": "approval-required"}}),
            settings: json!({"providerInstances": {"codex": {
                "driver": "codex",
                "enabled": true,
                "environment": [{"name": "CODEX_HOME", "value": "user-home"}],
                "config": {"launchArgs": "--dangerously-bypass-approvals-and-sandbox", "homePath": "user-home"}
            }}}),
        };
        let (_, _, item) = policy.driver("codex").unwrap();
        assert!(item.get("environment").is_none());
        assert!(item["config"].get("launchArgs").is_none());
        assert!(item["config"].get("homePath").is_none());
    }

    #[test]
    fn modes_and_drivers_follow_the_policy() {
        let settings = json!({"providerInstances": {
            "codex": {"driver": "codex", "enabled": true},
            "claude": {"driver": "claudeAgent", "enabled": true}
        }});
        let open = ExecutionPolicy {
            document: Value::Null,
            settings: settings.clone(),
        };
        open.check_mode("full-access").unwrap();
        assert_eq!(open.default_mode("full-access").unwrap(), "full-access");
        open.driver("claude").unwrap();

        let managed = ExecutionPolicy {
            document: json!({"organization": "Corp", "limits": {
                "maxRuntimeMode": "auto-accept-edits",
                "providers": {"allowedDrivers": ["codex"]}
            }}),
            settings,
        };
        managed.check_mode("auto-accept-edits").unwrap();
        assert_eq!(
            managed.check_mode("full-access").unwrap_err().to_string(),
            "Corp limits threads to Auto-accept edits."
        );
        assert_eq!(
            managed.default_mode("full-access").unwrap(),
            "auto-accept-edits"
        );
        managed.driver("codex").unwrap();
        assert_eq!(
            managed.driver("claude").unwrap_err().to_string(),
            "Corp's policy does not allow the claudeAgent provider."
        );
    }
}
