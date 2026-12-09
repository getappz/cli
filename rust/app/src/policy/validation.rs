use serde_json::{Map, Value};
use std::collections::HashSet;
use std::sync::OnceLock;

type Result<T> = std::result::Result<T, String>;

fn schema(asset: &str) -> Value {
    serde_json::from_str::<Value>(asset).expect("embedded schema")["schema"].clone()
}

fn settings_schema() -> &'static Value {
    static DEFINITIONS: OnceLock<Value> = OnceLock::new();
    DEFINITIONS.get_or_init(|| schema(include_str!("settings-schema.json")))
}

pub(crate) fn validate_setting(key: &str, value: &Value) -> Option<Value> {
    checked(value, settings_schema()["properties"].get(key)?, key).ok()
}

pub(crate) fn validate_project_override(key: &str, value: &Value) -> Option<Value> {
    let spec = settings_schema()["properties"]["projectSettingsOverrides"]["anyOf"][0]
        ["additionalProperties"]["properties"].get(key)?;
    checked(value, spec, key).ok()
}

// Validate while restoring schema field order for the installed-policy fingerprint.
fn checked(value: &Value, spec: &Value, path: &str) -> Result<Value> {
    let invalid = || format!("invalid value at {path}");
    if let Some(variants) = spec["anyOf"].as_array() {
        return variants
            .iter()
            .find_map(|s| checked(value, s, path).ok())
            .ok_or_else(invalid);
    }
    if let Some(parts) = spec["allOf"].as_array() {
        for s in parts {
            checked(value, s, path)?;
        }
    }
    if let Some(options) = spec["enum"].as_array() {
        if !options.contains(value) {
            return Err(invalid());
        }
    }
    let good = match spec["type"].as_str() {
        Some("object") => value.is_object(),
        Some("array") => value.is_array(),
        Some("number") => value.is_number(),
        Some("integer") => value.as_f64().is_some_and(|v| v.fract() == 0.0),
        Some("string") => value.is_string(),
        Some("boolean") => value.is_boolean(),
        Some("null") => value.is_null(),
        _ => true,
    };
    if !good {
        return Err(invalid());
    }
    if let Some(n) = value.as_f64() {
        if spec["minimum"].as_f64().is_some_and(|v| n < v)
            || spec["exclusiveMinimum"].as_f64().is_some_and(|v| n <= v)
            || spec["maximum"].as_f64().is_some_and(|v| n > v)
        {
            return Err(invalid());
        }
    }
    if let Some(s) = value.as_str() {
        let n = s.encode_utf16().count() as u64;
        if spec["minLength"].as_u64().is_some_and(|v| n < v)
            || spec["maxLength"].as_u64().is_some_and(|v| n > v)
        {
            return Err(invalid());
        }
    }
    if let Some(items) = value.as_array() {
        let n = items.len() as u64;
        if spec["minItems"].as_u64().is_some_and(|v| n < v)
            || spec["maxItems"].as_u64().is_some_and(|v| n > v)
        {
            return Err(invalid());
        }
        return items
            .iter()
            .enumerate()
            .map(|(i, v)| checked(v, &spec["items"], &format!("{path}[{i}]")))
            .collect::<Result<Vec<_>>>()
            .map(Value::Array);
    }
    if let Some(obj) = value.as_object() {
        if let Some(required) = spec["required"].as_array() {
            for k in required.iter().filter_map(Value::as_str) {
                if !obj.contains_key(k) {
                    return Err(format!("missing {path}.{k}"));
                }
            }
        }
        let fields = spec["properties"].as_object();
        let mut ordered = Map::new();
        if let Some(fields) = fields {
            for (k, s) in fields {
                if let Some(v) = obj.get(k) {
                    ordered.insert(k.clone(), checked(v, s, &format!("{path}.{k}"))?);
                }
            }
        }
        for (k, v) in obj {
            if ordered.contains_key(k) {
                continue;
            }
            let extra = &spec["additionalProperties"];
            if extra == &Value::Bool(false) || (extra == &Value::Bool(true) && fields.is_some()) {
                return Err(format!("unknown key {path}.{k}"));
            }
            ordered.insert(k.clone(), checked(v, extra, &format!("{path}.{k}"))?);
        }
        return Ok(Value::Object(ordered));
    }
    Ok(value.clone())
}

