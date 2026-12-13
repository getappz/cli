//! MCP `t3_mcp_servers_read` and `t3_mcp_server_update`, as Node's
//! `apps/server/src/mcp/toolkits/environment` serves them. Sensitive values live in the secret
//! store under Node's `mcpServerSecretName`, never in settings.json.
pub(crate) mod settings;

use super::access::{Failure, unavailable};
use crate::serve::rpc_config::{edit_settings_with_secrets, effective_saved_settings};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::{Map, Value, json};
use std::{fs, path::Path, sync::Mutex};

/// Node holds the caller thread's command lock through an update.
static UPDATING: Mutex<()> = Mutex::new(());

fn invalid(message: &str) -> Failure {
    ("invalid_request", message.into())
}

/// Where a server lives: `None` for the environment, or one project's overrides.
pub(crate) fn secret_name(project: Option<&str>, server: &str, kind: &str, variable: &str) -> String {
    let encode = |value: &str| URL_SAFE_NO_PAD.encode(value);
    let owner = project.map_or("env".into(), |id| format!("project-{}", encode(id)));
    format!("mcp-{owner}-{}-{kind}-{}", encode(server), encode(variable))
}

/// Each variable of an entry with its kind (`env`, `header` or `oauth`); the OAuth client
/// secret is named `clientSecret`.
fn variables(entry: &Value) -> Vec<(&'static str, String, &Value)> {
    let transport = &entry["transport"];
    let list = |key: &str, kind: &'static str| {
        transport[key]
            .as_array()
            .into_iter()
            .flatten()
            .map(move |v| (kind, v["name"].as_str().unwrap_or_default().to_owned(), v))
    };
    match transport["type"].as_str() {
        Some("stdio") => list("env", "env").collect(),
        Some("http") => list("headers", "header")
            .chain(
                transport["oauth"]
                    .get("clientSecret")
                    .map(|v| ("oauth", "clientSecret".to_owned(), v)),
            )
            .collect(),
        _ => Vec::new(),
    }
}

/// Whether a sensitive value is there once Node materializes stored secrets.
fn stored(dir: &Path, variable: &Value, name: &str) -> bool {
    let value = variable["value"].as_str().unwrap_or_default();
    !value.is_empty()
        || variable["valueRedacted"] == true
            && fs::metadata(dir.join("secrets").join(format!("{name}.bin")))
                .is_ok_and(|meta| meta.len() > 0)
}

/// Node's `mcpServersView`: a secret only as `{ stored }`.
fn view(dir: &Path, project: Option<&str>, servers: &Value) -> Value {
    let mut out = Map::new();
    for (server, entry) in servers.as_object().into_iter().flatten() {
        let shown = |kind: &str, variable: &Value| {
            let name = variable["name"].as_str().unwrap_or_default();
            if variable["sensitive"] == true {
                let secret = secret_name(project, server, kind, name);
                json!({"stored": stored(dir, variable, &secret)})
            } else {
                json!(variable["value"].as_str().unwrap_or_default())
            }
        };
        let values = |key: &str, kind: &str| {
            Value::Object(
                entry["transport"][key]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|v| {
                        (
                            v["name"].as_str().unwrap_or_default().to_owned(),
                            shown(kind, v),
                        )
                    })
                    .collect(),
            )
        };
        let enabled = entry["enabled"].as_bool().unwrap_or(true);
        let transport = &entry["transport"];
        let item = match transport["type"].as_str() {
            Some("stdio") => json!({"enabled":enabled,"command":transport["command"],
                "args":transport["args"].as_array().cloned().unwrap_or_default(),
                "env":values("env","env")}),
            Some("http") => {
                let mut item = json!({"enabled":enabled,"url":transport["url"],
                    "headers":values("headers","header")});
                if let Some(oauth) = transport.get("oauth") {
                    item["oauth"] = json!({"clientId": oauth["clientId"]});
                    if let Some(secret) = oauth.get("clientSecret") {
                        item["oauth"]["clientSecret"] = if secret["sensitive"] == true {
                            json!({"stored": stored(dir, secret, &secret_name(project, server, "oauth", "clientSecret"))})
                        } else {
                            secret["value"].clone()
                        };
                    }
                }
                item
            }
            _ => json!({"enabled":enabled}),
        };
        out.insert(server.clone(), item);
    }
    json!({ "servers": out })
}

fn servers<'a>(settings: &'a Value, project: Option<&str>) -> &'a Value {
    match project {
        None => &settings["mcpServers"],
        Some(id) => &settings["projectSettingsOverrides"][id]["mcpServers"],
    }
}

