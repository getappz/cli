use crate::model_selection::{DEFAULT_MODEL_SELECTION, normalize_default};
use serde_json::{Map, Value, json};
use std::sync::OnceLock;

const DEFAULTS: &str = "defaultProjectScripts";
const OVERRIDES: &str = "projectSettingsOverrides";
const LEGACY: &str = "projectScriptOverrides";
const FOLDED: &str = "projectSettingsFolded";
const MCP_SERVERS: &str = "mcpServers";
pub(crate) const LEGACY_OVERRIDES: [(&str, &str); 3] = [
    (LEGACY, DEFAULTS),
    ("projectAutoPullOverrides", "defaultAutoPull"),
    (
        "projectAgentBrowserAccessOverrides",
        "enableAgentBrowserAccess",
    ),
];
const EXTRA_OVERRIDES: &[&str] = &[
    "worktreeCleanup",
    "defaultRuntimeMode",
    "defaultThreadEnvMode",
    "defaultAutoPull",
    "enableAgentBrowserAccess",
    "enableAgentDeviceAccess",
    "textGenerationModelSelection",
    "threadTitleInstructions",
    "sourceControlWriterModelSelection",
    "reviewGuideModelSelection",
    "reviewGuideInstructions",
    "sourceControlWritingStyle",
    "removeAgentCreditsOnMerge",
    "pullRequestMergeMethod",
    "sidebarAutoSettleOnMerge",
    "sidebarAutoSettleAfterDays",
    "sidebarAutoSettleKeepPullRequests",
    "continueThreadsAfterServerUpdate",
    "responseStreamingMode",
    "speechProjectCustomWords",
    "providerInstances",
    "disabledSkills",
];
pub(crate) const WORKTREE_SETTINGS: [&str; 5] = [
    "newWorktreesStartFromOrigin",
    "worktreeSubmodules",
    "branchNamingMode",
    "branchNamePrefix",
    "branchNameInstructions",
];

pub(crate) fn normalize_worktree_setting(key: &str, value: &Value) -> Option<Value> {
    match key {
        "newWorktreesStartFromOrigin" => value.as_bool().map(Value::from),
        "worktreeSubmodules"
            if value.is_null()
                || matches!(value.as_str(), Some("recursive" | "top-level" | "none")) =>
        {
            Some(value.clone())
        }
        "branchNamingMode" if matches!(value.as_str(), Some("static" | "semantic" | "custom")) => {
            Some(value.clone())
        }
        "branchNamePrefix" | "branchNameInstructions" => {
            value.as_str().map(|text| text.trim().into())
        }
        _ => None,
    }
}

fn override_field(key: &str, value: &Value) -> Option<Value> {
    match key {
        DEFAULTS => scripts(value),
        MCP_SERVERS => crate::mcp_server::mcp_servers::settings::project_servers(value),
        DEFAULT_MODEL_SELECTION
        | "sourceControlWriterModelSelection"
        | "reviewGuideModelSelection" => normalize_default(value),
        "textGenerationModelSelection" => crate::model_selection::normalize(value),
        "threadTitleInstructions" | "reviewGuideInstructions" => {
            value.as_str().map(|text| text.trim().into())
        }
        key if EXTRA_OVERRIDES.contains(&key) => {
            crate::policy_cli::validate_project_override(key, value)
        }
        _ => normalize_worktree_setting(key, value).filter(|value| !value.is_null()),
    }
}

fn known_override(key: &str) -> bool {
    matches!(key, DEFAULTS | DEFAULT_MODEL_SELECTION | MCP_SERVERS)
        || WORKTREE_SETTINGS.contains(&key)
        || EXTRA_OVERRIDES.contains(&key)
}

fn resolve<'a>(settings: &'a Value, project: &str, stored: &'a Value) -> &'a Value {
    if let Some(scripts) = settings[OVERRIDES][project].get(DEFAULTS) {
        return scripts;
    }
    if settings[FOLDED] != true {
        match settings[LEGACY].get(project) {
            Some(scripts) if !scripts.is_null() => return scripts,
            None if stored.as_array().is_some_and(|scripts| !scripts.is_empty()) => return stored,
            _ => {}
        }
    }
    &settings[DEFAULTS]
}

/// Whether a project's default branch follows its upstream. `stored` is the record's old flag.
pub(crate) fn auto_pull(settings: &Value, project: &str, stored: bool) -> bool {
    let found = settings[OVERRIDES][project]["defaultAutoPull"]
        .as_bool()
        .or_else(|| {
            (settings[FOLDED] != true).then_some(())?;
            settings["projectAutoPullOverrides"][project]
                .as_bool()
                .or(stored.then_some(true))
        });
    found.unwrap_or_else(|| settings["defaultAutoPull"] == true)
}

