//! `t3_thread_interrupt`, as Node's ThreadManagementService.interruptThread picks its run.
use super::*;
use sha2::{Digest, Sha256};

const ACTIVE: [&str; 4] = ["preparing", "starting", "running", "waiting"];
const TERMINAL: [&str; 5] = [
    "completed",
    "failed",
    "cancelled",
    "interrupted",
    "rolled_back",
];

fn coded(code: &str, message: String) -> String {
    json!({"code": code, "message": message}).to_string()
}

pub(crate) fn mcp_call(
    dir: &Path,
    principal: &McpPrincipal,
    args: &Value,
) -> std::result::Result<Value, String> {
    let thread = args["threadId"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| coded("invalid_params", "threadId is required.".into()))?;
    if args["stop"] == true {
        return Err(coded("invalid_request", "Stopping a thread with stop: true is not available on this server yet. Leave out stop to interrupt its running turn.".into()));
    }
    let run = match args.get("runId") {
        None | Some(Value::Null) => None,
        Some(Value::String(run)) => Some(run.as_str()),
        Some(_) => return Err(coded("invalid_params", "runId must be a string.".into())),
    };
    let db = open(dir).map_err(|error| error.to_string())?;
    let found: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_threads WHERE thread_id=?1 AND deleted_at IS NULL)",
        [thread], |row| row.get(0),
    ).map_err(|error| error.to_string())?;
    if !found {
        return Err(coded(
            "thread_not_found",
            format!("Thread {thread} was not found."),
        ));
    }
    let runs = db.prepare("SELECT run_id,status FROM orchestration_v2_projection_runs WHERE thread_id=?1 ORDER BY ordinal DESC")
        .and_then(|mut statement| statement
            .query_map([thread], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>())
        .map_err(|error| error.to_string())?;
    drop(db);
    let explicit = match run {
        Some(run) => Some(runs.iter().find(|(id, _)| id == run).ok_or_else(|| {
            coded(
                "run_not_found",
                format!("Run {run} does not belong to thread {thread}."),
            )
        })?),
        None => None,
    };
    let not_interruptible = |run: &str| {
        coded(
            "thread_not_interruptible",
            format!("Run {run} is not currently interruptible."),
        )
    };
    if let Some((id, status)) = explicit
        && TERMINAL.contains(&status.as_str())
    {
        return Ok(json!({"threadId": thread, "runId": id, "status": status}));
    }
    let (kind, target) = match explicit {
        Some((id, status)) if status == "queued" => ("queued-run.cancel", id),
        _ => match runs
            .iter()
            .find(|(_, status)| ACTIVE.contains(&status.as_str()))
        {
            None if run.is_none() => {
                return Ok(json!({"threadId": thread, "runId": null, "status": "no_active_run"}));
            }
            None => return Err(not_interruptible(run.unwrap_or_default())),
            Some((id, _)) if run.is_some_and(|run| run != id) => {
                return Err(not_interruptible(run.unwrap_or_default()));
            }
            Some((id, _)) => ("run.interrupt", id),
        },
    };
    // A retry with the same clientRequestId replays the first command's receipt.
    let command = match args["clientRequestId"].as_str() {
        Some(key) => format!(
            "mcp-interrupt:{:x}",
            Sha256::digest(format!("{}\n{thread}\n{key}", principal.session_id))
        ),
        None => format!("mcp-interrupt:{}", uuid::Uuid::new_v4()),
    };
    let mut input =
        json!({"type": kind, "commandId": command, "threadId": thread, "runId": target});
    if kind == "run.interrupt"
        && let Some(reason) = args["reason"].as_str()
    {
        input["reason"] = reason.into();
    }
    control::dispatch(dir, &input, || true).map_err(|error| match error.to_string() {
        message if message == "Run is not interruptible in this thread" => {
            not_interruptible(target)
        }
        message => message,
    })?;
    Ok(json!({"threadId": thread, "runId": target, "status": "interrupt_requested"}))
}