fn require_project(dir: &Path, id: &str) -> Result<(), Failure> {
    let db =
        Connection::open_with_flags(dir.join("statev2.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|_| unavailable())?;
    db.query_row(
        "SELECT 1 FROM projection_projects WHERE project_id=?1 AND deleted_at IS NULL",
        [id],
        |_| Ok(()),
    )
    .optional()
    .map_err(|_| unavailable())?
    .ok_or_else(|| invalid("The project was not found."))
}

fn thread_project(dir: &Path, thread: &str) -> Result<Option<String>, Failure> {
    Connection::open_with_flags(dir.join("statev2.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY)
        .and_then(|db| {
            db.query_row(
                "SELECT project_id FROM orchestration_v2_projection_threads WHERE thread_id=?1",
                [thread],
                |row| row.get(0),
            )
            .optional()
        })
        .map_err(|_| unavailable())
}

fn project_arg(args: &Value) -> Result<Option<&str>, Failure> {
    match args.get("projectId") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(id)) if !id.trim().is_empty() => Ok(Some(id.trim())),
        Some(_) => Err(("invalid_params", "Invalid projectId.".into())),
    }
}

/// `t3_mcp_servers_read`.
pub(super) fn read(dir: &Path, args: &Value) -> Result<Value, Failure> {
    let project = project_arg(args)?;
    if let Some(id) = project {
        require_project(dir, id)?;
    }
    let settings = effective_saved_settings(dir);
    Ok(view(dir, project, servers(&settings, project)))
}

/// A trimmed, non-blank string, as Node's `TrimmedNonEmptyString` decodes it.
fn trimmed(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(Into::into)
}

fn server_name(args: &Value) -> Option<String> {
    valid_name(args["name"].as_str()?)
}

/// `name` as Node's `McpServerName` decodes it.
fn valid_name(name: &str) -> Option<String> {
    let name = name.trim().to_owned();
    let mut chars = name.chars();
    (name.len() <= 48
        && chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
        && !matches!(name.as_str(), "t3-code" | "t3-code-direct"))
    .then_some(name)
}

/// A written value: a string, `{ secretRef, prefix? }` or `{ stored: true }`.
fn valid_value(value: &Value) -> bool {
    match value {
        Value::String(_) => true,
        Value::Object(o) if o.contains_key("secretRef") => {
            o["secretRef"].is_string() && o.get("prefix").is_none_or(Value::is_string)
        }
        Value::Object(o) => o.get("stored") == Some(&Value::Bool(true)),
        _ => false,
    }
}

/// The `server` argument as Node's tool schema decodes it: known fields only, trimmed.
fn decode_server(server: &Value) -> Option<Map<String, Value>> {
    let o = server.as_object()?;
    let mut out = Map::new();
    if let Some(enabled) = o.get("enabled") {
        out.insert("enabled".into(), Value::Bool(enabled.as_bool()?));
    }
    for key in ["command", "url"] {
        if let Some(v) = o.get(key) {
            out.insert(key.into(), trimmed(v)?.into());
        }
    }
    if let Some(args) = o.get("args") {
        let args = args.as_array()?;
        args.iter().all(Value::is_string).then_some(())?;
        out.insert("args".into(), args.clone().into());
    }
    for key in ["env", "headers"] {
        if let Some(record) = o.get(key) {
            let mut decoded = Map::new();
            for (name, value) in record.as_object()? {
                let name = trimmed(&json!(name))?;
                valid_value(value).then_some(())?;
                decoded.insert(name, value.clone());
            }
            out.insert(key.into(), decoded.into());
        }
    }
    if let Some(oauth) = o.get("oauth") {
        let mut decoded = json!({"clientId": trimmed(&oauth["clientId"])?});
        if let Some(secret) = oauth.get("clientSecret") {
            valid_value(secret).then_some(())?;
            decoded["clientSecret"] = secret.clone();
        }
        out.insert("oauth".into(), decoded);
    }
    Some(out)
}

/// Node's `mcpServerConfig`. Stored values become redacted sensitive variables; the save keeps
/// their secrets.
fn server_config(
    dir: &Path,
    server: &Map<String, Value>,
    existing: Option<&Value>,
    project: Option<&str>,
    name: &str,
    // The calling thread's project, whose saved secrets a `secretRef` may spend.
    caller: Option<&str>,
) -> Result<Value, Failure> {
    let (command, url) = (server.get("command"), server.get("url"));
    if command.is_none() == url.is_none() {
        return Err(invalid("Give either `command` or `url`."));
    }
    if command.is_some() && server.contains_key("headers") {
        return Err(invalid("`headers` go with `url`."));
    }
    if url.is_some() && (server.contains_key("args") || server.contains_key("env")) {
        return Err(invalid("`args` and `env` go with `command`."));
    }
    if command.is_some() && server.contains_key("oauth") {
        return Err(invalid("`oauth` goes with `url`."));
    }
    let entries = server
        .get(if command.is_some() { "env" } else { "headers" })
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    // Keys are stored per transport (env or header), so one survives only on the same transport.
    let previous = existing.filter(|entry| {
        entry["transport"]["type"].as_str()
            == Some(if command.is_some() { "stdio" } else { "http" })
    });
    let previous_secret = |kind: &str, variable: &str| {
        previous.into_iter().flat_map(variables).any(|(k, n, v)| {
            k == kind
                && n == variable
                && v["sensitive"] == true
                && stored(dir, v, &secret_name(project, name, kind, variable))
        })
    };
    let kind = if command.is_some() { "env" } else { "header" };
    for (variable, value) in &entries {
        if value.get("stored").is_some() && !previous_secret(kind, variable) {
            return Err(invalid(&format!("No secret is stored for {variable}.")));
        }
        if value.get("secretRef").is_some() && caller.is_none() {
            return Err(no_thread());
        }
    }
    let oauth_secret = server
        .get("oauth")
        .and_then(|oauth| oauth.get("clientSecret"));
    if let Some(secret) = oauth_secret {
        if secret.get("stored").is_some() && !previous_secret("oauth", "clientSecret") {
            return Err(invalid("No OAuth client secret is stored for this server."));
        }
        if secret.get("secretRef").is_some() && caller.is_none() {
            return Err(no_thread());
        }
    }
    let variable = |name: &str, value: &Value| -> Result<Value, Failure> {
        if let Some(text) = value.as_str() {
            return Ok(json!({"name":name,"value":text,"sensitive":false}));
        }
        let Some(reference) = value["secretRef"].as_str() else {
            return Ok(json!({"name":name,"value":"","sensitive":true,"valueRedacted":true}));
        };
        let secret = crate::provider_jobs::secret_request::consume(dir, reference, caller.unwrap_or_default())
            .map_err(invalid)?;
        let prefix = value["prefix"].as_str().unwrap_or_default();
        Ok(json!({"name":name,"value":format!("{prefix}{secret}"),"sensitive":true}))
    };
    let list = entries
        .iter()
        .map(|(n, v)| variable(n, v))
        .collect::<Result<Vec<_>, _>>()?;
    let enabled = server.get("enabled").cloned().unwrap_or(json!(true));
    if let Some(command) = command {
        return Ok(
            json!({"enabled":enabled,"transport":{"type":"stdio","command":command,
            "args":server.get("args").cloned().unwrap_or(json!([])),"env":list}}),
        );
    }
    let mut transport = json!({"type":"http","url":url,"headers":list});
    if let Some(oauth) = server.get("oauth") {
        transport["oauth"] = json!({"clientId": oauth["clientId"]});
        if let Some(secret) = oauth_secret {
            let mut secret = variable("clientSecret", secret)?;
            secret.as_object_mut().unwrap().remove("name");
            transport["oauth"]["clientSecret"] = secret;
        }
    }
    Ok(json!({"enabled":enabled,"transport":transport}))
}

fn no_thread() -> Failure {
    invalid("A `secretRef` can only be used from the thread that asked for it.")
}

/// Takes each value a `secretRef` supplied out of the entry, to be written to the secret store.
fn take_secrets(entry: &mut Value, project: Option<&str>, server: &str) -> Vec<(String, Option<String>)> {
    let transport = &mut entry["transport"];
    let (key, kind) = match transport["type"].as_str() {
        Some("stdio") => ("env", "env"),
        Some("http") => ("headers", "header"),
        _ => return Vec::new(),
    };
    let mut taken = Vec::new();
    let mut take = |kind: &str, name: &str, variable: &mut Value| {
        if variable["sensitive"] == true
            && variable["valueRedacted"] != true
            && let Some(value) = variable["value"].as_str().filter(|v| !v.is_empty()).map(str::to_owned)
        {
            taken.push((secret_name(project, server, kind, name), Some(value)));
            variable["value"] = "".into();
            variable["valueRedacted"] = true.into();
        }
    };
    for variable in transport[key].as_array_mut().into_iter().flatten() {
        let name = variable["name"].as_str().unwrap_or_default().to_owned();
        take(kind, &name, variable);
    }
    if let Some(secret) = transport.pointer_mut("/oauth/clientSecret") {
        take("oauth", "clientSecret", secret);
    }
    taken
}

/// Node's `projectServerEntry`: its own server, or with only `enabled`, a switch on the
/// environment's.
fn project_entry(
    dir: &Path,
    server: &Map<String, Value>,
    existing: Option<&Value>,
    inherited: Option<&Value>,
    project: &str,
    name: &str,
    caller: Option<&str>,
) -> Result<Value, Failure> {
    if server.contains_key("command") || server.contains_key("url") {
        return server_config(dir, server, existing, Some(project), name, caller);
    }
    if ["args", "env", "headers"]
        .iter()
        .any(|key| server.contains_key(*key))
    {
        return Err(invalid(
            "Give `command` or `url`, or only `enabled` to switch the environment's.",
        ));
    }
    if inherited.is_none() {
        return Err(invalid(
            "The environment has no server by that name to switch.",
        ));
    }
    Ok(json!({"enabled": server.get("enabled").cloned().unwrap_or(json!(true))}))
}

/// The secret-store changes `planMcpServerSecrets` makes when one entry is replaced: a kept
/// value typed into the file moves to the store; a secret the new entry no longer has is removed.
fn secret_changes(
    project: Option<&str>,
    name: &str,
    previous: Option<&Value>,
    next: Option<&Value>,
) -> Vec<(String, Option<String>)> {
    let kept = next
        .into_iter()
        .flat_map(variables)
        .filter(|(_, _, v)| v["valueRedacted"] == true)
        .map(|(kind, variable, _)| (kind, variable))
        .collect::<Vec<_>>();
    previous
        .into_iter()
        .flat_map(variables)
        .filter(|(_, _, v)| v["sensitive"] == true)
        .filter_map(|(kind, variable, v)| {
            let secret = secret_name(project, name, kind, &variable);
            if !kept.contains(&(kind, variable)) {
                return Some((secret, None));
            }
            let typed = v["value"].as_str().filter(|value| !value.is_empty());
            typed
                .filter(|_| v["valueRedacted"] != true)
                .map(|value| (secret, Some(value.to_owned())))
        })
        .collect()
}

/// `t3_mcp_server_update`. `check` is Node's `writesEnvironment` caller check, run again once
/// the lock is held.
pub(super) fn update(
    dir: &Path,
    args: &Value,
    thread: Option<&str>,
    check: impl Fn() -> Result<(), Failure>,
) -> Result<Value, Failure> {
    let project = project_arg(args)?;
    let name = server_name(args).ok_or(("invalid_params", "Invalid name.".into()))?;
    let server = match args.get("server") {
        Some(Value::Null) => None,
        Some(server) => {
            Some(decode_server(server).ok_or(("invalid_params", "Invalid server.".into()))?)
        }
        None => return Err(("invalid_params", "Invalid server.".into())),
    };
    check()?;
    let _held = UPDATING.lock().unwrap_or_else(|e| e.into_inner());
    check()?;
    if let Some(id) = project {
        require_project(dir, id)?;
    }
    let current = effective_saved_settings(dir);
    let previous = servers(&current, project).get(&name);
    let caller = thread.map(|thread| thread_project(dir, thread)).transpose()?.flatten();
    let caller = caller.as_deref();
    let mut entry = match (&server, project) {
        (None, _) => None,
        (Some(server), None) => Some(server_config(dir, server, previous, None, &name, caller)?),
        (Some(server), Some(id)) => Some(project_entry(
            dir,
            server,
            previous,
            current["mcpServers"].get(&name),
            id,
            &name,
            caller,
        )?),
    };
    let taken = entry
        .as_mut()
        .map_or_else(Vec::new, |entry| take_secrets(entry, project, &name));
    let managed = if project.is_some() {
        "projectSettingsOverrides"
    } else {
        "mcpServers"
    };
    edit_settings_with_secrets(dir, managed, |settings| {
        let root = settings.as_object_mut().ok_or(())?;
        let map = match project {
            None => root.entry("mcpServers"),
            Some(id) => root
                .entry("projectSettingsOverrides")
                .or_insert_with(|| json!({}))
                .as_object_mut()
                .ok_or(())?
                .entry(id)
                .or_insert_with(|| json!({}))
                .as_object_mut()
                .ok_or(())?
                .entry("mcpServers"),
        }
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or(())?;
        let replaced = match &entry {
            Some(entry) => map.insert(name.clone(), entry.clone()),
            None => map.shift_remove(&name),
        };
        let mut changes = secret_changes(
            project,
            &name,
            replaced.as_ref(),
            entry.as_ref(),
        );
        // Last, so a new value wins over one kept from the replaced entry.
        changes.extend(taken.iter().cloned());
        Ok(changes)
    })
    .map_err(|_| unavailable())?;
    Ok(view(
        dir,
        project,
        servers(&effective_saved_settings(dir), project),
    ))
}

#[cfg(test)]
mod tests;
