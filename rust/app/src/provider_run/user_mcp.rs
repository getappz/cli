//! The user's saved MCP servers for one thread, as Node's `resolveAgentTools` resolves them
//! (project overrides, then the thread's, disabled ones dropped, stored secrets filled in), and
//! each provider's shape for them from Node's adapters.
use crate::mcp_server::mcp_servers::secret_name;
use serde_json::{Map, Value, json};
use std::{fs, path::Path};

/// Node's `ResolvedMcpServer`s, sorted by name.
pub(crate) fn resolve(dir: &Path, settings: &Value, project: Option<&str>, thread_overrides: &Value) -> Vec<Value> {
    let mut merged = settings["mcpServers"].as_object().cloned().unwrap_or_default();
    // Node's `mergeProjectMcpServers`: a project entry without a transport only switches one.
    if let Some(id) = project
        && let Some(entries) = settings["projectSettingsOverrides"][id]["mcpServers"].as_object()
    {
        for (name, entry) in entries {
            let enabled = entry["enabled"].as_bool().unwrap_or(true);
            if let Some(transport) = entry.get("transport") {
                merged.insert(name.clone(), json!({"enabled": enabled, "transport": transport}));
            } else if let Some(inherited) = merged.get_mut(name) {
                inherited["enabled"] = enabled.into();
            }
        }
    }
    let mut servers: Vec<Value> = merged
        .into_iter()
        .filter_map(|(name, server)| {
            let enabled = thread_overrides[&name].as_bool()
                .unwrap_or_else(|| server["enabled"].as_bool().unwrap_or(true));
            let mut transport = server.get("transport").filter(|_| enabled)?.clone();
            // The secret lives under the entry's owner: the project when it defines the transport.
            let owner = project.filter(|id| {
                settings["projectSettingsOverrides"][id]["mcpServers"][&name].get("transport").is_some()
            });
            materialize(dir, owner, &name, &mut transport);
            Some(json!({"name": name, "transport": transport}))
        })
        .collect();
    servers.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    servers
}

/// Node's `materializeMcpServerSecrets`: a value typed into the file wins over a stored one.
fn materialize(dir: &Path, project: Option<&str>, server: &str, transport: &mut Value) {
    let fill = |kind: &str, variable: &mut Value| {
        if variable["sensitive"] != true || variable["valueRedacted"] != true
            || !variable["value"].as_str().unwrap_or_default().is_empty()
        {
            return;
        }
        let name = if kind == "oauth" { "clientSecret" } else { variable["name"].as_str().unwrap_or_default() };
        let path = dir.join("secrets").join(format!("{}.bin", secret_name(project, server, kind, name)));
        variable["value"] = fs::read_to_string(path).unwrap_or_default().into();
    };
    let (key, kind) = if transport["type"] == "stdio" { ("env", "env") } else { ("headers", "header") };
    for variable in transport.get_mut(key).and_then(Value::as_array_mut).into_iter().flatten() {
        fill(kind, variable);
    }
    if let Some(secret) = transport.pointer_mut("/oauth/clientSecret") {
        fill("oauth", secret);
    }
}

/// Node's `mcpServerVariableRecord`: a redacted variable with no stored value is left out.
fn record(variables: &Value) -> Map<String, Value> {
    variables.as_array().into_iter().flatten()
        .filter(|v| !(v["valueRedacted"] == true && v["value"].as_str().unwrap_or_default().is_empty()))
        .map(|v| (v["name"].as_str().unwrap_or_default().to_owned(), v["value"].clone()))
        .collect()
}

fn pairs(variables: &Value) -> Value {
    record(variables).into_iter().map(|(name, value)| json!({"name": name, "value": value})).collect()
}

fn client_secret(transport: &Value) -> Option<&Value> {
    transport.pointer("/oauth/clientSecret/value").filter(|v| v.as_str().is_some_and(|s| !s.is_empty()))
}

