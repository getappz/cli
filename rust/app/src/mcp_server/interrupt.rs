//! Node's `t3_thread_interrupt`, served by the browser's `run.interrupt` command.
use super::*;
use rusqlite::OptionalExtension;
use serde::Deserialize;
use sha2::{Digest, Sha256};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Input {
    thread_id: String,
    run_id: Option<String>,
    reason: Option<String>,
    #[serde(default)]
    stop: bool,
    client_request_id: Option<String>,
}

pub(super) fn call(dir: &Path, principal: &McpPrincipal, args: &Value) -> Result<Value> {
    let input = Input::deserialize(args)?;
    if input.reason.as_ref().is_some_and(|r| r.encode_utf16().count() > 2_000) {
        return Err("Invalid reason".into());
    }
    let thread = input.thread_id.as_str();
    let db =
        Connection::open_with_flags(dir.join("statev2.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::from_secs(5))?;
    let caller = queue::caller(&db, principal)?;
    queue::authorize_write(&db, principal, caller.as_deref(), thread, None, None)
        .map_err(|_| format!("Thread {thread} was not found."))?;
    // Stop targets whichever turn is running, as the Stop button does.
    let run: Option<(String, String)> = match input.run_id.as_deref().filter(|_| !input.stop) {
        Some(run) => Some(db.query_row(
            "SELECT run_id,status FROM orchestration_v2_projection_runs WHERE thread_id=?1 AND run_id=?2",
            params![thread, run], |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?.ok_or_else(|| format!("Run {run} was not found in thread {thread}."))?),
        None => db.query_row(
            "SELECT run_id,status FROM orchestration_v2_projection_runs
             WHERE thread_id=?1 AND status IN ('preparing','starting','running','waiting')
             ORDER BY ordinal DESC LIMIT 1",
            [thread], |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?,
    };
    let Some((run, status)) = run else {
        return Ok(json!({"threadId": thread, "runId": null, "status": "no_active_run"}));
    };
    if matches!(status.as_str(), "completed" | "failed" | "cancelled" | "interrupted" | "rolled_back") {
        return Ok(json!({"threadId": thread, "runId": run, "status": status}));
    }
    // A retry with the same clientRequestId replays the first interrupt's receipt.
    let command_id = match &input.client_request_id {
        Some(key) => {
            let operation = if input.stop { "thread-stop" } else { "thread-interrupt" };
            let digest = Sha256::digest(format!("{}\0{key}\0{operation}", principal.session_id));
            format!("mcp-{}", digest[..16].iter().map(|b| format!("{b:02x}")).collect::<String>())
        }
        None => uuid::Uuid::new_v4().to_string(),
    };
    let mut command = json!({
        "type": "run.interrupt", "commandId": command_id, "threadId": thread, "runId": run,
        "holdQueue": input.stop,
    });
    if let Some(reason) = &input.reason {
        command["reason"] = reason.as_str().into();
    }
    let authorized =
        || queue::authorize_write(&db, principal, caller.as_deref(), thread, None, None).is_ok();
    crate::provider_jobs::dispatch_browser_command(dir, &command, authorized)
        .map_err(|error| error.to_string())?;
    Ok(json!({"threadId": thread, "runId": run, "status": "interrupt_requested"}))
}
