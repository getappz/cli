use serde_json::{Map, Value, json};

fn persistence(value: &str) -> Option<&'static str> {
    let value = value.to_ascii_lowercase();
    if value.contains("session") {
        Some("acceptForSession")
    } else if ["always", "permanent", "forever", "persistent"]
        .iter()
        .any(|word| value.contains(word))
    {
        Some("acceptAlways")
    } else {
        None
    }
}

fn options(field: &Value) -> Vec<(&str, Option<&str>)> {
    if let Some(items) = field["oneOf"].as_array() {
        return items
            .iter()
            .filter_map(|item| Some((item["const"].as_str()?, item["title"].as_str())))
            .collect();
    }
    field["enum"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(index, item)| Some((item.as_str()?, field["enumNames"][index].as_str())))
        .collect()
}

fn persistence_field(key: &str, field: &Value) -> bool {
    persistence(key).is_some()
        || key.eq_ignore_ascii_case("persist")
        || ["title", "description"]
            .iter()
            .any(|name| field[name].as_str().and_then(persistence).is_some())
}

pub(super) fn result(params: &Value, decision: &str) -> Value {
    if matches!(decision, "decline" | "cancel") {
        return json!({"action":decision});
    }
    if params["mode"] != "form" || !params["requestedSchema"].is_object() {
        return json!({"action":"cancel"});
    }
    let persist = match decision {
        "acceptForSession" => Some("session"),
        "acceptAlways" => Some("always"),
        _ => None,
    };
    let schema = &params["requestedSchema"];
    let mut content = Map::new();
    static ALLOW_ONCE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    for (key, field) in schema["properties"].as_object().into_iter().flatten() {
        let selected = options(field).into_iter().find(|(value, _)| {
            if persist.is_some() {
                persistence(value) == Some(decision)
            } else {
                ALLOW_ONCE.get_or_init(|| regex::Regex::new(
                    r"(?i)^(?:once|accept|approve|allow)(?:[_\s-]*(?:once(?:[_\s-]*only)?|this[_\s-]*time))?$"
                ).unwrap()).is_match(value.trim())
            }
        });
        let value = if let Some((value, _)) = selected {
            json!(value)
        } else if field["type"] == "boolean" && persistence_field(key, field) {
            json!(decision == "acceptAlways")
        } else {
            field["default"].clone()
        };
        if !value.is_null() {
            content.insert(key.clone(), value);
        }
    }
    if schema["required"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|key| key.as_str().is_none_or(|key| !content.contains_key(key)))
    {
        return json!({"action":"cancel"});
    }
    let mut response = json!({"action":"accept"});
    if schema.is_object() {
        response["content"] = Value::Object(content);
    }
    if let Some(persist) = persist {
        response["_meta"] = json!({"persist":persist});
    }
    response
}

pub(super) fn describe(params: &Value, projection: &mut Value) {
    let meta = &params["_meta"];
    projection["appName"] = [
        &meta["app_name"],
        &meta["appName"],
        &meta["app"],
        &meta["target"]["app"],
        &meta["target"]["name"],
        &meta["tool_params"]["app_name"],
        &meta["tool_params"]["app"],
        &meta["connector_name"],
        &meta["connectorName"],
        &params["serverName"],
    ]
    .into_iter()
    .find(|value| value.as_str().is_some_and(|name| !name.trim().is_empty()))
    .cloned()
    .unwrap_or_else(|| "MCP server".into());
    projection["itemId"] = format!(
        "mcp-elicitation:{}",
        params["serverName"].as_str().unwrap_or("mcp")
    )
    .into();
    let mut choices = vec![
        json!({"decision":"cancel","label":"Cancel"}),
        json!({"decision":"decline","label":"Decline"}),
    ];
    for (decision, default) in [
        ("acceptForSession", "Always allow this session"),
        ("acceptAlways", "Always allow"),
    ] {
        let meta_persist = &meta["persist"];
        let advertised = meta_persist.as_str().and_then(persistence) == Some(decision)
            || meta_persist
                .as_array()
                .into_iter()
                .flatten()
                .any(|value| value.as_str().and_then(persistence) == Some(decision))
            || (decision == "acceptAlways" && meta["allowPersistentApproval"] == true);
        let field_label = params["requestedSchema"]["properties"]
            .as_object()
            .into_iter()
            .flatten()
            .find_map(|(key, field)| {
                options(field)
                    .into_iter()
                    .find(|(value, _)| persistence(value) == Some(decision))
                    .map(|(_, label)| label.unwrap_or(default))
                    .or_else(|| {
                        (decision == "acceptAlways"
                            && field["type"] == "boolean"
                            && persistence_field(key, field))
                        .then(|| field["title"].as_str().unwrap_or(default))
                    })
            });
        if (advertised || field_label.is_some()) && result(params, decision)["action"] == "accept" {
            choices.push(json!({"decision":decision,"label":field_label.unwrap_or(default)}));
        }
    }
    choices.push(json!({"decision":"accept","label":"Approve"}));
    projection["options"] = json!(choices);
}
