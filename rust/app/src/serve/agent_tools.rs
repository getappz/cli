//! `tools.list`: what a thread's sessions get, as Node's `listAgentTools`.

use rusqlite::OptionalExtension;
use serde_json::{Map, Value, json};
use std::path::Path;

/// `providers` is the server config's provider list.
pub(super) fn list(dir: &Path, providers: &Value, payload: &Value) -> Result<Value, String> {
    let thread_id = payload["threadId"].as_str();
    let failed = || match thread_id {
        Some(id) => format!("Couldn't read thread {id}."),
        None => "Couldn't read the project.".to_owned(),
    };
    let db = super::shell::open(dir).map_err(|_| failed())?;
    let thread = match thread_id {
        None => Value::Null,
        Some(id) => db
            .query_row(
                "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?1",
                [id],
                |row| row.get::<_, String>(0),
            )
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .ok_or_else(failed)?,
    };
    let project = thread["projectId"]
        .as_str()
        .or_else(|| payload["projectId"].as_str());
    // Some providers scan skills per folder: the thread's worktree or the project root.
    let cwd = match (thread["worktreePath"].as_str(), project) {
        (Some(path), _) => Some(path.to_owned()),
        (None, None) => None,
        (None, Some(id)) => db
            .query_row(
                "SELECT workspace_root FROM projection_projects WHERE project_id=?1 AND deleted_at IS NULL",
                [id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten(),
    };
    let settings = super::rpc_config::effective_saved_settings(dir);
    Ok(tools(
        &settings,
        project,
        &thread["toolOverrides"],
        providers,
        cwd.as_deref(),
    ))
}

/// The last switch in `switches` whose name matches, ignoring case.
fn switch(switches: &Value, name: &str) -> Option<bool> {
    let name = name.to_lowercase();
    switches
        .as_object()?
        .iter()
        .filter(|(key, _)| key.to_lowercase() == name)
        .filter_map(|(_, on)| on.as_bool())
        .next_back()
}

fn by_name(entry: &Value) -> (String, String) {
    let name = entry["name"].as_str().unwrap_or_default();
    (name.to_lowercase(), name.to_owned())
}

fn tools(
    settings: &Value,
    project: Option<&str>,
    thread: &Value,
    providers: &Value,
    cwd: Option<&str>,
) -> Value {
    let overrides = match project {
        Some(id) => &settings["projectSettingsOverrides"][id],
        None => &Value::Null,
    };
    let own = &overrides["mcpServers"];
    let mut merged: Map<String, Value> = settings["mcpServers"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    for (name, entry) in own.as_object().into_iter().flatten() {
        if entry.get("transport").is_some() {
            merged.insert(name.clone(), entry.clone());
        } else if let Some(inherited) = merged.get_mut(name) {
            inherited["enabled"] = entry["enabled"].clone();
        }
    }
    let mut servers: Vec<Value> = merged
        .iter()
        .map(|(name, server)| {
            let transport = &server["transport"];
            let summary = if transport["type"] == "stdio" {
                std::iter::once(&transport["command"])
                    .chain(transport["args"].as_array().into_iter().flatten())
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" ")
            } else {
                transport["url"].as_str().unwrap_or_default().to_owned()
            };
            let enabled = server["enabled"] != false;
            json!({
                "name":name,
                "summary":summary,
                "definedBy":if own[name].get("transport").is_some() { "project" } else { "settings" },
                "settingsEnabled":enabled,
                "enabled":thread["mcpServers"][name].as_bool().unwrap_or(enabled),
            })
        })
        .collect();
    servers.sort_by_cached_key(by_name);

    let disabled = |name: &str| {
        switch(&overrides["disabledSkills"], name).unwrap_or_else(|| {
            let name = name.to_lowercase();
            settings["disabledSkills"].as_array().is_some_and(|skills| {
                skills
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|skill| skill.to_lowercase() == name)
            })
        })
    };
    let mut skills: Vec<(String, Value)> = Vec::new();
    for provider in providers.as_array().into_iter().flatten() {
        let scanned = provider["workspaceSnapshots"]
            .as_array()
            .and_then(|snapshots| snapshots.iter().find(|s| s["cwd"].as_str() == cwd))
            .and_then(|snapshot| snapshot["skills"].as_array())
            .or_else(|| provider["skills"].as_array());
        for skill in scanned.into_iter().flatten() {
            let Some(name) = skill["name"].as_str().filter(|_| skill["enabled"] == true) else {
                continue;
            };
            let key = name.to_lowercase();
            let at = skills
                .iter()
                .position(|(k, _)| *k == key)
                .unwrap_or_else(|| {
                    let settings_disabled = disabled(name);
                    let off = switch(&thread["skills"], name).map_or(settings_disabled, |on| !on);
                    let mut entry = json!({"name":name,"providers":[],
                    "settingsEnabled":!settings_disabled,"enabled":!off});
                    if let Some(description) = skill.get("description").filter(|d| d.is_string()) {
                        entry["description"] = description.clone();
                    }
                    skills.push((key, entry));
                    skills.len() - 1
                });
            if let Some(list) = skills[at].1["providers"].as_array_mut()
                && !list.contains(&provider["instanceId"])
            {
                list.push(provider["instanceId"].clone());
            }
        }
    }
    let mut skills: Vec<Value> = skills.into_iter().map(|(_, skill)| skill).collect();
    skills.sort_by_cached_key(by_name);
    json!({"mcpServers":servers,"skills":skills})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_and_thread_overrides_apply_in_order() {
        let settings = json!({
            "mcpServers":{"web":{"enabled":true,"transport":{"type":"http","url":"https://x.test"}}},
            "disabledSkills":["Deploy"],
            "projectSettingsOverrides":{"p":{
                "mcpServers":{
                    "local":{"enabled":false,"transport":{"type":"stdio","command":"run","args":["-a"]}},
                    "gone":{"enabled":true},
                },
                "disabledSkills":{"deploy":false,"review":true},
            }},
        });
        let skill = |name: &str| json!({"name":name,"enabled":true});
        let providers = json!([
            {"instanceId":"a","skills":[skill("deploy"), skill("review")]},
            {"instanceId":"b","skills":[skill("unused")],
             "workspaceSnapshots":[{"cwd":"/w","skills":[skill("Deploy")]}]},
        ]);
        let thread = json!({"mcpServers":{"local":true},"skills":{"REVIEW":true}});
        assert_eq!(
            tools(&settings, Some("p"), &thread, &providers, Some("/w")),
            json!({
                "mcpServers":[
                    {"name":"local","summary":"run -a","definedBy":"project","settingsEnabled":false,"enabled":true},
                    {"name":"web","summary":"https://x.test","definedBy":"settings","settingsEnabled":true,"enabled":true},
                ],
                "skills":[
                    {"name":"deploy","providers":["a","b"],"settingsEnabled":true,"enabled":true},
                    {"name":"review","providers":["a"],"settingsEnabled":false,"enabled":true},
                ],
            })
        );
        assert_eq!(
            tools(&settings, None, &Value::Null, &json!([]), None)["mcpServers"][0]["name"],
            "web"
        );
    }
}