/// Puts the default model and actions Settings holds for a project onto its record.
pub(crate) fn overlay(settings: &Value, project: &mut Value) {
    let id = project["id"].as_str().unwrap_or_default().to_owned();
    let model = settings[OVERRIDES][&id]
        .get(DEFAULT_MODEL_SELECTION)
        .cloned()
        .or_else(|| (settings[FOLDED] != true).then(|| project["defaultModelSelection"].clone()));
    let actions = resolve(settings, &id, &project["scripts"]).clone();
    project["defaultModelSelection"] = model.unwrap_or_default();
    project["scripts"] = if actions.is_null() {
        json!([])
    } else {
        actions
    };
}

pub(crate) fn settle_command(settings: &Value, project: &str, stored: &Value) -> Option<String> {
    let scripts = scripts(resolve(settings, project, stored))?;
    let script = scripts
        .as_array()?
        .iter()
        .find(|script| script["runOnSettle"] == true)?;
    script["command"].as_str().map(str::to_owned)
}

pub(crate) fn setup_script(settings: &Value, project: &str, stored: &Value) -> Option<Value> {
    let scripts = scripts(resolve(settings, project, stored))?;
    let found = scripts
        .as_array()?
        .iter()
        .find(|script| script["runOnWorktreeCreate"] == true)?;
    Some(found.clone())
}

pub(crate) fn expose(saved: &Value, client: &mut Value) {
    client[DEFAULTS] = scripts(&saved[DEFAULTS]).unwrap_or_else(|| json!([]));
    client[FOLDED] = json!(saved[FOLDED] == true);
    client[OVERRIDES] = Value::Object(
        entries(&saved[OVERRIDES])
            .filter_map(|(id, entry)| {
                let fields: Map<String, Value> = entries(entry)
                    .filter_map(|(key, value)| Some((key.clone(), override_field(key, value)?)))
                    .collect();
                (!fields.is_empty()).then(|| (id.clone(), Value::Object(fields)))
            })
            .collect(),
    );
    for (legacy, field) in LEGACY_OVERRIDES {
        let mut derived: Map<String, Value> = entries(&saved[legacy])
            .filter_map(|(id, value)| Some((id.clone(), override_field(field, value)?)))
            .collect();
        for (id, entry) in entries(&client[OVERRIDES]) {
            if let Some(value) = entry.get(field) {
                derived.insert(id.clone(), value.clone());
            }
        }
        client[legacy] = derived.into();
    }
}

