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
    let turn = start_turn(dir, input, environment)?;
    if let (Some(thread), false) = (turn["threadId"].as_str(), input["issue"].is_null()) {
        // A tracker that is down must not cost the step its agent.
        if let Err((_, detail)) = issue_links::link_for_workflow(dir, thread, &input["issue"]) {
            eprintln!("Could not link a workflow agent's thread to its issue: {detail}");
        }
    }
    Ok(turn)
}

fn start_turn(dir: &Path, input: &Value, environment: &str) -> Result<Value> {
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
    project: &str,
    strategy: &Value,
) -> Result<Option<(Option<PathBuf>, Option<String>)>> {
    let kind = strategy["type"].as_str();
    let at_root = strategy.is_null() || kind == Some("root");
    let existing = kind == Some("existing_worktree");
    if !at_root && !existing && kind != Some("worktree") {
        return Err("Unsupported workflow workspace".into());
    }
    let requested_branch = strategy.get("branch").map(|value| {
        value.as_str().map(str::trim).filter(|branch| !branch.is_empty() && !branch.starts_with('-'))
            .ok_or("Invalid workflow workspace branch")
    }).transpose()?;
    let root: String = tx.query_row(
        "SELECT workspace_root FROM projection_projects WHERE project_id=?1",
        [project],
        |row| row.get(0),
    )?;
    let root = Path::new(&root);
    let current_branch = |path: &Path| {
        git_project_value(path, &["symbolic-ref", "--quiet", "HEAD"]).ok()
            .and_then(|name| name.strip_prefix("refs/heads/").map(str::to_owned))
    };
    if at_root {
        return Ok(Some((None, requested_branch.map(str::to_owned).or_else(|| current_branch(root)))));
    }
    let project_file = match fs::read_to_string(root.join("t3.json")) {
        Ok(source) => crate::theme_cli::parse_settings(&source).ok_or("Invalid t3.json")?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Value::Null,
        Err(error) => return Err(error.into()),
    };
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
        return Ok(Some((Some(path.to_owned()), branch)));
    }
    // A new worktree is the project launch's own; only what that launch can't prepare is refused.
    if !project_file["worktreeLayout"].is_null() {
        return Err("Workflow worktrees with a layout require server workspace preparation".into());
    }
    super::launch_worktree::validate(strategy)?;
    Ok(None)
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
    let (active, queued) = tx.query_row(
        "SELECT j.state IN ('queued','running')
             AND r.status IN ('queued','preparing','starting','running','waiting'),
             r.status='queued'
         FROM native_provider_jobs j JOIN orchestration_v2_projection_runs r USING(run_id, thread_id)
         WHERE j.run_id=?1 AND j.thread_id=?2",
        params![turn, thread], |row| Ok((row.get::<_, bool>(0)?, row.get::<_, bool>(1)?)),
    ).optional()?.ok_or("Workflow turn was not found in the native provider queue")?;
    if !active {
        return Ok(json!("ended"));
    }
    let at = now();
    control::interrupt_run(&tx, thread, turn, &at)?;
    // Node cancels a queued turn, which leaves no Stop in the transcript.
    if !queued {
        control::request_interrupt(&tx, thread, turn, Some("Its workflow run was cancelled"), &at)?;
    }
    tx.commit()?;
    publish_projection(thread);
    worker::notify();
    worker::notify_settled();
    Ok(json!("stopped"))
}
