//! `t3_thread_interrupt` with `stop: true`: Node's `thread.stop`, which also holds the queue,
//! ends pull request watches, and stops delegated tasks.
use super::*;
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
    // A retry with the same clientRequestId reports the run the first stop interrupted.
    let command_id = match &input.client_request_id {
        Some(key) => {
            let digest = Sha256::digest(format!("{}\0{key}\0thread-stop", principal.session_id));
            format!("mcp-{}", digest[..16].iter().map(|b| format!("{b:02x}")).collect::<String>())
        }
        None => uuid::Uuid::new_v4().to_string(),
    };
    let authorized =
        || queue::authorize_write(&db, principal, caller.as_deref(), thread, None, None).is_ok();
    let reason = crate::provider_jobs::agent_stop_reason(input.reason.as_deref());
    let run = crate::provider_jobs::stop_thread(dir, &command_id, thread, &reason, authorized)
        .map_err(|_| format!("Unable to stop thread {thread}."))?;
    let status = if run.is_some() { "interrupt_requested" } else { "no_active_run" };
    Ok(json!({"threadId": thread, "runId": run, "status": status}))
}
