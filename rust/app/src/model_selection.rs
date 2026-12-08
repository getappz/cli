use serde_json::{Value, json};

const MAX_PROVIDER_SLUG: usize = 64;

pub(crate) const DEFAULT_MODEL_SELECTION: &str = "defaultModelSelection";

pub(crate) fn normalize_default(value: &Value) -> Option<Value> {
    if value.is_null() {
        Some(Value::Null)
    } else {
        normalize(value)
    }
}

/// The contract's `TrimmedNonEmptyString`.
pub(crate) fn trimmed(value: &Value) -> Option<String> {
    let text = value.as_str()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// The contract's `ModelSelection`: `provider` still names the instance for older callers, and
/// options arrive as a list or as a legacy object of strings and booleans.
pub(crate) fn normalize(value: &Value) -> Option<Value> {
    let object = value.as_object()?;
    let instance = match object.get("instanceId") {
        Some(instance) => instance,
        None => object
            .get("provider")
            .filter(|provider| provider.is_string())?,
    };
    let instance = trimmed(instance)?;
    let slug = instance
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic())
        && instance
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    (slug && instance.chars().count() <= MAX_PROVIDER_SLUG).then_some(())?;
    let mut stored = json!({"instanceId": instance, "model": trimmed(object.get("model")?)?});
    match object.get("options") {
        None | Some(Value::Null) => {}
        Some(Value::Array(options)) => {
            let options = options
                .iter()
                .map(|option| {
                    let value = match option.get("value")? {
                        Value::Bool(flag) => Value::Bool(*flag),
                        text => Value::String(trimmed(text)?),
                    };
                    Some(json!({"id": trimmed(option.get("id")?)?, "value": value}))
                })
                .collect::<Option<Vec<_>>>()?;
            stored["options"] = options.into();
        }
        Some(Value::Object(legacy)) => {
            let options: Vec<Value> = legacy
                .iter()
                .filter_map(|(key, value)| {
                    let id = key.trim();
                    let value = match value {
                        Value::Bool(flag) => Value::Bool(*flag),
                        Value::String(text) if !text.trim().is_empty() => {
                            Value::String(text.trim().to_owned())
                        }
                        _ => return None,
                    };
                    (!id.is_empty()).then(|| json!({"id": id, "value": value}))
                })
                .collect();
            stored["options"] = options.into();
        }
        Some(_) => return None,
    }
    Some(stored)
}
