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
    if !input["outputSchema"].is_null() || !input["issue"].is_null() {
        return Err(
            "Structured output and issue-linked workflow agents require server services".into(),
        );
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
    let (tool, args, thread) = if !launch {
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
    };
    let receipt = submit_browser(dir, tool, &args, &request, || {
        crate::mcp_server::workflows_enabled(dir)
    })?;
    Ok(turn(&receipt))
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
    let (status, reply): (String, String) = open(dir)?.query_row(
        "SELECT r.status, CASE WHEN r.status='completed' THEN coalesce((
            SELECT json_extract(m.payload_json, '$.text')
            FROM orchestration_v2_projection_messages m
            WHERE m.thread_id=j.thread_id AND m.run_id=j.run_id AND m.role='assistant'
            ORDER BY m.created_at DESC, m.rowid DESC LIMIT 1), '') ELSE '' END
         FROM native_provider_jobs j JOIN orchestration_v2_projection_runs r USING (run_id, thread_id)
         WHERE j.run_id=?1 AND j.thread_id=?2",
        params![turn, thread], |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?.ok_or("Workflow turn was not found in the native provider queue")?;
    Ok(match status.as_str() {
        "completed" => json!({"ending":"completed","detail":"","reply":reply}),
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
    control::interrupt_run(&tx, turn, &now())?;
    tx.commit()?;
    publish_projection(thread);
    worker::notify();
    worker::notify_settled();
    Ok(json!("stopped"))
}
