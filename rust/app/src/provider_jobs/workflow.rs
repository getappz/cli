use super::*;
use sha2::{Digest, Sha256};

pub(crate) fn call(dir: &Path, action: &str, input: &Value) -> Result<Value> {
    let local = fs::read_to_string(dir.join("environment-id"))?;
    if !input["environment"].is_null() && input["environment"].as_str() != Some(local.trim()) {
        return Err("Linked workflow agents are unavailable in the standalone host".into());
    }
    if !crate::mcp_server::workflows_enabled(dir) {
        return Err(crate::mcp_server::WORKFLOWS_OFF.into());
    }
    match action {
        "start" => start(dir, input, local.trim()),
        "result" => result(dir, input),
        "interrupt" => interrupt(dir, input),
        _ => Err("Unknown workflow agent operation".into()),
    }
}

fn start(dir: &Path, input: &Value, environment: &str) -> Result<Value> {
    if !input["issue"].is_null() {
        return Err("Issue-linked workflow agents require server services".into());
    }
    let key = input["key"]
        .as_str()
        .filter(|key| !key.is_empty())
        .ok_or("Missing workflow agent key")?;
    // Match the existing engine's command and message IDs across replays.
    let command = format!("workflow:{:x}", Sha256::digest(key.as_bytes()));
    let launch = input["thread"].is_null();
    let receipt_key = browser_request_key(launch, &command)?;
    if let Some(receipt) = request_receipt(&open(dir)?, &receipt_key, input)? {
        return Ok(turn(&receipt));
    }
    let mut origin = input["origin"].clone();
    for field in ["runId", "workflow", "step"] {
        if origin[field].as_str().is_none_or(str::is_empty) {
            return Err("Invalid workflow origin".into());
        }
    }
    origin["environmentId"] = environment.into();
    let (tool, mut args, thread) = if !launch {
        let thread = input["thread"].as_str().ok_or("Invalid workflow thread")?;
        if !input["launch"].is_null() {
            return Err(
                "A continued thread keeps its workspace, runtime mode and interaction mode".into(),
            );
        }
        (
            "t3_thread_send",
            json!({"threadId": thread, "message": input["prompt"], "mode": "queue"}),
            None,
        )
    } else {
        let project = input["project"]
            .as_str()
            .ok_or("An agent step needs a project or thread")?;
        let project_id = if Path::new(project).is_absolute() {
            open(dir)?
                .query_row(
                    "SELECT project_id FROM projection_projects WHERE workspace_root=?1
                 AND archived_at IS NULL AND deleted_at IS NULL",
                    [project],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
                .ok_or_else(|| format!("No project is registered at {project}"))?
        } else {
            project.to_owned()
        };
        (
            "t3_thread_launch",
            json!({"projectId": project_id, "title": input["title"], "message": input["prompt"],
                "modelSelection": input["model"], "runtimeMode": input["launch"]["runtimeMode"],
                "interactionMode": input["launch"]["interactionMode"],
                "workspaceStrategy": input["launch"]["workspace"]}),
            Some(command.as_str()),
        )
    };
    if let Some(schema) = input.get("outputSchema") {
        args["outputSchema"] = schema.clone();
    }
    let request = BrowserIds {
        thread,
        message: Some(&command),
        attachments: &[],
        model_selection: None,
        source: "server",
        command_id: &command,
        input,
        title_seed: None,
        worktree: None,
        scheduled: None,
        workflow_origin: Some(&origin),
        agent: None,
    };
    let receipt = submit_browser(dir, tool, &args, &request, || {
        crate::mcp_server::workflows_enabled(dir)
    })?;
    Ok(turn(&receipt))
}

pub(super) fn prepare_workspace(
    tx: &Transaction,
    dir: &Path,
    project: &str,
    thread: &str,
    strategy: &Value,
) -> Result<(Option<PathBuf>, Option<String>)> {
    let kind = strategy["type"].as_str();
    let at_root = strategy.is_null() || kind == Some("root");
    let existing = kind == Some("existing_worktree");
    if !at_root
        && !existing
        && (kind != Some("worktree")
            || strategy.get("repositories").is_some_and(|value| !value.as_array().is_some_and(Vec::is_empty))
            || strategy.get("startFromOrigin").is_some_and(|value| value != false))
    {
        return Err("Workflow agents support new single-repository worktrees from a local ref".into());
    }
    let requested_branch = strategy.get("branch").map(|value| {
        value.as_str().map(str::trim).filter(|branch| !branch.is_empty() && !branch.starts_with('-'))
            .ok_or("Invalid workflow workspace branch")
    }).transpose()?;
    let (root, tracked, scripts): (String, String, String) = tx.query_row(
        "SELECT workspace_root, coalesce(tracked_folders_json, '[]'), coalesce(scripts_json, '[]')
         FROM projection_projects WHERE project_id=?1",
        [project],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let root = Path::new(&root);
    let current_branch = |path: &Path| {
        git_project_value(path, &["symbolic-ref", "--quiet", "HEAD"]).ok()
            .and_then(|name| name.strip_prefix("refs/heads/").map(str::to_owned))
    };
    if at_root {
        return Ok((None, requested_branch.map(str::to_owned).or_else(|| current_branch(root))));
    }
    let project_file = match fs::read_to_string(root.join("t3.json")) {
        Ok(source) => crate::theme_cli::parse_settings(&source).ok_or("Invalid t3.json")?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Value::Null,
        Err(error) => return Err(error.into()),
    };
    let saved_scripts: Vec<Value> = serde_json::from_str(&scripts)?;
    let config_scripts = project_file["scripts"].as_array().into_iter().flatten();
    let has_setup_script = |script: &Value| script["runOnWorktreeCreate"] == true;
    let local_setup = saved_scripts.iter().chain(config_scripts).any(has_setup_script);
    if existing {
        let path = strategy["worktreePath"].as_str().map(str::trim).map(Path::new)
            .filter(|path| path.is_absolute() && path.is_dir())
            .ok_or("The existing workflow worktree must be an absolute Git checkout path")?;
        if checkpoint::root(path)?.is_none() {
            return Err("The existing workflow worktree must be a Git checkout root".into());
        }
        let branch = current_branch(path);
        if let Some(expected) = requested_branch
            && branch.as_deref() != Some(expected)
        {
            return Err(format!("The existing workflow worktree is not on {expected}").into());
        }
        let config = settings(dir)?;
        let override_scripts = config["projectSettingsOverrides"][project]["defaultProjectScripts"].as_array();
        let legacy = config["projectScriptOverrides"].get(project);
        let launch_scripts = override_scripts.map(Vec::as_slice).or_else(|| {
            if config["projectSettingsFolded"] == true || legacy.is_some_and(Value::is_null) {
                return config["defaultProjectScripts"].as_array().map(Vec::as_slice);
            }
            legacy.and_then(Value::as_array).map(Vec::as_slice).or_else(|| {
                if saved_scripts.is_empty() {
                    config["defaultProjectScripts"].as_array().map(Vec::as_slice)
                } else {
                    Some(saved_scripts.as_slice())
                }
            })
        });
        if local_setup || launch_scripts.is_some_and(|scripts| scripts.iter().any(has_setup_script)) {
            return Err("Workflow worktree setup scripts require server workspace preparation".into());
        }
        return Ok((Some(path.to_owned()), branch));
    }
    if !project_file["worktreeLayout"].is_null()
        || !serde_json::from_str::<Vec<Value>>(&tracked)?.is_empty()
        || local_setup
        || root.join(".gitmodules").try_exists()?
    {
        return Err("Workflow worktrees with layout, tracked folders, setup scripts or submodules require server workspace preparation".into());
    }
    if checkpoint::root(root)?.is_none() {
        return Err("Workflow workspace must be a Git checkout root".into());
    }
    let reference = strategy["baseRef"]
        .as_str()
        .filter(|reference| !reference.is_empty())
        .ok_or("A workflow worktree needs a base ref")?;
    let base = git_project_value(root, &["rev-parse", "--verify", "--end-of-options", &format!("{reference}^{{commit}}")])?;
    if !git_project_value(root, &["ls-tree", &base, "--", ".gitmodules"])?.is_empty() {
        return Err("Workflow worktrees with submodules require server workspace preparation".into());
    }
    let suffix = thread.strip_prefix("workflow:").ok_or("Invalid workflow thread ID")?;
    let branch = requested_branch.map(str::to_owned).unwrap_or_else(|| format!("t3/workflow-{suffix}"));
    git_project_value(root, &["check-ref-format", &format!("refs/heads/{branch}")])?;
    let path = dir.join("workflow-worktrees").join(suffix);
    create_project_worktree(root, &path, &branch, &base)?;
    Ok((Some(path), Some(branch)))
}

fn turn(receipt: &Value) -> Value {
    json!({"threadId": receipt["threadId"], "turnId": receipt["runId"]})
}

fn target(input: &Value) -> Result<(&str, &str)> {
    let thread = input["threadId"]
        .as_str()
        .filter(|id| valid_browser_id(id))
        .ok_or("Invalid workflow thread")?;
    let turn = input["turnId"]
        .as_str()
        .filter(|id| valid_browser_id(id))
        .ok_or("Missing workflow turn ID")?;
    Ok((thread, turn))
}

fn result(dir: &Path, input: &Value) -> Result<Value> {
    let (thread, turn) = target(input)?;
    let db = open(dir)?;
    let tx = db.unchecked_transaction()?;
    let (status, reply, payload): (String, String, String) = tx.query_row(
        "SELECT r.status, CASE WHEN r.status='completed' THEN coalesce((
            SELECT json_extract(m.payload_json, '$.text')
            FROM orchestration_v2_projection_messages m
            WHERE m.thread_id=j.thread_id AND m.run_id=j.run_id AND m.role='assistant'
            ORDER BY m.created_at DESC, m.rowid DESC LIMIT 1), '') ELSE '' END,
            r.payload_json
         FROM native_provider_jobs j JOIN orchestration_v2_projection_runs r USING (run_id, thread_id)
         WHERE j.run_id=?1 AND j.thread_id=?2",
        params![turn, thread], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).optional()?.ok_or("Workflow turn was not found in the native provider queue")?;
    Ok(match status.as_str() {
        "completed" => {
            let payload: Value = serde_json::from_str(&payload)?;
            let mut result = json!({"ending":"completed","detail":"","reply":reply});
            if let Some(output) = payload["output"].get("value") {
                result["output"] = output.clone();
            } else if payload.get("outputSchema").is_some() && input["waitForOutput"] == true {
                let (ordinal, active) = tx.query_row(
                    "SELECT ordinal, status IN ('queued','preparing','starting','running','waiting')
                     FROM orchestration_v2_projection_runs
                     WHERE thread_id=?1 AND NOT(status='queued' AND json_extract(payload_json,'$.queueHeld') IS 1)
                     ORDER BY ordinal DESC LIMIT 1",
                    [thread],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, bool>(1)?)),
                )?;
                result["pendingOutput"] = json!({"ordinal":ordinal,"active":active});
            }
            result
        }
        "failed" => json!({"ending":"failed","detail":status,"reply":""}),
        "interrupted" | "cancelled" | "rolled_back" => {
            json!({"ending":"stopped","detail":status,"reply":""})
        }
        "queued" | "preparing" | "starting" | "running" | "waiting" => Value::Null,
        _ => return Err(format!("Unknown workflow turn status: {status}").into()),
    })
}

fn interrupt(dir: &Path, input: &Value) -> Result<Value> {
    let (thread, turn) = target(input)?;
    let mut db = open(dir)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let active = tx.query_row(
        "SELECT j.state IN ('queued','running')
             AND r.status IN ('queued','preparing','starting','running','waiting')
         FROM native_provider_jobs j JOIN orchestration_v2_projection_runs r USING(run_id, thread_id)
         WHERE j.run_id=?1 AND j.thread_id=?2",
        params![turn, thread], |row| row.get::<_, bool>(0),
    ).optional()?.ok_or("Workflow turn was not found in the native provider queue")?;
    if !active {
        return Ok(json!("ended"));
    }
    control::interrupt_run(&tx, thread, turn, &now())?;
    tx.commit()?;
    publish_projection(thread);
    worker::notify();
    worker::notify_settled();
    Ok(json!("stopped"))
}
