//! `t3_thread_interrupt` with `stop: true`: the Stop button's `run.interrupt`, holding the queue.
use super::*;
use rusqlite::OptionalExtension;
use serde::Deserialize;
use sha2::{Digest, Sha256};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Input {
    thread_id: String,
    reason: Option<String>,
    client_request_id: Option<String>,
}

pub(super) fn stop(dir: &Path, principal: &McpPrincipal, args: &Value) -> Result<Value> {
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
    // Stop targets whichever turn is running, as the Stop button does, so `runId` is not used.
    let Some(run) = db.query_row(
        "SELECT run_id FROM orchestration_v2_projection_runs
         WHERE thread_id=?1 AND status IN ('preparing','starting','running','waiting')
         ORDER BY ordinal DESC LIMIT 1",
        [thread], |row| row.get::<_, String>(0),
    ).optional()? else {
        return Ok(json!({"threadId": thread, "runId": null, "status": "no_active_run"}));
    };
    // A retry with the same clientRequestId replays the first stop's receipt.
    let command_id = match &input.client_request_id {
        Some(key) => {
            let digest = Sha256::digest(format!("{}\0{key}\0thread-stop", principal.session_id));
            format!("mcp-{}", digest[..16].iter().map(|b| format!("{b:02x}")).collect::<String>())
        }
        None => uuid::Uuid::new_v4().to_string(),
    };
    let mut command = json!({
        "type": "run.interrupt", "commandId": command_id, "threadId": thread, "runId": run,
        "holdQueue": true,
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
