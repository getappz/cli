use super::*;
use rusqlite::{OptionalExtension, TransactionBehavior};
type McpResult<T> = std::result::Result<T, String>;
fn open(dir: &Path) -> McpResult<Connection> {
    super::runner::open(dir).map_err(|e| e.to_string())
}
fn string<'a>(v: &'a Value, key: &str) -> McpResult<&'a str> {
    v[key]
        .as_str()
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| format!("Missing {key}"))
}
fn rank(mode: &str) -> McpResult<usize> {
    super::input::RUNTIME_MODES
        .iter()
        .position(|v| *v == mode)
        .ok_or_else(|| "Invalid runtime mode".into())
}
fn load(db: &Connection, id: &str) -> McpResult<Value> {
    read_tasks(db, false, webhook_policy_block().as_deref(), Some(id))
        .map_err(|e| e.to_string())?
        .pop()
        .ok_or_else(|| "Schedule task not found".into())
}
fn save(db: &Connection, task: &Value, ceiling: &str) -> McpResult<Value> {
    within_limits(db, task, ceiling)?;
    let input = super::input::Upsert::parse(task).ok_or("Invalid scheduled task")?;
    let result = super::edit::upsert_tx(
        db,
        &input,
        chrono::Utc::now(),
        super::schedule::local_zone(),
        &super::edit::Policy::installed(),
    )
    .map_err(|e| e.to_string())?;
    Ok(result["task"].clone())
}
use crate::serve::auth::McpPrincipal;