fn nonblank(value: &mut Value, field: &str) -> Result<()> {
    let text = value.as_str().unwrap_or("").trim().to_owned();
    if text.is_empty() {
        return Err(format!("{field} cannot be empty"));
    }
    *value = Value::String(text);
    Ok(())
}
fn spec_at<'a>(mut s: &'a Value, path: &[&str]) -> Option<&'a Value> {
    for k in path {
        if let Some(variants) = s["anyOf"].as_array() {
            s = variants.iter().find(|v| v["type"] == "object")?;
        }
        s = s["properties"].get(*k).or_else(|| {
            s["additionalProperties"]
                .is_object()
                .then(|| &s["additionalProperties"])
        })?;
    }
    Some(s)
}
fn adds(existing: &Value, v: &Value) -> bool {
    existing.is_object()
        && v.as_object().is_some_and(|values| {
            values
                .iter()
                .any(|(k, x)| existing.get(k).is_none_or(|old| adds(old, x)))
        })
}
fn contains_secret(value: &Value) -> bool {
    match value {
        Value::Array(a) => a.iter().any(contains_secret),
        Value::Object(o) => {
            (o.get("sensitive") == Some(&Value::Bool(true))
                && o.get("redacted") != Some(&Value::Bool(true))
                && o.get("value")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty()))
                || o.values().any(contains_secret)
        }
        _ => false,
    }
}
fn settings(doc: &Value) -> Result<()> {
    let Some(settings) = doc["settings"].as_object() else {
        return Ok(());
    };
    let definitions = schema(include_str!("settings-schema.json"));
    let defaults: Value = serde_json::from_str(include_str!("defaults.json")).unwrap();
    let modes = [
        "approval-required",
        "auto-accept-edits",
        "auto",
        "full-access",
    ];
    for (key, entry) in settings {
        let parts: Vec<_> = key.split('.').collect();
        let head = parts[0];
        let locked = entry["locked"] == true;
        let v = &entry["value"];
        if parts.contains(&"") {
            return Err(format!("\"{key}\" is not a settings path"));
        }
        if [
            "projectSettingsOverrides",
            "projectAgentBrowserAccessOverrides",
            "projectAutoPullOverrides",
            "projectScriptOverrides",
        ]
        .contains(&head)
        {
            return Err(format!(
                "\"{key}\" is not a setting this version can manage"
            ));
        }
        if head == "observability" {
            return Err(format!(
                "\"{key}\" is resolved at startup from each user's environment, settings file and desktop bootstrap input, which a policy cannot override"
            ));
        }
        if head == "compactIdleThreads" {
            return Err("\"compactIdleThreads\" follows \"idleCompaction\"; manage \"idleCompaction\" instead".into());
        }
        if locked
            && (key.starts_with("storageCleanup.worktree") || key == "storageCleanup")
            && settings
                .get("worktreeCleanup")
                .is_none_or(|s| s["locked"] != true)
        {
            return Err(format!(
                "\"{key}\" can be overridden by \"worktreeCleanup\"; lock \"worktreeCleanup\" too"
            ));
        }
        if locked && head == "providerInstances" && parts.len() > 2 {
            return Err(format!(
                "\"{key}\" is one field of a provider instance whose fields override each other; lock the whole instance instead"
            ));
        }
        let Some(spec) = spec_at(&definitions, &parts) else {
            return Err(format!(
                "\"{key}\" is not a setting this version can manage, or its value is invalid"
            ));
        };
        if checked(v, spec, key).is_err() {
            return Err("a managed setting has a value of the wrong type".into());
        }
        if (1..parts.len()).any(|i| {
            spec_at(&definitions, &parts[..i])
                .is_some_and(|s| checked(&Value::Null, s, key).is_ok())
        }) {
            return Err(format!(
                "\"{key}\" is inside a setting that can be empty; manage \"{head}\" as a whole"
            ));
        }
        if contains_secret(v) {
            return Err("a managed setting holds a credential, which every user can read in the policy; deploy credentials another way".into());
        }
        let old = parts.iter().try_fold(&defaults, |node, k| node.get(*k));
        if !locked && old.map_or(parts.len() > 1, |x| adds(x, v)) {
            return Err(format!(
                "\"{key}\" adds entries users could not remove; lock it instead"
            ));
        }
        if key == "defaultRuntimeMode"
            && let Some(ceiling) = doc["limits"]["maxRuntimeMode"].as_str()
            && modes.iter().position(|m| Some(*m) == v.as_str())
                > modes.iter().position(|m| *m == ceiling)
        {
            return Err("\"defaultRuntimeMode\" is above \"limits.maxRuntimeMode\"".into());
        }
    }
    Ok(())
}

