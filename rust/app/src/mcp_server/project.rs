//! `t3_project_read`, `create`, `update`, `delete` and `clone`. Listing is in the
//! parent module.

use crate::serve::{
    auth::{Authority, McpPrincipal},
    managed_projects,
};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};

const CREATE: [&str; 6] = [
    "title",
    "workspaceRoot",
    "createWorkspaceRootIfMissing",
    "defaultModelSelection",
    "scripts",
    "trackedFolders",
];
const UPDATE: [&str; 11] = [
    "title",
    "workspaceRoot",
    "defaultModelSelection",
    "autoPull",
    "projectIcon",
    "faviconPath",
    "defaultThreadEnvMode",
    "scripts",
    "trackedFolders",
    "pinned",
    "archived",
];

use super::worktree::{failed, refusal, saved_settings};

fn invalid(message: impl std::fmt::Display) -> String {
    refusal("invalid_request", message)
}

/// Node's changes to projects need a live full-access/default thread, or a full-access client.
/// Work a linked environment started may add a project but not change one.
fn may_write(db: &Connection, principal: &McpPrincipal, adds: bool) -> Result<(), String> {
    if !principal
        .scopes
        .iter()
        .any(|s| s == "orchestration:operate")
    {
        return Err(refusal(
            "capability_denied",
            "This tool changes the environment, and this MCP client was approved for read-only access.",
        ));
    }
    let (full, linked) = super::queue::caller_access(db, principal).map_err(|_| {
        refusal(
            "parent_not_active",
            "The calling provider no longer owns an active thread run.",
        )
    })?;
    if linked && !adds {
        return Err(refusal(
            "capability_denied",
            "Work started by a linked environment cannot change projects or environment settings.",
        ));
    }
    if !full {
        return Err(refusal(
            "capability_denied",
            "Changing projects or environment settings needs a live full-access/default calling thread or a full-access client.",
        ));
    }
    Ok(())
}

/// A project as agents see it: Settings, not its record, hold the default model and
/// actions that new threads use.
pub(super) fn with_saved_settings(dir: &Path, mut project: Value) -> Value {
    if let Ok(settings) = saved_settings(dir) {
        crate::project_scripts::overlay(&settings, &mut project);
    }
    project
}

/// The mutation's own refusals in Node's words.
fn refused(error: String) -> String {
    if error.starts_with("An active project already exists for") {
        invalid("The workspace is already registered to a project.")
    } else if error.starts_with("No active project found for") {
        invalid("The project was not found.")
    } else if error.starts_with("Workspace root is not a directory") {
        failed("The operation could not be completed.")
    } else if error.starts_with("Project ") && error.ends_with(" is not empty.") {
        invalid("The project is not empty; force=true is required to delete it.")
    } else {
        invalid(error)
    }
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
    let existing = |id: &str| -> Result<Value, String> {
        crate::project_cli::read(&db, id)
            .map_err(failed)?
            .ok_or_else(|| invalid("The project was not found."))
    };
    let text = |key: &str| {
        args[key]
            .as_str()
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| refusal("invalid_params", format!("Invalid {key}.")))
    };
    if tool == "t3_project_read" {
        return Ok(with_saved_settings(dir, existing(text("projectId")?)?));
    }
    may_write(
        &db,
        principal,
        matches!(tool, "t3_project_create" | "t3_project_clone"),
    )?;
    if tool == "t3_project_clone" {
        let mut input = args.clone();
        // Git would nest a relative destination inside its own parent.
        input["destinationPath"] = std::path::absolute(text("destinationPath")?)
            .map_err(failed)?
            .to_string_lossy()
            .into_owned()
            .into();
        return crate::serve::handle_source_control(dir, "sourceControl.cloneRepository", &input)
            .map_err(|error| {
                refusal(
                    "orchestration_error",
                    error["detail"].as_str().unwrap_or("Clone failed."),
                )
            });
    }
    if tool == "t3_project_create" && args.get("workspaceRoot").is_none() {
        let given = |key: &str| args[key].as_array().is_some_and(|list| !list.is_empty());
        if given("scripts")
            || given("trackedFolders")
            || args.get("createWorkspaceRootIfMissing").is_some()
            || !args["defaultModelSelection"].is_null()
        {
            return Err(invalid(
                "A project started from its title takes only a title; set scripts or defaultModelSelection afterwards with t3_project_update.",
            ));
        }
        let created =
            managed_projects::create_named(dir, text("title")?.trim(), args.get("scripts"))
                .map_err(|message| refusal("orchestration_error", message))?;
        let mut project = with_saved_settings(
            dir,
            existing(created["projectId"].as_str().unwrap_or_default())?,
        );
        if let Some(error) = created.get("commitError") {
            project["commitError"] = error.clone();
        }
        return Ok(project);
    }
    let command = format!("mcp:{}", uuid::Uuid::new_v4());
    let (kind, id, keys) = match tool {
        "t3_project_create" => {
            if !args["defaultModelSelection"].is_null() {
                return Err(invalid(
                    "Creating a project does not set its default model; set defaultModelSelection afterwards with t3_project_update.",
                ));
            }
            ("project.create", command.clone(), &CREATE[..])
        }
        "t3_project_update" => ("project.update", text("projectId")?.to_owned(), &UPDATE[..]),
        _ => {
            let id = text("projectId")?;
            let project = existing(id)?;
            let root = Path::new(project["workspaceRoot"].as_str().unwrap_or_default());
            if managed_projects::scratch_root(dir)
                .is_some_and(|scratch| managed_projects::same_folder(root, &scratch))
            {
                return Err(invalid(
                    "\"No project\" is the built-in scratch project and cannot be deleted through MCP. The user can remove it in Settings.",
                ));
            }
            ("project.delete", id.to_owned(), &["force"][..])
        }
    };
    let mut request = json!({"type":kind,"commandId":command,"projectId":id});
    for key in keys {
        if let Some(value) = args.get(*key) {
            request[*key] = value.clone();
        }
    }
    let project = crate::project_cli::mutate_request_releasing(dir, &request, |thread| {
        authority.release_deleted_thread(thread)
    })
    .map_err(refused)?;
    Ok(if kind == "project.delete" {
        project
    } else {
        with_saved_settings(dir, project)
    })
}
