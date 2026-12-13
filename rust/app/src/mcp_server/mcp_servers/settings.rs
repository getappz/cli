//! `mcpServers` as `server.updateSettings` saves and shows them: Node's `McpServerConfig` schema
//! and `apps/server/src/mcpServerSecrets.ts`.
use super::{secret_name, valid_name};
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::Path,
};

fn text(value: &Value) -> Option<Value> {
    let text = value.as_str()?.trim();
    (!text.is_empty()).then(|| text.into())
}

/// `value`, `sensitive`, `valueRedacted` and `storedAs` of a variable or OAuth client secret.
/// `renamed_variable` says whether `storedAs` names a variable too.
fn secret_fields(from: &Value, to: &mut Map<String, Value>, renamed_variable: bool) -> Option<()> {
    let value = from.get("value").map_or(Some(""), Value::as_str)?;
    let sensitive = from.get("sensitive").map_or(Some(false), Value::as_bool)?;
    to.insert("value".into(), value.into());
    to.insert("sensitive".into(), sensitive.into());
    if let Some(redacted) = from.get("valueRedacted") {
        to.insert("valueRedacted".into(), redacted.as_bool()?.into());
    }
    if let Some(stored) = from.get("storedAs") {
        let mut decoded = json!({"server": text(&stored["server"])?});
        if renamed_variable {
            decoded["variable"] = text(&stored["variable"])?;
        }
        to.insert("storedAs".into(), decoded);
    }
    Some(())
}

fn variables(transport: &Value, key: &str) -> Option<Value> {
    let Some(list) = transport.get(key) else {
        return Some(json!([]));
    };
    list.as_array()?
        .iter()
        .map(|variable| {
            let mut decoded = Map::from_iter([("name".to_owned(), text(&variable["name"])?)]);
            secret_fields(variable, &mut decoded, true)?;
            Some(Value::Object(decoded))
        })
        .collect()
}

fn transport(value: &Value) -> Option<Value> {
    match value["type"].as_str()? {
        "stdio" => {
            let args = value.get("args").cloned().unwrap_or(json!([]));
            args.as_array()?
                .iter()
                .all(Value::is_string)
                .then_some(())?;
            Some(
                json!({"type":"stdio","command":text(&value["command"])?,"args":args,
                "env":variables(value, "env")?}),
            )
        }
        "http" => {
            let mut decoded = json!({"type":"http","url":text(&value["url"])?,
                "headers":variables(value, "headers")?});
            if let Some(oauth) = value.get("oauth") {
                let mut client = json!({"clientId": text(&oauth["clientId"])?});
                if let Some(secret) = oauth.get("clientSecret") {
                    secret.is_object().then_some(())?;
                    let mut decoded = Map::new();
                    secret_fields(secret, &mut decoded, false)?;
                    client["clientSecret"] = decoded.into();
                }
                decoded["oauth"] = client;
            }
            Some(decoded)
        }
        _ => None,
    }
}

/// One server. A project's override may leave the transport out, to switch an inherited one.
fn entry(value: &Value, project: bool) -> Option<Value> {
    value.is_object().then_some(())?;
    let enabled = value.get("enabled").map_or(Some(true), Value::as_bool)?;
    let mut decoded = json!({"enabled": enabled});
    match value.get("transport") {
        Some(value) => decoded["transport"] = transport(value)?,
        None if project => {}
        None => return None,
    }
    Some(decoded)
}

/// A project override's `mcpServers` record.
pub(crate) fn project_servers(value: &Value) -> Option<Value> {
    value
        .as_object()?
        .iter()
        .map(|(name, server)| Some((valid_name(name)?, entry(server, true)?)))
        .collect::<Option<Map<_, _>>>()
        .map(Value::Object)
}

/// Each entry of the patch replaces the saved server, or removes it with `null`.
pub(crate) fn patch(saved: &mut Value, patch: &Value) -> Option<()> {
    let servers = saved
        .as_object_mut()?
        .entry("mcpServers")
        .or_insert_with(|| json!({}))
        .as_object_mut()?;
    for (name, server) in patch.as_object()? {
        let name = valid_name(name)?;
        if server.is_null() {
            servers.shift_remove(&name);
        } else {
            servers.insert(name, entry(server, false)?);
        }
    }
    Some(())
}

