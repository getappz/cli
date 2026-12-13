//! `threads.moveWorkspace`: a port of `moveWorkspace` in
//! apps/server/src/project/ThreadWorkspaceService.ts. The command it dispatches is
//! `provider_jobs::workspace_move`, which rechecks everything under its transaction.
use super::managed_projects::{claim_thread_folder, ensure_scratch, scratch_root};
use crate::provider_jobs::{WorkspaceMove, checkpoint_pending, move_workspace, unfinished_work};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::{fs, path::Path};

const UNREAD: &str = "Could not read the thread.";
const NO_SCRATCH_FOLDER: &str = "Could not create a No project folder.";

fn open(dir: &Path) -> Result<Connection, String> {
    let db =
        Connection::open_with_flags(dir.join("statev2.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|_| UNREAD)?;
    db.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|_| UNREAD)?;
    Ok(db)
}

fn threads(db: &Connection, column: &str, id: &str) -> rusqlite::Result<Vec<Value>> {
    let rows = db
        .prepare(&format!(
            "SELECT payload_json FROM orchestration_v2_projection_threads
             WHERE {column}=?1 AND deleted_at IS NULL ORDER BY created_at,thread_id"
        ))?
        .query_map([id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows
        .iter()
        .filter_map(|row| serde_json::from_str(row).ok())
        .collect())
}

fn project(db: &Connection, id: &str) -> Result<Option<Value>, String> {
    Ok(crate::project_cli::shell_projects(db)
        .map_err(|_| "Could not read the project.")?
        .into_iter()
        .find(|project| project["id"] == id))
}

pub(crate) fn move_thread(dir: &Path, thread_id: &str, target: &Value) -> Result<Value, String> {
    let kind = target["type"].as_str().unwrap_or_default();
    let db = open(dir)?;
    let thread = threads(&db, "thread_id", thread_id)
        .map_err(|_| UNREAD)?
        .pop()
        .filter(|thread| thread["archivedAt"].is_null())
        .ok_or("Thread is unavailable.")?;
    if thread["lineage"]["relationshipToParent"] == "subagent"
        || matches!(
            thread["handoff"]["state"].as_str(),
            Some("pending" | "departing" | "departed")
        )
    {
        return Err("This thread cannot change workspace.".into());
    }
    let activity = "Could not read the thread's activity.";
    if unfinished_work(&db, thread_id).map_err(|_| activity)? {
        return Err("Finish or stop the thread's current work before moving it.".into());
    }
    if checkpoint_pending(&db, thread_id).map_err(|_| activity)? {
        return Err(
            "This thread is still saving a checkpoint. Try again after it finishes.".into(),
        );
    }
    let current_project = thread["projectId"].as_str().ok_or(UNREAD)?.to_owned();
    let current_worktree = thread["worktreePath"].as_str();
    let project_id = match kind {
        "scratch" => ensure_scratch(dir).map_err(|_| "Could not open No project.")?["projectId"]
            .as_str()
            .ok_or("Could not open No project.")?
            .to_owned(),
        "project" => target["projectId"]
            .as_str()
            .ok_or("The destination project is unavailable.")?
            .to_owned(),
        _ => current_project.clone(),
    };
    let found = project(&db, &project_id)?
        .filter(|project| project["archivedAt"].is_null())
        .ok_or("The destination project is unavailable.")?;
    let root = found["workspaceRoot"].as_str().unwrap_or_default();
    let is_scratch = scratch_root(dir)
        .is_some_and(|scratch| super::managed_projects::same_folder(Path::new(root), &scratch));
    let directory = if matches!(kind, "directory" | "project-directory") {
        let path = target["path"].as_str().map(str::trim).unwrap_or_default();
        let path = super::provider_configuration::expand_home_path(path);
        if !Path::new(&path).is_absolute() {
            return Err("Enter an absolute path on the thread's machine.".into());
        }
        Some(path)
    } else {
        None
    };
    if kind == "project-directory" {
        let path = directory.expect("directory target");
        if is_scratch || current_worktree.is_some() {
            return Err("This thread does not use the project directory.".into());
        }
        return repair(dir, &db, thread_id, &project_id, root, &path);
    }
    let worktree: Option<String> = if let Some(path) = directory {
        let real = fs::canonicalize(&path)
            .map_err(|_| format!("The destination directory is unavailable: {path}"))?;
        let real = crate::provider_jobs::catalog::strip_verbatim(real);
        Some(real.to_string_lossy().into_owned())
    } else if !is_scratch {
        None
    } else {
        // The thread keeps the folder it has, unless it is gone.
        let kept = match current_worktree.filter(|_| current_project == project_id) {
            None => None,
            Some(path) => match fs::metadata(path) {
                Ok(found) => found.is_dir().then(|| path.to_owned()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(_) => return Err(format!("Could not check the thread's folder: {path}")),
            },
        };
        match kept {
            Some(path) => Some(path),
            None => {
                let title = thread["title"].as_str().unwrap_or_default();
                let root = scratch_root(dir).ok_or(NO_SCRATCH_FOLDER)?;
                let date = chrono::Utc::now().format("%Y-%m-%d").to_string();
                let folder = claim_thread_folder(&root, thread_id, title, &date)
                    .map_err(|_| NO_SCRATCH_FOLDER)?;
                Some(folder.to_string_lossy().into_owned())
            }
        }
    };
    move_workspace(
        dir,
        &WorkspaceMove {
            thread_id,
            project_id: &project_id,
            worktree_path: worktree.as_deref(),
            expected_project_id: &current_project,
            expected_worktree_path: current_worktree,
        },
    )?;
    Ok(json!({"projectId":project_id,"cwd":worktree.unwrap_or_else(|| root.to_owned())}))
}

/// Points a project whose folder is gone at `path`, and restarts its threads' sessions there.
fn repair(
    dir: &Path,
    db: &Connection,
    thread_id: &str,
    project_id: &str,
    missing: &str,
    path: &str,
) -> Result<Value, String> {
    let unread = "Could not read the project's threads.";
    let rooted: Vec<Value> = threads(db, "project_id", project_id)
        .map_err(|_| unread)?
        .into_iter()
        .filter(|thread| {
            thread["worktreePath"].is_null()
                && thread["lineage"]["relationshipToParent"] != "subagent"
        })
        .collect();
    for other in &rooted {
        let Some(id) = other["id"].as_str().filter(|id| *id != thread_id) else {
            continue;
        };
        let title = other["title"].as_str().unwrap_or_default();
        let failed = |_| format!("Could not read \"{title}\".");
        // A capture can still read the project's folders after its thread is archived.
        if other["archivedAt"].is_null() && unfinished_work(db, id).map_err(failed)? {
            return Err(format!(
                "\"{title}\" is still working in this project. Finish or stop it first."
            ));
        }
        if checkpoint_pending(db, id).map_err(failed)? {
            return Err(format!(
                "\"{title}\" is still saving a checkpoint. Try again after it finishes."
            ));
        }
    }
    match fs::metadata(missing) {
        Ok(found) if found.is_dir() => {
            return Err(
                "The project directory is available. Reopen the thread and try again.".into(),
            );
        }
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            return Err(format!("Could not check the project directory: {missing}"));
        }
        _ => {}
    }
    let update = json!({"type":"project.update",
        "commandId":format!("repair-project-directory:{}", uuid::Uuid::new_v4()),
        "projectId":project_id,"workspaceRoot":path});
    crate::project_cli::mutate_request(dir, &update)
        .map_err(|_| "Could not change the project folder.")?;
    let repaired = project(db, project_id)?
        .and_then(|project| project["workspaceRoot"].as_str().map(str::to_owned))
        .unwrap_or_else(|| path.to_owned());
    for other in rooted.iter().filter(|other| other["archivedAt"].is_null()) {
        let Some(id) = other["id"].as_str() else {
            continue;
        };
        let moved = move_workspace(
            dir,
            &WorkspaceMove {
                thread_id: id,
                project_id,
                worktree_path: None,
                expected_project_id: project_id,
                expected_worktree_path: None,
            },
        );
        if let Err(error) = moved {
            eprintln!("thread-workspace.repair-session-detach-failed {id}: {error}");
        }
    }
    Ok(json!({"projectId":project_id,"cwd":repaired}))
}