pub(super) fn validate(input: Value) -> Result<Value> {
    let mut doc = checked(
        &input,
        &schema(include_str!("policy-schema.json")),
        "policy",
    )?;
    nonblank(&mut doc["organization"], "organization")?;
    if let Some(v) = doc.get_mut("supportUrl") {
        nonblank(v, "supportUrl")?;
    }
    if let Some(limits) = doc.get_mut("limits") {
        if let Some(feed) = limits.get_mut("updates").and_then(|v| v.get_mut("feedUrl")) {
            nonblank(feed, "limits.updates.feedUrl")?;
            if !regex::Regex::new(r"(?i)^https://[^\s/]+")
                .unwrap()
                .is_match(feed.as_str().unwrap())
            {
                return Err("limits.updates.feedUrl must be an https URL".into());
            }
        }
        if let Some(p) = limits.get_mut("providers") {
            let drivers: Value = serde_json::from_str(include_str!("drivers.json")).unwrap();
            if let Some(list) = p.get_mut("allowedDrivers").and_then(Value::as_array_mut) {
                for d in list {
                    nonblank(d, "allowedDrivers")?;
                    let d = d.as_str().unwrap();
                    if d != "grok" && drivers.get(d).is_none() {
                        return Err(format!("\"{d}\" in allowedDrivers is not a known provider"));
                    }
                }
            }
            if let Some(pins) = p.get_mut("instances").and_then(Value::as_object_mut) {
                for (d, pin) in pins {
                    if d != "grok" && drivers.get(d).is_none() {
                        return Err(format!("\"{d}\" in instances is not a known provider"));
                    }
                    for k in ["binaryPath", "launchArgs"] {
                        if let Some(v) = pin.get_mut(k) {
                            nonblank(v, k)?;
                            if d != "grok" && drivers[d][k] != true {
                                return Err(format!(
                                    "the {} provider has no {k} setting",
                                    drivers[d]["label"].as_str().unwrap()
                                ));
                            }
                        }
                    }
                    let mut seen = HashSet::new();
                    if let Some(env) = pin.get_mut("environment").and_then(Value::as_array_mut) {
                        for e in env {
                            nonblank(&mut e["name"], "environment.name")?;
                            let name = e["name"].as_str().unwrap();
                            if name.len() > 128
                                || !name.bytes().enumerate().all(|(i, c)| {
                                    c == b'_'
                                        || c.is_ascii_alphabetic()
                                        || (i > 0 && c.is_ascii_digit())
                                })
                            {
                                return Err(format!(
                                    "invalid environment variable in instances.{d}"
                                ));
                            }
                            if !seen.insert(if cfg!(windows) {
                                name.to_ascii_uppercase()
                            } else {
                                name.to_owned()
                            }) && d != "grok"
                            {
                                return Err(format!(
                                    "instances.{d}.environment repeats a variable"
                                ));
                            }
                        }
                    }
                }
            }
        }
    }
    settings(&doc)?;
    Ok(doc)
}
