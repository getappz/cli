use super::{BTreeMap, Path, Value, json};
use crate::serve::usage;

pub(super) fn resolve(
    dir: &Path,
    id: &str,
    env: &mut BTreeMap<String, String>,
) -> Result<(), Value> {
    let error = |cause: String| json!({"_tag":"TerminalProviderEnvironmentError","providerInstanceId":id,"cause":cause});
    let mut settings = match std::fs::read_to_string(dir.join("settings.json")) {
        Ok(text) => crate::theme_cli::parse_settings(&text)
            .ok_or_else(|| error("Invalid server settings".into()))?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(err) => return Err(error(err.to_string())),
    };
    crate::project_scripts::apply_policy(&mut settings).map_err(error)?;
    let instance = settings["providerInstances"].get(id);
    // Match the implicit instances from Node's built-in registry. ACP requires explicit configuration.
    let driver = instance
        .and_then(|value| value["driver"].as_str())
        .or_else(|| {
            matches!(
                id,
                "codex"
                    | "claudeAgent"
                    | "cursor"
                    | "fx"
                    | "opencode"
                    | "antigravity"
                    | "kiro"
                    | "pi"
                    | "muse"
            )
            .then_some(id)
        })
        .ok_or_else(
            || json!({"_tag":"TerminalProviderInstanceNotFoundError","providerInstanceId":id}),
        )?;
    let instance = instance.unwrap_or(&Value::Null);
    for entry in instance["environment"].as_array().into_iter().flatten() {
        // The terminal resolver reads settings. Secret references are resolved only for provider runs.
        if entry.get("secret").is_some() {
            continue;
        }
        let (Some(name), Some(value)) = (entry["name"].as_str(), entry["value"].as_str()) else {
            continue;
        };
        if name.is_empty() || name.contains(['=', '\0']) || value.contains('\0') {
            return Err(error("Invalid provider environment variable".into()));
        }
        let name = if cfg!(windows) {
            name.to_ascii_uppercase()
        } else {
            name.to_owned()
        };
        let value = if matches!(
            name.as_str(),
            "CODEX_HOME" | "CLAUDE_CONFIG_DIR" | "GROK_HOME"
        ) {
            usage::expand_home(value).to_string_lossy().into_owned()
        } else {
            value.to_owned()
        };
        set(env, name, value);
    }
    let config = &instance["config"];
    let path = |field: &str| {
        config[field]
            .as_str()
            .map(str::trim)
            .filter(|path| !path.is_empty())
    };
    let home = match driver {
        "codex" => path("shadowHomePath")
            .or_else(|| path("homePath"))
            .map(|p| ("CODEX_HOME", p)),
        "claudeAgent" => path("homePath").map(|p| ("CLAUDE_CONFIG_DIR", p)),
        _ => None,
    };
    if let Some((name, path)) = home {
        let path =
            std::path::absolute(usage::expand_home(path)).map_err(|err| error(err.to_string()))?;
        set(env, name.into(), path.to_string_lossy().into_owned());
    }
    Ok(())
}

fn set(env: &mut BTreeMap<String, String>, name: String, value: String) {
    if cfg!(windows) {
        env.retain(|key, _| !key.eq_ignore_ascii_case(&name));
    }
    env.insert(name, value);
}
