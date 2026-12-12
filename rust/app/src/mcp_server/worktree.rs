//! `t3_worktree_status` and `t3_worktree_list`. Handing a thread off to a worktree is not here.

use crate::serve::auth::{Authority, McpPrincipal};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};

/// A refusal in the `{code, message}` form these tools answer with.
pub(super) fn refusal(code: &str, message: impl std::fmt::Display) -> String {
    json!({"code":code,"message":message.to_string()}).to_string()
}

pub(super) fn failed(error: impl std::fmt::Display) -> String {
    refusal("orchestration_error", error)
}

fn thread(db: &Connection, id: &str) -> Result<Option<Value>, String> {
    db.query_row(
        "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=? AND deleted_at IS NULL",
        [id],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map_err(failed)?
    .map(|raw| serde_json::from_str(&raw).map_err(failed))
    .transpose()
}

fn project_root(db: &Connection, id: &str) -> Result<Option<String>, String> {
    crate::project_cli::workspace_folder_projection(db, id)
        .optional()
        .map(|project| project.map(|(root, _)| root))
        .map_err(failed)
}

/// The settings file as saved, before any managed policy.
pub(super) fn saved_settings(dir: &Path) -> Result<Value, String> {
    match std::fs::read_to_string(dir.join("settings.json")) {
        Ok(text) => crate::theme_cli::parse_settings(&text)
            .ok_or_else(|| failed("Unable to read server settings")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
        Err(error) => Err(failed(error)),
    }
}

/// Whether new worktrees start from the remote branch, for this project.
fn start_from_origin(dir: &Path, project: &str) -> Result<bool, String> {
    const KEY: &str = "newWorktreesStartFromOrigin";
    let saved = saved_settings(dir)?;
    let policy = crate::policy_cli::installed_policy().map_err(failed)?;
    let managed = policy
        .as_ref()
        .and_then(|(_, policy)| policy.pointer("/settings/newWorktreesStartFromOrigin"));
    let managed_value = managed.and_then(|setting| setting["value"].as_bool());
    if let Some(value) = managed_value
        && managed.is_some_and(|setting| setting["locked"] == true)
    {
        return Ok(value);
    }
    Ok(saved["projectSettingsOverrides"][project][KEY]
        .as_bool()
        .or_else(|| saved[KEY].as_bool())
        .or(managed_value)
        .unwrap_or(true))
}

/// The `vcs.listRefs` request for the tool's arguments, without its folder.
fn ref_query(args: &Value) -> Result<Value, String> {
    let invalid = |key: &str| refusal("invalid_params", format!("Invalid {key}."));
    let mut query = json!({});
    if let Some(value) = args.get("query") {
        let text = value
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty() && text.encode_utf16().count() <= 4096)
            .ok_or_else(|| invalid("query"))?;
        query["query"] = text.into();
    }
    for (key, valid) in [
        ("cursor", args["cursor"].as_u64().is_some()),
        (
            "limit",
            args["limit"]
                .as_u64()
                .is_some_and(|n| (1..=200).contains(&n)),
        ),
        (
            "refKind",
            matches!(args["refKind"].as_str(), Some("all" | "local" | "remote")),
        ),
        (
            "includeMatchingRemoteRefs",
            args["includeMatchingRemoteRefs"].is_boolean(),
        ),
    ] {
        if let Some(value) = args.get(key) {
            if !valid {
                return Err(invalid(key));
            }
            query[key] = value.clone();
        }
    }
    Ok(query)
}

pub(super) fn call(
    authority: &Authority,
    principal: &McpPrincipal,
    tool: &str,
    args: &Value,
) -> Result<Value, String> {
    let dir = authority.dir();
    let db =
        Connection::open_with_flags(dir.join("statev2.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(failed)?;
    db.busy_timeout(Duration::from_secs(5)).map_err(failed)?;
    let own = principal.thread_id.as_deref();
    if tool == "t3_worktree_status" {
        // The server does not offer this tool outside a thread.
        let id = own.ok_or_else(|| failed("This tool needs a T3 thread."))?;
        let thread = thread(&db, id)?
            .ok_or_else(|| refusal("thread_not_found", format!("Thread '{id}' was not found.")))?;
        let project = thread["projectId"].as_str().unwrap_or_default();
        let root = project_root(&db, project)?.ok_or_else(|| {
            refusal(
                "project_not_found",
                format!("Project '{project}' was not found for thread '{id}'."),
            )
        })?;
        return Ok(json!({
            "attached": !thread["worktreePath"].is_null(),
            "worktreePath": thread["worktreePath"],
            "branch": thread["branch"],
            "projectWorkspaceRoot": root,
            "defaultStartFromOrigin": start_from_origin(dir, project)?,
        }));
    }
    let mut query = ref_query(args)?;
    let id = args["threadId"].as_str().or(own).ok_or_else(|| {
        refusal(
            "target_required",
            "Pass threadId: this MCP client is not running inside a T3 thread.",
        )
    })?;
    let thread =
        thread(&db, id)?.ok_or_else(|| refusal("thread_not_found", "The thread was not found."))?;
    let root = project_root(&db, thread["projectId"].as_str().unwrap_or_default())?
        .ok_or_else(|| refusal("invalid_request", "The project was not found."))?;
    // Storage cleanup removes a worktree but keeps its path on the thread.
    let cwd = thread["worktreePath"]
        .as_str()
        .filter(|path| Path::new(path).exists())
        .unwrap_or(&root);
    query["cwd"] = cwd.into();
    authority
        .list_refs(&query)
        .map_err(|_| failed("The operation could not be completed."))
}
