use crate::model_selection::{DEFAULT_MODEL_SELECTION, normalize_default};
use serde_json::{Map, Value, json};
use std::sync::OnceLock;

const DEFAULTS: &str = "defaultProjectScripts";
const OVERRIDES: &str = "projectSettingsOverrides";
const LEGACY: &str = "projectScriptOverrides";
const FOLDED: &str = "projectSettingsFolded";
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
        DEFAULT_MODEL_SELECTION => normalize_default(value),
        _ => normalize_worktree_setting(key, value).filter(|value| !value.is_null()),
    }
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

pub(crate) fn settle_command(settings: &Value, project: &str, stored: &Value) -> Option<String> {
    let scripts = scripts(resolve(settings, project, stored))?;
    let script = scripts
        .as_array()?
        .iter()
        .find(|script| script["runOnSettle"] == true)?;
    script["command"].as_str().map(str::to_owned)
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
    client[LEGACY] = Value::Object(
        entries(&saved[LEGACY])
            .filter_map(|(id, list)| {
                let list = if list.is_null() {
                    Value::Null
                } else {
                    scripts(list)?
                };
                Some((id.clone(), list))
            })
            .collect(),
    );
}

pub(crate) fn patch(saved: &mut Value, key: &str, value: &Value) -> Option<()> {
    if key == DEFAULTS {
        saved[DEFAULTS] = scripts(value)?;
        return Some(());
    }
    for (id, entry) in value.as_object()? {
        nonempty(id)?;
        let mut next = Map::new();
        match (key, entry) {
            (_, Value::Null) => {}
            (LEGACY, list) => {
                next.insert(DEFAULTS.into(), scripts(list)?);
            }
            (OVERRIDES, Value::Object(fields)) => {
                for (field, value) in fields {
                    next.insert(field.clone(), override_field(field, value)?);
                }
            }
            _ => return None,
        }
        let inherits_scripts = !next.contains_key(DEFAULTS);
        let overrides = object(saved, OVERRIDES)?;
        if !next.is_empty() || overrides.contains_key(id) {
            let entry = overrides
                .entry(id.clone())
                .or_insert_with(|| json!({}))
                .as_object_mut()?;
            entry.remove(DEFAULTS);
            if key == OVERRIDES {
                entry.remove(DEFAULT_MODEL_SELECTION);
                entry.retain(|field, _| !WORKTREE_SETTINGS.contains(&field.as_str()));
            }
            entry.extend(next);
            if entry.is_empty() {
                overrides.remove(id);
            }
        }
        // Until legacy rows are folded, null means inherit instead of restoring old scripts.
        if inherits_scripts && saved[FOLDED] != true {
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

fn scripts(value: &Value) -> Option<Value> {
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
