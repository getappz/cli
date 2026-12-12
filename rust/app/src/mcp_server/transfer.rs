//! Node's `t3_thread_transfer`: fork a thread, merge a fork back, or list context transfers.
use super::{
    access::{Failure, unavailable},
    configure::{assert_within, limits, load, owns_run, target},
};
use crate::serve::auth::McpPrincipal;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::path::Path;

fn source_point(args: &Value) -> Result<Value, Failure> {
    let point = &args["sourcePoint"];
    if point.is_null() {
        return Ok(json!({"type":"latest_stable"}));
    }
    let key = match point["type"].as_str() {
        Some("latest_stable") => return Ok(json!({"type":"latest_stable"})),
        Some("run") => "runId",
        Some("checkpoint") => "checkpointId",
        _ => return Err(("invalid_params", "Invalid sourcePoint".into())),
    };
    let id = point[key]
        .as_str()
        .ok_or(("invalid_params", "Invalid sourcePoint".to_owned()))?;
    Ok(json!({"type":point["type"], key:id.trim()}))
}

pub(super) fn call(dir: &Path, principal: &McpPrincipal, args: &Value) -> Result<Value, Failure> {
    let invalid = |message: &str| ("invalid_params", message.to_owned());
    if !args.is_object() {
        return Err(invalid("Expected a tool argument object"));
    }
    let action = args["action"]
        .as_str()
        .filter(|action| matches!(*action, "fork" | "merge_back" | "status"))
        .ok_or_else(|| invalid("Unknown action"))?;
    let given = |field: &str| {
        args.get(field)
            .filter(|value| !value.is_null())
            .map(|value| {
                value
                    .as_str()
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .ok_or_else(|| invalid(&format!("Invalid {field}")))
            })
            .transpose()
    };
    let (thread_id, target_id, title) = (
        given("threadId")?,
        given("targetThreadId")?,
        given("title")?,
    );
    let point = source_point(args)?;
    let writes = action != "status";
    if writes
        && !principal
            .scopes
            .iter()
            .any(|s| s == "orchestration:operate")
    {
        return Err(("capability_denied", super::READ_ONLY_ATTACHMENT.into()));
    }
    let db =
        Connection::open_with_flags(dir.join("statev2.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|_| unavailable())?;
    let caller = match principal.thread_id.as_deref() {
        Some(id) => Some(load(&db, id)?.ok_or((
            "thread_not_found",
            "The calling thread was not found.".to_owned(),
        ))?),
        None => None,
    };
    let missing = |_: &str| "The thread was not found.".to_owned();
    if writes {
        if let Some(caller) = &caller {
            owns_run(&db, principal, caller)?;
        }
        // Node checks every thread the call names before it reads any of them.
        for named in [thread_id, target_id].into_iter().flatten() {
            if let Some(thread) = load(&db, named)? {
                assert_within(
                    &db,
                    principal,
                    named,
                    &thread,
                    limits(principal, caller.as_ref()),
                )?;
            }
        }
    }
    let (source, _) = target(&db, dir, principal, args, missing)?;
    if !writes {
        let transfers = db
            .prepare(
                "SELECT payload_json FROM orchestration_v2_projection_context_transfers
                 WHERE source_thread_id=?1 OR target_thread_id=?1 ORDER BY rowid",
            )
            .and_then(|mut statement| {
                statement
                    .query_map([source], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .map_err(|_| unavailable())?
            .iter()
            .map(|raw| {
                let saved: Value = serde_json::from_str(raw).map_err(|_| unavailable())?;
                Ok(json!({
                    "id": saved["id"],
                    "sourceThreadId": saved["sourceThreadId"],
                    "targetThreadId": saved["targetThreadId"],
                    "status": saved["status"],
                }))
            })
            .collect::<Result<Vec<_>, Failure>>()?;
        return Ok(json!({"transfers": transfers}));
    }
    let command_id = format!("command:mcp:{}", uuid::Uuid::new_v4());
    let mut command = json!({
        "commandId": command_id,
        "sourceThreadId": source,
        "sourcePoint": point,
        "createdBy": "agent",
        "creationSource": "mcp",
    });
    let receiver = if action == "merge_back" {
        let receiver = target_id.ok_or((
            "invalid_request",
            "This action needs `targetThreadId`.".to_owned(),
        ))?;
        if load(&db, receiver)?.is_none() {
            return Err(("thread_not_found", missing(receiver)));
        }
        command["type"] = "thread.merge_back".into();
        receiver.to_owned()
    } else {
        command["type"] = "thread.fork".into();
        // Node keeps the first line that says something.
        if let Some(line) = title.and_then(|title| {
            title
                .split(['\r', '\n', '\u{2028}', '\u{2029}'])
                .map(str::trim)
                .find(|line| !line.is_empty())
        }) {
            command["title"] = line.into();
        }
        format!("{command_id}:fork")
    };
    command["targetThreadId"] = receiver.clone().into();
    drop(db);
    let result = crate::provider_jobs::dispatch_browser_command(dir, &command, || true)
        .map_err(|error| ("orchestration_error", error.to_string()))?;
    Ok(json!({"sequence": result["sequence"], "targetThreadId": receiver}))
}