/// Node's `claudeUserMcpServers`; Cursor's `cursorMcpServers` is the same without OAuth.
pub(crate) fn claude(server: &Value, oauth: bool) -> Value {
    let t = &server["transport"];
    if t["type"] == "stdio" {
        return json!({"type":"stdio","command":t["command"],"args":t["args"],"env":record(&t["env"])});
    }
    let mut config = json!({"type":"http","url":t["url"],"headers":record(&t["headers"])});
    if oauth && let Some(id) = t.pointer("/oauth/clientId") {
        config["oauth"] = json!({"clientId": id});
        if let Some(secret) = client_secret(t) {
            config["oauth"]["clientSecret"] = secret.clone();
        }
    }
    config
}

/// Node's `codexUserMcpServers`, without the `mcp_servers.` prefix.
pub(crate) fn codex(server: &Value) -> Value {
    let t = &server["transport"];
    if t["type"] == "stdio" {
        return json!({"command":t["command"],"args":t["args"],"env":record(&t["env"])});
    }
    let mut config = json!({"url":t["url"],"http_headers":record(&t["headers"])});
    if let Some(id) = t.pointer("/oauth/clientId") {
        config["oauth"] = json!({"client_id": id});
        if let Some(secret) = client_secret(t) {
            config["oauth"]["client_secret"] = secret.clone();
        }
    }
    config
}

/// Node's `acpUserMcpServers`.
pub(crate) fn acp(server: &Value) -> Value {
    let t = &server["transport"];
    if t["type"] == "stdio" {
        return json!({"name":server["name"],"command":t["command"],"args":t["args"],"env":pairs(&t["env"])});
    }
    json!({"type":"http","name":server["name"],"url":t["url"],"headers":pairs(&t["headers"])})
}

/// A JSON value as a TOML inline value, for `codex exec -c key=value`.
pub(crate) fn toml_inline(value: &Value) -> String {
    match value {
        Value::Object(map) => format!("{{{}}}", map.iter()
            .map(|(key, value)| format!("{} = {}", json!(key), toml_inline(value)))
            .collect::<Vec<_>>().join(", ")),
        Value::Array(items) => format!("[{}]", items.iter().map(toml_inline).collect::<Vec<_>>().join(", ")),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_project_and_thread_overrides_and_stored_secrets() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("secrets")).unwrap();
        fs::write(dir.path().join("secrets")
            .join(format!("{}.bin", secret_name(None, "gh", "env", "TOKEN"))), "s3cret").unwrap();
        let settings = json!({
            "mcpServers": {
                "gh": {"enabled": true, "transport": {"type":"stdio","command":"gh-mcp","args":["-v"],
                    "env":[{"name":"TOKEN","value":"","sensitive":true,"valueRedacted":true},
                           {"name":"GONE","value":"","sensitive":true,"valueRedacted":true}]}},
                "off": {"enabled": false, "transport": {"type":"http","url":"https://off","headers":[]}},
                "muted": {"enabled": true, "transport": {"type":"http","url":"https://m","headers":[]}},
            },
            "projectSettingsOverrides": {"p1": {"mcpServers": {
                "off": {"enabled": true},
                "web": {"enabled": true, "transport": {"type":"http","url":"https://web","headers":[],
                    "oauth":{"clientId":"cid"}}},
            }}},
        });
        let servers = resolve(dir.path(), &settings, Some("p1"), &json!({"muted": false}));
        let names: Vec<_> = servers.iter().map(|s| s["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["gh", "off", "web"]);
        assert_eq!(claude(&servers[0], true),
            json!({"type":"stdio","command":"gh-mcp","args":["-v"],"env":{"TOKEN":"s3cret"}}));
        assert_eq!(claude(&servers[2], true),
            json!({"type":"http","url":"https://web","headers":{},"oauth":{"clientId":"cid"}}));
        assert_eq!(claude(&servers[2], false), json!({"type":"http","url":"https://web","headers":{}}));
        assert_eq!(codex(&servers[2]), json!({"url":"https://web","http_headers":{},"oauth":{"client_id":"cid"}}));
        assert_eq!(acp(&servers[0]),
            json!({"name":"gh","command":"gh-mcp","args":["-v"],"env":[{"name":"TOKEN","value":"s3cret"}]}));
        assert_eq!(toml_inline(&codex(&servers[0])),
            r#"{"command" = "gh-mcp", "args" = ["-v"], "env" = {"TOKEN" = "s3cret"}}"#);
        assert!(resolve(dir.path(), &settings, None, &Value::Null).iter().all(|s| s["name"] != "web"));
    }
}