pub(crate) fn schema(name: &str) -> Value {
    let mut properties = json!({"projectId":{"type":"string"},"environmentId":{"type":"string"},"scheduledTaskId":{"type":"string"}});
    if name == "schedule_task" {
        for key in ["prompt", "title", "clientRequestId"] {
            properties[key] = json!({"type":"string"})
        }
        for key in ["enabled", "bindToCurrentThread", "freshSession"] {
            properties[key] = json!({"type":"boolean"})
        }
        properties["schedule"] = json!({"oneOf":[{"type":"object","properties":{"type":{"const":"interval"},"everyMs":{"type":"integer","minimum":60000}},"required":["type","everyMs"]},{"type":"object","properties":{"type":{"const":"once"},"runAt":{"type":"string"}},"required":["type","runAt"]},{"type":"object","properties":{"type":{"const":"fixed_time"},"timeOfDay":{"type":"string"},"weekdays":{"type":"array","items":{"type":"integer","minimum":0,"maximum":6}}},"required":["type","timeOfDay"]}]});
    }
    json!({"type":"object","properties":properties,"required":if name=="delete_scheduled_task"{vec!["scheduledTaskId"]}else{vec![]}})
}
fn summary(t: &Value) -> Value {
    json!({"scheduledTaskId":t["id"],"title":t["title"],"prompt":t["prompt"],"enabled":t["enabled"],"projectId":t["projectId"],"boundThreadId":t["threadId"],"freshSession":t["threadMode"]=="fresh_session","schedule":t["schedule"],"nextRunAt":t["nextRunAt"],"lastRunStatus":t["lastRunStatus"]})
}
pub(crate) fn call(dir: &Path, user: &McpPrincipal, name: &str, input: &Value) -> McpResult<Value> {
    if user.peer_link {
        return Err("Linked environments cannot change this environment's scheduled tasks.".into());
    }
    if input.get("environmentId").is_some_and(|v| !v.is_null()) {
        return Err("Linked environment routing is unavailable.".into());
    }
    if !user.scopes.iter().any(|s| s == "orchestration:read") {
        return Err("Access denied.".into());
    }
    let mut db = open(dir)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    let caller = caller(&tx, &user.session_id)?;
    if name == "list_scheduled_tasks" {
        let target = input["projectId"]
            .as_str()
            .or(caller.as_ref().and_then(|t| t["projectId"].as_str()));
        let all = read_tasks(&tx, false, webhook_policy_block().as_deref(), None)
            .map_err(|e| e.to_string())?;
        return Ok(
            json!({"tasks":all.iter().filter(|t|target.is_none_or(|p|t["projectId"]==p) && input["scheduledTaskId"].as_str().is_none_or(|id|t["id"]==id)).map(summary).collect::<Vec<_>>()}),
        );
    }
    if !user.scopes.iter().any(|s| s == "orchestration:operate") {
        return Err("Access denied.".into());
    }
    let existing = input["scheduledTaskId"]
        .as_str()
        .map(|id| load(&tx, id))
        .transpose()?;
    if let Some(t) = &existing {
        within_limits(&tx, t, &user.runtime_mode_ceiling)?;
    }
    if name == "delete_scheduled_task" {
        let id = string(input, "scheduledTaskId")?;
        tx.execute("DELETE FROM scheduled_tasks WHERE task_id=?1", [id])
            .map_err(|e| e.to_string())?;
        tx.execute(
            "DELETE FROM scheduled_task_webhook_deliveries WHERE task_id=?1",
            [id],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        return Ok(json!({"scheduledTaskId":id,"deleted":true}));
    }
    for key in ["enabled", "bindToCurrentThread", "freshSession"] {
        if input.get(key).is_some_and(|v| !v.is_boolean()) {
            return Err(format!("Invalid {key}"));
        }
    }
    let project = input["projectId"]
        .as_str()
        .or(existing.as_ref().and_then(|v| v["projectId"].as_str()))
        .or(caller.as_ref().and_then(|v| v["projectId"].as_str()))
        .ok_or("Specify projectId when calling outside a thread.")?;
    let bound = input["bindToCurrentThread"].as_bool().unwrap_or_else(|| {
        existing.as_ref().map_or_else(
            || caller.as_ref().is_some_and(|t| t["projectId"] == project),
            |t| !t["threadId"].is_null(),
        )
    });
    if bound
        && (input["bindToCurrentThread"] == true || existing.is_none())
        && caller.as_ref().is_none_or(|t| t["projectId"] != project)
    {
        return Err("bindToCurrentThread needs an agent running inside a T3 thread.".into());
    }
    if input["bindToCurrentThread"] == false
        && input["freshSession"] == true
        && existing.as_ref().is_some_and(|t| !t["threadId"].is_null())
    {
        return Err("To move this task to a new thread with fresh sessions, first unbind it with bindToCurrentThread: false, then set freshSession: true in a second call.".into());
    }
    let mut task=existing.clone().unwrap_or_else(||json!({"projectId":project,"enabled":true,"threadId":null,"workspaceStrategy":{"type":"root"},"runtimeMode":user.runtime_mode_ceiling,"interactionMode":"default","modelSelection":{"instanceId":"codex","model":"gpt-6-astra"},"createdBy":"agent","creationSource":"mcp"}));
    if existing.is_none() {
        if let Some(parent) = &caller {
            task["modelSelection"] = parent["modelSelection"].clone();
            task["runtimeMode"] = parent["runtimeMode"].clone();
            task["interactionMode"] = parent["interactionMode"].clone();
        } else {
            let selection:Option<String>=tx.query_row("SELECT default_model_selection_json FROM projection_projects WHERE project_id=?1",[project],|r|r.get(0)).optional().map_err(|e|e.to_string())?.flatten();
            if let Some(selection) = selection {
                task["modelSelection"] =
                    serde_json::from_str(&selection).map_err(|e| e.to_string())?;
            }
        }
    }
    for key in ["prompt", "title", "enabled", "schedule"] {
        if let Some(v) = input.get(key) {
            task[key] = v.clone()
        }
    }
    if task["title"].is_null() {
        task["title"] = task["prompt"]
            .as_str()
            .unwrap_or("Scheduled task")
            .lines()
            .next()
            .unwrap_or("Scheduled task")
            .chars()
            .take(80)
            .collect::<String>()
            .into()
    }
    if input["bindToCurrentThread"] == true || (existing.is_none() && bound) {
        task["threadId"] = caller.as_ref().unwrap()["threadId"].clone()
    }
    if input["bindToCurrentThread"] == false {
        task["threadId"] = Value::Null;
        task["unbindThread"] = true.into()
    }
    let fresh = input["freshSession"]
        .as_bool()
        .unwrap_or(task["threadMode"] == "fresh_session" && input["bindToCurrentThread"] != false);
    task["threadMode"] = if fresh {
        "fresh_session"
    } else if bound {
        "continue"
    } else {
        "new_thread"
    }
    .into();
    if existing.is_none() || input["bindToCurrentThread"].is_boolean() {
        // shortcut: unbound tasks use the project folder until native worktree dispatch is supported.
        task["workspaceStrategy"] = json!({"type":"root"});
    }
    if let Some(key) = input["clientRequestId"].as_str() {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(format!("{}:schedule-task:{key}", user.session_id).as_bytes());
        task["commandId"] = format!("mcp:{digest:x}").into();
    }
    task["creationSource"] = "mcp".into();
    task["requireExisting"] = existing.is_some().into();
    let task = save(&tx, &task, &user.runtime_mode_ceiling)?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(summary(&task))
}
pub(super) fn within_limits(db: &Connection, t: &Value, ceiling: &str) -> McpResult<()> {
    if rank(string(t, "runtimeMode")?)? > rank(ceiling)? {
        return Err("Task runtime mode exceeds the credential ceiling".into());
    }
    if let Some(id) = t["threadId"].as_str() {
        let mode:Option<String>=db.query_row("SELECT runtime_mode FROM orchestration_v2_projection_threads WHERE thread_id=?1 AND deleted_at IS NULL",[id],|r|r.get(0)).optional().map_err(|e|e.to_string())?;
        if let Some(mode) = mode {
            if rank(&mode)? > rank(ceiling)? {
                return Err("Thread mode exceeds the credential ceiling".into());
            }
        }
    }
    Ok(())
}
fn caller(db: &Connection, session: &str) -> McpResult<Option<Value>> {
    // Agent sessions are bound by the native MCP bridge, never by tool arguments.
    let present:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='native_agent_mcp_sessions')",[],|r|r.get(0)).map_err(|e|e.to_string())?;
    if !present {
        return Ok(None);
    }
    let bound: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM native_agent_mcp_sessions WHERE session_id=?1)",
            [session],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    if !bound {
        return Ok(None);
    }
    let raw:Option<(String,String,String,String)>=db.query_row("SELECT t.thread_id,t.project_id,t.payload_json,t.runtime_mode FROM native_agent_mcp_sessions s JOIN native_provider_jobs j ON j.run_id=s.run_id AND j.thread_id=s.thread_id JOIN orchestration_v2_projection_threads t ON t.thread_id=s.thread_id WHERE s.session_id=?1 AND j.state='running' AND t.deleted_at IS NULL AND t.archived_at IS NULL",[session],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional().map_err(|e|e.to_string())?;
    if raw.is_none() {
        return Err("Agent run is no longer active".into());
    }
    raw.map(|(thread,project,payload,mode)|{let payload:Value=serde_json::from_str(&payload).map_err(|e|e.to_string())?;Ok(json!({"threadId":thread,"projectId":project,"runtimeMode":mode,"interactionMode":payload["interactionMode"].as_str().unwrap_or("default"),"modelSelection":payload["modelSelection"]}))}).transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        crate::migrations::startup::standalone(&dir.path().join("statev2.sqlite"), |_| Ok(()))
            .unwrap();
        let db = open(dir.path()).unwrap();
        db.execute("INSERT INTO projection_projects(project_id,title,workspace_root,scripts_json,created_at,updated_at,tracked_folders_json) VALUES('project','Project',?1,'[]','2026-01-01','2026-01-01','[]')",[dir.path().to_str().unwrap()]).unwrap();
        dir
    }
    fn principal(mode: &str) -> McpPrincipal {
        McpPrincipal {
            agent_thread: None,
            peer_link: false,
            link_expires_at: None,
            session_id: "fixture".into(),
            thread_id: None,
            scopes: vec!["orchestration:read".into(), "orchestration:operate".into()],
            runtime_mode_ceiling: mode.into(),
        }
    }
    #[test]
    fn schedule_tools_enforce_permissions_and_preserve_idempotency() {
        let dir = fixture();
        let mut user = principal("full-access");
        let input = json!({"projectId":"project","prompt":"Audit telemetry","schedule":{"type":"interval","everyMs":3600000},"clientRequestId":"same"});
        user.scopes.pop();
        assert!(call(dir.path(), &user, "schedule_task", &input).is_err());
        user.scopes.push("orchestration:operate".into());
        let first = call(dir.path(), &user, "schedule_task", &input).unwrap();
        let second = call(dir.path(), &user, "schedule_task", &input).unwrap();
        assert_eq!(first["scheduledTaskId"], second["scheduledTaskId"]);
        assert_eq!(
            call(dir.path(), &user, "list_scheduled_tasks", &json!({})).unwrap()["tasks"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let edit = json!({"scheduledTaskId":first["scheduledTaskId"],"title":"Updated"});
        let edited = call(dir.path(), &user, "schedule_task", &edit).unwrap();
        assert_eq!(edited["prompt"], "Audit telemetry");
        assert_eq!(edited["title"], "Updated");
        assert_eq!(edited["nextRunAt"], first["nextRunAt"]);
        assert!(
            call(
                dir.path(),
                &principal("auto-accept-edits"),
                "schedule_task",
                &edit
            )
            .is_err()
        );
        assert!(
            call(
                dir.path(),
                &user,
                "schedule_task",
                &json!({"projectId":"project","bindToCurrentThread":true})
            )
            .is_err()
        );
        assert_eq!(
            call(
                dir.path(),
                &user,
                "delete_scheduled_task",
                &json!({"scheduledTaskId":first["scheduledTaskId"]})
            )
            .unwrap()["deleted"],
            true
        );
        assert!(
            call(dir.path(), &user, "list_scheduled_tasks", &json!({})).unwrap()["tasks"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }
}