/// Every variable and OAuth client secret, with its project, server, kind and name.
fn each(settings: &mut Value, visit: &mut impl FnMut(Option<&str>, &str, &str, &str, &mut Value)) {
    fn servers(
        project: Option<&str>,
        record: &mut Value,
        visit: &mut impl FnMut(Option<&str>, &str, &str, &str, &mut Value),
    ) {
        for (server, entry) in record.as_object_mut().into_iter().flatten() {
            let Some(transport) = entry.get_mut("transport") else {
                continue;
            };
            let (key, kind) = match transport["type"].as_str() {
                Some("stdio") => ("env", "env"),
                Some("http") => ("headers", "header"),
                _ => continue,
            };
            let list = transport.get_mut(key).and_then(Value::as_array_mut);
            for variable in list.into_iter().flatten() {
                let name = variable["name"].as_str().unwrap_or_default().to_owned();
                visit(project, server, kind, &name, variable);
            }
            if let Some(secret) = transport.pointer_mut("/oauth/clientSecret") {
                visit(project, server, "oauth", "clientSecret", secret);
            }
        }
    }
    if let Some(record) = settings.get_mut("mcpServers") {
        servers(None, record, visit);
    }
    let overrides = settings
        .get_mut("projectSettingsOverrides")
        .and_then(Value::as_object_mut);
    for (id, entry) in overrides.into_iter().flatten() {
        if let Some(record) = entry.get_mut("mcpServers") {
            servers(Some(id), record, visit);
        }
    }
}

/// Puts what a client sees into `settings`: sensitive values blanked, flagged when one is stored.
/// `settings` already holds the decoded project overrides.
pub(crate) fn expose(saved: &Value, settings: &mut Value) {
    settings["mcpServers"] = Value::Object(
        saved["mcpServers"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(name, server)| Some((valid_name(name)?, entry(server, false)?)))
            .collect(),
    );
    each(settings, &mut |_, _, _, _, variable| {
        let Some(variable) = variable.as_object_mut() else {
            return;
        };
        if variable.get("sensitive") != Some(&Value::Bool(true)) {
            variable.shift_remove("valueRedacted");
            return;
        }
        let stored = variable.get("valueRedacted") == Some(&Value::Bool(true))
            || variable["value"]
                .as_str()
                .is_some_and(|value| !value.is_empty());
        variable.insert("value".into(), "".into());
        if stored {
            variable.insert("valueRedacted".into(), true.into());
        }
    });
}

/// Node's `planMcpServerSecrets`: redacts `next` for settings.json and returns the secrets to
/// write (`Some`) or remove. A redacted variable keeps its secret, which `storedAs` moves after a
/// rename; a typed value replaces it; an empty or plain one removes it.
pub(crate) fn plan(
    dir: &Path,
    current: &Value,
    next: &mut Value,
) -> io::Result<Vec<(String, Option<String>)>> {
    let mut stored = BTreeMap::new();
    each(
        &mut current.clone(),
        &mut |project, server, kind, name, variable| {
            if variable["sensitive"] == true {
                stored.insert(secret_name(project, server, kind, name), variable.clone());
            }
        },
    );
    let mut writes = BTreeMap::new();
    let mut kept = BTreeSet::new();
    let mut failed = None;
    each(next, &mut |project, server, kind, name, variable| {
        let secret = secret_name(project, server, kind, name);
        let Some(variable) = variable.as_object_mut() else {
            return;
        };
        let redacted = variable.shift_remove("valueRedacted") == Some(Value::Bool(true));
        let renamed = variable.shift_remove("storedAs");
        if variable.get("sensitive") != Some(&Value::Bool(true)) {
            return;
        }
        let typed = variable
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !typed.is_empty() {
            writes.insert(secret.clone(), typed.to_owned());
            kept.insert(secret);
        } else if redacted {
            let from = renamed.map_or_else(
                || secret.clone(),
                |old| {
                    let variable = old["variable"].as_str().unwrap_or("clientSecret");
                    secret_name(
                        project,
                        old["server"].as_str().unwrap_or_default(),
                        kind,
                        variable,
                    )
                },
            );
            let Some(previous) = stored.get(&from) else {
                return;
            };
            let inline = previous["value"].as_str().unwrap_or_default();
            if previous["valueRedacted"] != true && !inline.is_empty() {
                writes.insert(secret.clone(), inline.to_owned());
            } else if from != secret {
                match fs::read_to_string(dir.join("secrets").join(format!("{from}.bin"))) {
                    Ok(value) => drop(writes.insert(secret.clone(), value)),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => failed = Some(error),
                }
            }
            kept.insert(secret);
        } else {
            return;
        }
        variable.insert("value".into(), "".into());
        variable.insert("valueRedacted".into(), true.into());
    });
    if let Some(error) = failed {
        return Err(error);
    }
    Ok(stored
        .into_keys()
        .filter(|secret| !kept.contains(secret))
        .map(|secret| (secret, None))
        .chain(
            writes
                .into_iter()
                .map(|(secret, value)| (secret, Some(value))),
        )
        .collect())
}
