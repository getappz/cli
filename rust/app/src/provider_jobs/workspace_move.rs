//! Node's `thread.workspace.move`, as its decider applies it, with the thread's scheduled tasks.
//! One transaction, so a refused move changes nothing.
use super::organize::{read_thread, save_thread, unfinished_work};
use super::*;

pub(crate) struct WorkspaceMove<'a> {
    pub(crate) thread_id: &'a str,
    pub(crate) project_id: &'a str,
    pub(crate) worktree_path: Option<&'a str>,
    pub(crate) expected_project_id: &'a str,
    pub(crate) expected_worktree_path: Option<&'a str>,
}

/// A capture that has yet to run still reads the thread's folder.
pub(crate) fn checkpoint_pending(db: &Connection, thread_id: &str) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM orchestration_v2_effect_outbox
         WHERE thread_id=?1 AND effect_type='checkpoint.capture'
           AND status IN ('pending','running'))",
        [thread_id],
        |row| row.get(0),
    )
}

pub(crate) fn move_workspace(dir: &Path, request: &WorkspaceMove) -> std::result::Result<(), String> {
    let mut refusal = None;
    let mut run = || -> Result<()> {
        let mut db = open(dir)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(reason) = apply(&tx, request)? {
            refusal = Some(reason);
            return Ok(());
        }
        tx.commit()?;
        publish_projection(request.thread_id);
        Ok(())
    };
    run().map_err(|_| "Could not change the thread's workspace.".to_owned())?;
    refusal.map_or(Ok(()), Err)
}

/// The refusal, in Node's words, or `None` once applied.
fn apply(tx: &Transaction, request: &WorkspaceMove) -> Result<Option<String>> {
    let thread_id = request.thread_id;
    let mut thread = read_thread(tx, thread_id)?;
    let refuse = |reason: &str| Ok(Some(reason.to_owned()));
    if thread["projectId"] != request.expected_project_id
        || thread["worktreePath"].as_str() != request.expected_worktree_path
    {
        return refuse("The thread's workspace changed. Try again.");
    }
    if !thread["archivedAt"].is_null() || thread["lineage"]["relationshipToParent"] == "subagent" {
        return refuse("Only active threads outside a subagent session can change workspace.");
    }
    if thread["handoff"]["state"] == "pending" {
        return refuse("Cancel the current machine move before changing workspace.");
    }
    if unfinished_work(tx, thread_id)? {
        return refuse("Finish or stop the thread's current work before moving it.");
    }
    if checkpoint_pending(tx, thread_id)? {
        return refuse("This thread is still saving a checkpoint. Try again after it finishes.");
    }
    let Some(project) = crate::project_cli::shell_projects(tx)?
        .into_iter()
        .find(|project| project["id"] == request.project_id && project["archivedAt"].is_null())
    else {
        return refuse("The destination project is unavailable.");
    };
    let cwd = request
        .worktree_path
        .or(project["workspaceRoot"].as_str())
        .unwrap_or_default();
    if !Path::new(cwd).is_dir() {
        return refuse(&format!("The destination directory is unavailable: {cwd}"));
    }
    let changed = request.project_id != request.expected_project_id
        || request.worktree_path != request.expected_worktree_path;
    let at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    // Live sessions still run in the old folder, even when the paths did not change.
    let sessions = tx
        .prepare(
            "SELECT s.payload_json FROM orchestration_v2_projection_provider_sessions s
             JOIN orchestration_v2_projection_provider_session_bindings b USING(provider_session_id)
             WHERE b.thread_id=?1 AND s.status<>'stopped'
             ORDER BY s.updated_at,s.provider_session_id",
        )?
        .query_map([thread_id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for session in sessions {
        let session: Value = serde_json::from_str(&session)?;
        let id = session["id"].as_str().ok_or("Missing provider session id")?;
        projection::event(
            tx,
            thread_id,
            None,
            "provider-session.detached",
            &json!({"providerSessionId":id,"detachedAt":at,"reason":"Workspace changed."}),
            &at,
        )?;
        tx.execute(
            "DELETE FROM orchestration_v2_projection_provider_session_bindings
             WHERE provider_session_id=?1 AND thread_id=?2",
            [id, thread_id],
        )?;
        let command = uuid::Uuid::new_v4();
        let effect = json!({"type":"provider-session.detach","providerSessionId":id,
            "detail":"Workspace changed."});
        tx.execute(
            "INSERT INTO orchestration_v2_effect_outbox(effect_id,command_id,thread_id,effect_type,
                 payload_json,status,attempt_count,available_at,created_at,updated_at)
             VALUES (?1,?2,?3,'provider-session.detach',?4,'pending',0,?5,?5,?5)",
            [
                format!("effect:thread-workspace-move:{command}:provider-session.detach:{id}"),
                format!("thread-workspace-move:{command}"),
                thread_id.to_owned(),
                effect.to_string(),
                at.clone(),
            ],
        )?;
    }
    thread["projectId"] = request.project_id.into();
    thread["worktreePath"] = request.worktree_path.into();
    if changed {
        thread["branch"] = Value::Null;
        thread["branchPullRequest"] = Value::Null;
        thread["updatedAt"] = at.clone().into();
    }
    save_thread(tx, thread_id, "thread.metadata-updated", &thread, &at)?;
    tx.execute(
        "UPDATE orchestration_v2_projection_threads SET project_id=?1 WHERE thread_id=?2",
        [request.project_id, thread_id],
    )?;
    tx.execute(
        "UPDATE scheduled_tasks SET project_id=?1 WHERE project_id<>?1 AND thread_id=?2",
        [request.project_id, thread_id],
    )?;
    Ok(None)
}
