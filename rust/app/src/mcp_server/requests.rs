//! Node's `t3_pending_request`: list, read and answer a thread's pending user questions.
use super::{
    access::{Failure, unavailable},
    configure::{assert_within, limits, load, owns_run, target},
};
use crate::serve::auth::McpPrincipal;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::{Map, Value, json};
use std::path::Path;

/// The fields Node's result schema keeps; a provider may store more.
const QUESTION: &[&str] = &[
    "id",
    "header",
    "question",
    "options",
    "multiSelect",
    "allowCustomAnswer",
    "initialAnswer",
    "required",
];
const OPTION: &[&str] = &["label", "description", "value", "preview"];

fn keep(value: &Value, fields: &[&str]) -> Value {
    Value::Object(
        fields
            .iter()
            .filter_map(|key| Some(((*key).to_owned(), value.get(*key)?.clone())))
            .collect::<Map<_, _>>(),
    )
}

/// The questions of one request that still waits for an answer.
fn questions(db: &Connection, thread: &str, request: &str) -> Result<Value, Failure> {
    let missing = || {
        (
            "invalid_request",
            "The pending user-input request was not found.".to_owned(),
        )
    };
    let (status, item): (String, String) = db
        .query_row(
            "SELECT q.status,i.payload_json
             FROM orchestration_v2_projection_runtime_requests q
             JOIN orchestration_v2_projection_turn_items i
               ON i.thread_id=q.thread_id AND i.type='user_input_request'
              AND json_extract(i.payload_json,'$.requestId')=q.runtime_request_id
             WHERE q.thread_id=?1 AND q.runtime_request_id=?2 AND q.kind='user_input'",
            params![thread, request],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| unavailable())?
        .ok_or_else(missing)?;
    match status.as_str() {
        "pending" => {}
        "resolved" => {
            return Err((
                "invalid_request",
                "The user-input request was already answered.".into(),
            ));
        }
        status => {
            return Err((
                "invalid_request",
                format!("The user-input request is no longer pending ({status})."),
            ));
        }
    }
    let item: Value = serde_json::from_str(&item).map_err(|_| unavailable())?;
    Ok(item["questions"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|question| {
            let mut kept = keep(question, QUESTION);
            if let Some(options) = kept["options"].as_array() {
                kept["options"] = options.iter().map(|option| keep(option, OPTION)).collect();
            }
            kept
        })
        .collect())
}

pub(super) fn call(dir: &Path, principal: &McpPrincipal, args: &Value) -> Result<Value, Failure> {
    let invalid = |message: &str| ("invalid_params", message.to_owned());
    if !args.is_object() {
        return Err(invalid("Expected a tool argument object"));
    }
    let action = args["action"]
        .as_str()
        .filter(|action| matches!(*action, "list" | "read" | "respond"))
        .ok_or_else(|| invalid("Unknown action"))?;
    let given = |field: &str| args.get(field).filter(|value| !value.is_null());
    let request = given("requestId")
        .map(|value| {
            value
                .as_str()
                .filter(|id| !id.trim().is_empty())
                .ok_or_else(|| invalid("Invalid requestId"))
        })
        .transpose()?;
    let answers = given("answers")
        .map(|value| value.as_object().ok_or_else(|| invalid("Invalid answers")))
        .transpose()?;
    let writes = action == "respond";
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
    if writes && let Some(caller) = &caller {
        owns_run(&db, principal, caller)?;
    }
    let (id, thread) = target(&db, dir, principal, args, |_| {
        "The thread was not found.".to_owned()
    })?;
    if action == "list" {
        let ids = db
            .prepare(
                "SELECT runtime_request_id FROM orchestration_v2_projection_runtime_requests
                 WHERE thread_id=?1 AND kind='user_input' AND status='pending'
                 ORDER BY created_at, runtime_request_id",
            )
            .and_then(|mut statement| {
                statement
                    .query_map([id], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .map_err(|_| unavailable())?;
        return Ok(json!({"requestIds": ids}));
    }
    if writes {
        assert_within(
            &db,
            principal,
            id,
            &thread,
            limits(principal, caller.as_ref()),
        )?;
    }
    let needs = |field: &str| ("invalid_request", format!("This action needs `{field}`."));
    let request = request.ok_or_else(|| needs("requestId"))?;
    if !writes {
        let questions = questions(&db, id, request)?;
        return Ok(json!({"requestId": request, "questions": questions}));
    }
    let answers = answers.ok_or_else(|| needs("answers"))?;
    questions(&db, id, request)?;
    drop(db);
    let command = json!({
        "type": "runtime-request.respond",
        "commandId": format!("mcp:{}", uuid::Uuid::new_v4()),
        "threadId": id,
        "requestId": request,
        "answers": answers,
    });
    let result = crate::provider_jobs::dispatch_browser_command(dir, &command, || true)
        .map_err(|error| ("orchestration_error", error.to_string()))?;
    Ok(json!({"sequence": result["sequence"]}))
}
