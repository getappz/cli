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
fn first_line_title(title: &str) -> Option<&str> {
    title
        .split(['\r', '\n', '\u{2028}', '\u{2029}'])
        .map(str::trim)
        .find(|line| !line.is_empty())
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
    let project = existing
        .as_ref()
        .and_then(|v| v["projectId"].as_str())
        .or(input["projectId"].as_str())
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
    for key in ["prompt", "enabled", "schedule"] {
        if let Some(v) = input.get(key) {
            task[key] = v.clone()
        }
    }
    let title = input
        .get("title")
        .map(|value| value.as_str().ok_or("Invalid title"))
        .transpose()?;
    if let Some(title) = title.and_then(first_line_title) {
        task["title"] = title.into();
    } else if task["title"].is_null() {
        task["title"] = task["prompt"]
            .as_str()
            .and_then(first_line_title)
            .unwrap_or("Scheduled task")
            .chars()
            .take(80)
            .collect::<String>()
            .into();
    }
    if input["bindToCurrentThread"] == true || (existing.is_none() && bound) {
        task["threadId"] = caller.as_ref().unwrap()["threadId"].clone()
    }
    if input["bindToCurrentThread"] == false {
        task["threadId"] = Value::Null;
        task["unbindThread"] = true.into()
    }
    if existing.is_none()
        || input.get("freshSession").is_some()
        || input.get("bindToCurrentThread").is_some()
    {
        let fresh = input["freshSession"].as_bool().unwrap_or(
            task["threadMode"] == "fresh_session" && input["bindToCurrentThread"] != false,
        );
        task["threadMode"] = if fresh {
            "fresh_session"
        } else if task["threadId"].is_null()
            && (existing.is_none()
                || input["bindToCurrentThread"] == false
                || task["threadMode"] == "new_thread")
        {
            "new_thread"
        } else {
            "continue"
        }
        .into();
    }
    if existing
        .as_ref()
        .is_none_or(|previous| previous["threadId"].is_null() != task["threadId"].is_null())
    {
        task["workspaceStrategy"] = if task["threadId"].is_null() {
            let root: String = tx.query_row(
                "SELECT workspace_root FROM projection_projects WHERE project_id=?1 AND deleted_at IS NULL AND archived_at IS NULL",
                [task["projectId"].as_str()], |row| row.get(0),
            ).optional().map_err(|error| error.to_string())?.ok_or("The project was not found.")?;
            crate::provider_jobs::scheduled_workspace_strategy(Path::new(&root))
        } else {
            json!({"type":"root"})
        };
    }
    if let Some(key) = input["clientRequestId"]
        .as_str()
        .filter(|_| existing.is_none())
    {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(format!("{}:schedule-task:{key}", user.session_id).as_bytes());
        let command = format!("mcp:{digest:x}");
        let id = format!("scheduled-task:{command}");
        for replayed in read_tasks(&tx, false, webhook_policy_block().as_deref(), Some(&id))
            .map_err(|error| error.to_string())?
        {
            within_limits(&tx, &replayed, &user.runtime_mode_ceiling)?;
        }
        task["commandId"] = command.into();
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
            peer_link: false,
            link_expires_at: None,
            session_id: "fixture".into(),
            scopes: vec!["orchestration:read".into(), "orchestration:operate".into()],
            runtime_mode_ceiling: mode.into(),
        }
    }
    fn git(root: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().into()
    }

    #[test]
    fn launch_selected_repositories_in_one_isolated_folder() {
        let dir = fixture();
        let project = dir.path().join("workspace");
        let repositories = [("api", "main"), ("web", "master")];
        for (name, branch) in repositories {
            let repo = project.join(name);
            std::fs::create_dir_all(&repo).unwrap();
            git(&repo, &["init", "-q", "-b", branch]);
            std::fs::write(repo.join("tracked.txt"), name).unwrap();
            git(&repo, &["add", "."]);
            git(
                &repo,
                &[
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.com",
                    "-c",
                    "commit.gpgSign=false",
                    "commit",
                    "-qm",
                    "Base",
                ],
            );
            std::fs::write(repo.join("tracked.txt"), "dirty").unwrap();
        }
        std::fs::write(dir.path().join("environment-id"), "local").unwrap();
        let db = open(dir.path()).unwrap();
        let tracked: Vec<_> = repositories
            .iter()
            .map(|(name, _)| json!({"name":name,"path":project.join(name)}))
            .collect();
        db.execute("UPDATE projection_projects SET workspace_root=?1,tracked_folders_json=?2 WHERE project_id='project'",
            rusqlite::params![project.to_str().unwrap(), json!(tracked).to_string()]).unwrap();
        let _workers = crate::provider_jobs::prepare(dir.path(), None).unwrap();
        let mut launch = json!({
            "commandId":"multi-repository", "projectId":"project", "title":"Isolated task",
            "modelSelection":{"instanceId":"codex","model":"gpt-6-luna"},
            "runtimeMode":"full-access", "interactionMode":"default",
            "workspaceStrategy":{"type":"worktree","baseRef":"HEAD","branch":"isolated",
                "repositories":[{"path":project.join("api")},{"path":project.join("web")}]}
        });
        let launched = crate::provider_jobs::launch_browser(dir.path(), &launch, || true).unwrap();
        let (checkout, repos): (String, String) = db.query_row(
            "SELECT project_path, repositories_json FROM task_folders WHERE project_id='project'",
            [], |row| Ok((row.get(0)?, row.get(1)?))
        ).unwrap();
        let metadata: Value = serde_json::from_str(&repos).unwrap();
        assert_eq!(metadata.as_array().unwrap().len(), 2);
        let checkout = Path::new(&checkout);
        assert_ne!(checkout, project);
        for (name, starting_branch) in repositories {
            let isolated = checkout.join(name);
            assert_eq!(git(&isolated, &["branch", "--show-current"]), "isolated");
            assert_eq!(
                std::fs::read_to_string(isolated.join("tracked.txt")).unwrap(),
                name
            );
            assert_eq!(
                git(&project.join(name), &["branch", "--show-current"]),
                starting_branch
            );
            assert_eq!(
                std::fs::read_to_string(project.join(name).join("tracked.txt")).unwrap(),
                "dirty"
            );
        }
        let replay = crate::provider_jobs::launch_browser(dir.path(), &launch, || true).unwrap();
        assert_eq!(replay, launched);
        let mut rollback = launch.clone();
        rollback["commandId"] = "rollback-task-folder".into();
        rollback["workspaceStrategy"]["branch"] = "rolled-back".into();
        std::fs::rename(
            dir.path().join("environment-id"),
            dir.path().join("environment-id-held"),
        )
        .unwrap();
        assert!(crate::provider_jobs::launch_browser(dir.path(), &rollback, || true).is_err());
        for (name, _) in repositories {
            assert!(git(&project.join(name), &["branch", "--list", "rolled-back"]).is_empty());
        }
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM task_folders", [], |row| row
                .get::<_, u32>(0))
                .unwrap(),
            1,
        );
        std::fs::rename(
            dir.path().join("environment-id-held"),
            dir.path().join("environment-id"),
        )
        .unwrap();
        launch["commandId"] = "untracked-repository".into();
        launch["workspaceStrategy"]["repositories"][1]["path"] = json!(project);
        assert!(crate::provider_jobs::launch_browser(dir.path(), &launch, || true).is_err());
    }

    #[test]
    fn edits_preserve_unbound_continue_mode_and_normalize_title() {
        let dir = fixture();
        let user = principal("full-access");
        let created = call(
            dir.path(),
            &user,
            "schedule_task",
            &json!({"projectId":"project","title":"Original","prompt":"Check status",
                "schedule":{"type":"interval","everyMs":3600000}}),
        )
        .unwrap();
        let id = created["scheduledTaskId"].as_str().unwrap();
        let db = open(dir.path()).unwrap();
        db.execute(
            "UPDATE scheduled_tasks SET thread_mode='continue' WHERE task_id=?1",
            [id],
        )
        .unwrap();
        call(
            dir.path(),
            &user,
            "schedule_task",
            &json!({"scheduledTaskId":id,"title":"  New title  \nExtra", "enabled":false}),
        )
        .unwrap();
        let task = load(&db, id).unwrap();
        assert_eq!(task["threadMode"], "continue");
        assert_eq!(task["title"], "New title");
        assert!(
            call(
                dir.path(),
                &user,
                "schedule_task",
                &json!({"scheduledTaskId":id,"title":42}),
            )
            .is_err()
        );
    }

    #[test]
    fn replayed_mcp_create_respects_edited_task_ceiling() {
        let dir = fixture();
        let restricted = principal("approval-required");
        let full = principal("full-access");
        let input = json!({"projectId":"project","clientRequestId":"retry","prompt":"Check status",
            "schedule":{"type":"interval","everyMs":3600000}});
        let created = call(dir.path(), &restricted, "schedule_task", &input).unwrap();
        let id = created["scheduledTaskId"].as_str().unwrap();
        let db = open(dir.path()).unwrap();
        db.execute(
            "UPDATE scheduled_tasks SET runtime_mode='full-access' WHERE task_id=?1",
            [id],
        )
        .unwrap();
        assert!(call(dir.path(), &restricted, "schedule_task", &input).is_err());
        let replay = call(dir.path(), &full, "schedule_task", &input).unwrap();
        assert_eq!(replay["scheduledTaskId"], id);
    }

    #[test]
    fn unbound_git_task_persists_isolated_workspace() {
        let dir = fixture();
        let repo = dir.path().join("project");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("tracked.txt"), "committed").unwrap();
        git(&repo, &["add", "tracked.txt"]);
        git(
            &repo,
            &[
                "-c",
                "user.email=test@example.com",
                "-c",
                "user.name=Test",
                "-c",
                "commit.gpgSign=false",
                "commit",
                "-qm",
                "Base",
            ],
        );
        std::fs::write(repo.join("tracked.txt"), "dirty checkout").unwrap();
        std::fs::write(dir.path().join("environment-id"), "local").unwrap();
        let db = open(dir.path()).unwrap();
        db.execute(
            "UPDATE projection_projects SET workspace_root=?1 WHERE project_id='project'",
            [repo.to_str().unwrap()],
        )
        .unwrap();
        let _workers = crate::provider_jobs::prepare(dir.path(), None).unwrap();
        let user = principal("full-access");
        let task = call(
            dir.path(),
            &user,
            "schedule_task",
            &json!({"projectId":"project","prompt":"Check status",
                "schedule":{"type":"interval","everyMs":3600000}}),
        )
        .unwrap();
        let id = task["scheduledTaskId"].as_str().unwrap();
        let saved = load(&db, id).unwrap();
        assert_eq!(
            saved["workspaceStrategy"],
            json!({"type":"worktree","baseRef":"main","startFromOrigin":true})
        );

        super::super::runner::run_now(dir.path(), id).unwrap();
        let worktree: String = db.query_row(
            "SELECT json_extract(t.payload_json,'$.worktreePath')
             FROM native_provider_jobs j JOIN orchestration_v2_projection_threads t USING(thread_id)",
            [], |row| row.get(0),
        ).unwrap();
        let worktree = Path::new(&worktree);
        assert_ne!(
            worktree.canonicalize().unwrap(),
            repo.canonicalize().unwrap()
        );
        assert_eq!(
            git(worktree, &["rev-parse", "HEAD"]),
            git(&repo, &["rev-parse", "HEAD"])
        );
        assert_eq!(
            std::fs::read_to_string(worktree.join("tracked.txt")).unwrap(),
            "committed"
        );
        std::fs::write(worktree.join("tracked.txt"), "task changes").unwrap();
        assert_eq!(
            std::fs::read_to_string(repo.join("tracked.txt")).unwrap(),
            "dirty checkout"
        );

        let launch = json!({"projectId":"project","title":"Explicit checkout",
            "clientRequestId":"manual", "workspaceStrategy":{"type":"worktree",
                "baseRef":"main","branch":"explicit-checkout"}});
        let first =
            crate::provider_jobs::submit(dir.path(), "t3_thread_launch", &launch, &user).unwrap();
        let replay =
            crate::provider_jobs::submit(dir.path(), "t3_thread_launch", &launch, &user).unwrap();
        assert_eq!(first, replay);
        let existing = json!({
            "commandId":"existing-worktree", "projectId":"project", "title":"Reuse checkout",
            "modelSelection":{"instanceId":"codex","model":"gpt-6-luna"},
            "runtimeMode":"full-access", "interactionMode":"default",
            "workspaceStrategy":{"type":"existing_worktree","worktreePath":worktree}
        });
        let launched = crate::provider_jobs::launch_browser(dir.path(), &existing, || true)
            .expect("launch into an existing project worktree");
        let metadata: String = db
            .query_row(
                "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?1",
                [launched["threadId"].as_str().unwrap()],
                |row| row.get(0),
            )
            .unwrap();
        let metadata: Value = serde_json::from_str(&metadata).unwrap();
        assert_eq!(metadata["worktreePath"], worktree.to_str().unwrap());
        assert_eq!(
            metadata["branch"],
            git(worktree, &["branch", "--show-current"])
        );
        assert_eq!(
            std::fs::read_to_string(worktree.join("tracked.txt")).unwrap(),
            "task changes"
        );
        let mut unrelated = existing;
        unrelated["commandId"] = "invalid-existing-worktree".into();
        unrelated["workspaceStrategy"]["worktreePath"] = dir.path().to_str().unwrap().into();
        assert!(crate::provider_jobs::launch_browser(dir.path(), &unrelated, || true).is_err());

        std::fs::rename(
            dir.path().join("environment-id"),
            dir.path().join("environment-id-held"),
        )
        .unwrap();
        let mut rollback = launch.clone();
        rollback["clientRequestId"] = "rollback".into();
        rollback["workspaceStrategy"]["branch"] = "aborted-checkout".into();
        assert!(
            crate::provider_jobs::submit(dir.path(), "t3_thread_launch", &rollback, &user).is_err()
        );
        assert!(!git(&repo, &["branch", "--list"]).contains("aborted-checkout"));
        std::fs::rename(
            dir.path().join("environment-id-held"),
            dir.path().join("environment-id"),
        )
        .unwrap();

        let mut invalid = launch;
        invalid["clientRequestId"] = "invalid".into();
        invalid["workspaceStrategy"]["baseRef"] = "missing-ref".into();
        invalid["workspaceStrategy"]["branch"] = "invalid-checkout".into();
        assert!(
            crate::provider_jobs::submit(dir.path(), "t3_thread_launch", &invalid, &user)
                .unwrap_err()
                .contains("missing-ref")
        );
        assert_eq!(
            git(&repo, &["worktree", "list", "--porcelain"])
                .lines()
                .filter(|line| line.starts_with("worktree "))
                .count(),
            3
        );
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