/// What a project mutation saves to that project's override.
pub(crate) enum ProjectDefaults {
    /// Sets (`Some`) or clears (`None`) fields, keeping the others.
    Set(Vec<(&'static str, Option<Value>)>),
    /// The project was deleted. Only the cleanup rule for its threads' worktrees stays.
    Forget,
}

pub(crate) fn save_project(
    saved: &mut Value,
    project: &str,
    defaults: &ProjectDefaults,
) -> Option<()> {
    let ProjectDefaults::Set(changes) = defaults else {
        if let Some(overrides) = saved.get_mut(OVERRIDES).and_then(Value::as_object_mut) {
            match overrides
                .get(project)
                .and_then(|entry| entry.get("worktreeCleanup"))
                .cloned()
            {
                Some(cleanup) => {
                    overrides.insert(project.into(), json!({"worktreeCleanup":cleanup}));
                }
                None => {
                    overrides.shift_remove(project);
                }
            }
        }
        return Some(());
    };
    let mut entry: Map<String, Value> = entries(&saved[OVERRIDES][project])
        .filter(|(key, value)| override_field(key, value).is_some())
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    for (field, value) in changes {
        match value {
            Some(value) => entry.insert((*field).into(), value.clone()),
            None => entry.shift_remove(*field),
        };
    }
    let mut patched = Map::new();
    patched.insert(project.into(), entry.into());
    patch(saved, OVERRIDES, &patched.into())
}

pub(crate) fn patch(saved: &mut Value, key: &str, value: &Value) -> Option<()> {
    if key == DEFAULTS {
        saved[DEFAULTS] = scripts(value)?;
        return Some(());
    }
    let legacy_field = LEGACY_OVERRIDES.iter().find(|(legacy, _)| *legacy == key);
    for (id, patch) in value.as_object()? {
        nonempty(id)?;
        let overrides = object(saved, OVERRIDES)?;
        let mut next = overrides
            .get(id)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if let Some((_, field)) = legacy_field {
            if patch.is_null() {
                next.shift_remove(*field);
            } else {
                next.insert((*field).into(), override_field(field, patch)?);
            }
        } else if patch.is_null() {
            next.clear();
        } else {
            let fields = patch.as_object()?;
            next.retain(|field, _| {
                !known_override(field)
                    || field == "providerInstances" && !fields.contains_key(field)
            });
            for (field, value) in fields {
                if known_override(field) {
                    next.insert(field.clone(), override_field(field, value)?);
                }
            }
        }
        let inherits_scripts = !next.contains_key(DEFAULTS);
        if next.is_empty() {
            overrides.shift_remove(id);
        } else {
            overrides.insert(id.clone(), next.into());
        }
        for (legacy, _) in LEGACY_OVERRIDES {
            if (key == OVERRIDES || key == legacy)
                && let Some(map) = saved.get_mut(legacy).and_then(Value::as_object_mut)
            {
                map.shift_remove(id);
            }
        }
        // Until legacy rows are folded, null means inherit instead of restoring old scripts.
        if matches!(key, OVERRIDES | LEGACY) && inherits_scripts && saved[FOLDED] != true {
            object(saved, LEGACY)?.insert(id.clone(), Value::Null);
        }
    }
    Some(())
}

pub(crate) fn apply_policy(saved: &mut Value) -> Result<(), String> {
    static POLICY: OnceLock<Result<Option<Value>, String>> = OnceLock::new();
    let policy = POLICY.get_or_init(|| {
        crate::policy_cli::installed_policy().map(|policy| policy.map(|(_, value)| value))
    });
    if let Some(policy) = policy.as_ref().map_err(Clone::clone)? {
        for key in [DEFAULTS, OVERRIDES, LEGACY, FOLDED, DEFAULT_MODEL_SELECTION] {
            let entry = &policy["settings"][key];
            if let Some(value) = entry.get("value") {
                if entry["locked"] == true || saved.get(key).is_none() {
                    saved[key] = value.clone();
                }
            }
        }
    }
    Ok(())
}

fn entries(value: &Value) -> impl Iterator<Item = (&String, &Value)> {
    value.as_object().into_iter().flatten()
}

fn object<'a>(value: &'a mut Value, key: &str) -> Option<&'a mut Map<String, Value>> {
    value
        .as_object_mut()?
        .entry(key)
        .or_insert_with(|| json!({}))
        .as_object_mut()
}

fn nonempty(value: &str) -> Option<&str> {
    (!value.trim().is_empty() && value == value.trim() && !value.contains('\0')).then_some(value)
}

pub(crate) fn scripts(value: &Value) -> Option<Value> {
    let mut cleaned = Vec::new();
    for script in value.as_array()? {
        for key in ["id", "name", "command"] {
            nonempty(script.get(key)?.as_str()?)?;
        }
        if !matches!(
            script.get("icon")?.as_str()?,
            "play" | "test" | "lint" | "configure" | "build" | "debug"
        ) {
            return None;
        }
        script.get("runOnWorktreeCreate")?.as_bool()?;
        let mut entry = Map::new();
        for key in ["id", "name", "command", "icon", "runOnWorktreeCreate"] {
            entry.insert(key.into(), script[key].clone());
        }
        for key in ["runOnSettle", "stopOnSettle", "async", "autoOpenPreview"] {
            if let Some(value) = script.get(key) {
                entry.insert(key.into(), json!(value.as_bool()?));
            }
        }
        if let Some(url) = script.get("previewUrl") {
            entry.insert("previewUrl".into(), json!(nonempty(url.as_str()?)?));
        }
        cleaned.push(Value::Object(entry));
    }
    Some(json!(cleaned))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_pull_takes_the_project_override_then_the_old_flags_then_the_default() {
        let mut settings = json!({"defaultAutoPull":true});
        assert!(auto_pull(&settings, "p", false));
        settings[OVERRIDES]["p"]["defaultAutoPull"] = false.into();
        assert!(!auto_pull(&settings, "p", true));
        let mut old = json!({});
        assert!(auto_pull(&old, "p", true));
        old["projectAutoPullOverrides"]["p"] = false.into();
        assert!(!auto_pull(&old, "p", true));
        old[FOLDED] = true.into();
        assert!(!auto_pull(&old, "p", true));
    }
}
