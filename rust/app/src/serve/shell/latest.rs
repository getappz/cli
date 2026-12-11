//! Which run a listed thread presents, and the error shown with it, as Node's shell query
//! decides them. The SQL expects the thread row to be aliased `t`.

use super::{Connection, Result, Value};
use crate::serve::thread_detail::calls_t3_tool;

/// Node's `isSilentRunForShell`: idle compactions stay out of the shell unless they fail.
pub(crate) fn silent(run: &str) -> String {
    format!(
        "({run}.status <> 'failed' AND EXISTS (
           SELECT 1 FROM orchestration_v2_projection_messages prompt
           WHERE prompt.message_id=json_extract({run}.payload_json,'$.userMessageId')
             AND prompt.role='user'
             AND lower(trim(json_extract(prompt.payload_json,'$.text'),
               char(9,10,11,12,13,32,160,5760,8192,8193,8194,8195,8196,8197,8198,8199,8200,8201,
                 8202,8232,8233,8239,8287,12288,65279)))='/compact'
             AND coalesce(json_array_length(prompt.payload_json,'$.attachments'),0)=0
             AND (json_extract(prompt.payload_json,'$.idleCompaction') IS NOT NULL
               OR (json_extract(prompt.payload_json,'$.createdBy')='agent'
                 AND json_extract(prompt.payload_json,'$.creationSource')='server')))
         AND NOT EXISTS (
           SELECT 1 FROM orchestration_v2_projection_turn_items compaction
           WHERE compaction.thread_id={run}.thread_id AND compaction.run_id={run}.run_id
             AND compaction.type='compaction' AND compaction.status='failed'))"
    )
}

/// The error item that ended `run`.
fn failure_item(run: &str) -> String {
    format!(
        "(SELECT item.turn_item_id FROM orchestration_v2_projection_turn_items item
          WHERE item.thread_id={run}.thread_id AND item.run_id={run}.run_id
            AND item.type='error' AND item.status='failed'
            AND item.node_id IS json_extract({run}.payload_json,'$.rootNodeId')
          ORDER BY item.updated_at DESC, item.ordinal DESC, item.turn_item_id DESC LIMIT 1)"
    )
}

const SESSION_ERROR: &str = "(SELECT json_extract(session.payload_json,'$.lastError')
  FROM orchestration_v2_projection_provider_session_bindings binding
  CROSS JOIN orchestration_v2_projection_provider_sessions session
    ON session.provider_session_id=binding.provider_session_id
  WHERE binding.thread_id=t.thread_id AND session.provider_instance_id=t.provider_instance_id
  ORDER BY session.updated_at DESC, session.provider_session_id DESC LIMIT 1)";

/// A usage limit that still blocks the queue wins; otherwise the newest run that was neither
/// held nor cancelled before starting while an earlier run outlived it.
pub(crate) fn run_id() -> String {
    format!(
        "coalesce(
          (SELECT blocked.run_id FROM orchestration_v2_projection_runs blocked
           WHERE blocked.run_id=(
               SELECT candidate.run_id FROM orchestration_v2_projection_runs candidate
               WHERE candidate.thread_id=t.thread_id AND candidate.status<>'queued'
                 AND NOT (candidate.status='cancelled'
                   AND json_extract(candidate.payload_json,'$.startedAt') IS NULL)
               ORDER BY candidate.completed_at IS NULL DESC, candidate.completed_at DESC,
                 candidate.ordinal DESC, candidate.run_id DESC LIMIT 1)
             AND blocked.status='failed'
             AND EXISTS (
               SELECT 1 FROM orchestration_v2_projection_turn_items blocker
               WHERE blocker.turn_item_id={blocker}
                 AND json_extract(blocker.payload_json,'$.failure.class')='usage_limit'
                 AND coalesce({SESSION_ERROR}=
                   json_extract(blocker.payload_json,'$.failure.message'),1))),
          (SELECT candidate.run_id FROM orchestration_v2_projection_runs candidate
           WHERE candidate.thread_id=t.thread_id
             AND NOT (candidate.status='queued'
               AND json_extract(candidate.payload_json,'$.queueHeld') IS 1)
             AND NOT (candidate.status='cancelled'
               AND json_extract(candidate.payload_json,'$.startedAt') IS NULL
               AND candidate.completed_at IS NOT NULL
               AND EXISTS (
                 SELECT 1 FROM orchestration_v2_projection_runs earlier
                 WHERE earlier.thread_id=candidate.thread_id AND earlier.ordinal<candidate.ordinal
                   AND earlier.status<>'queued' AND NOT {earlier_silent}
                   AND (earlier.completed_at IS NULL
                     OR julianday(earlier.completed_at)>=julianday(candidate.completed_at))))
             AND NOT {candidate_silent}
           ORDER BY candidate.ordinal DESC, candidate.run_id DESC LIMIT 1))",
        blocker = failure_item("blocked"),
        earlier_silent = silent("earlier"),
        candidate_silent = silent("candidate"),
    )
}

/// Columns `set_error` reads, for a query joining the presented run as `latest`.
/// Node's `deriveBlockedOnThreadWait`: the running turn is executing nothing but waits on
/// other threads. App-owned subagent rows track the child, including the one being waited for.
pub(crate) fn blocked_on_thread_wait(db: &Connection, thread: &str, run: &str) -> Result<bool> {
    let mut query = db.prepare_cached(
        "SELECT i.type, json_extract(i.payload_json, '$.toolName'),
                json_extract(i.payload_json, '$.input.mode')
         FROM orchestration_v2_projection_turn_items i
         JOIN orchestration_v2_projection_runs r ON r.run_id=i.run_id
         WHERE i.thread_id=?1 AND i.run_id=?2 AND r.status='running'
           AND i.status IN ('running', 'waiting')
           AND i.type IN ('command_execution', 'dynamic_tool', 'subagent', 'file_change',
                          'file_search', 'web_search', 'compaction')
           AND NOT (i.type='subagent'
             AND coalesce(json_extract(i.payload_json, '$.origin'), '')='app_owned')",
    )?;
    let mut rows = query.query([thread, run])?;
    let mut waiting = false;
    while let Some(row) = rows.next()? {
        let name: Option<String> = row.get(1)?;
        let mode: Option<String> = row.get(2)?;
        let waits = row.get::<_, String>(0)? == "dynamic_tool"
            && name.is_some_and(|name| {
                calls_t3_tool(&name, "t3_thread_wait")
                    || mode.as_deref() == Some("wait") && calls_t3_tool(&name, "delegate_task")
            });
        if !waits {
            return Ok(false);
        }
        waiting = true;
    }
    Ok(waiting)
}

pub(super) fn error_columns() -> String {
    format!(
        "{SESSION_ERROR} AS session_error,
         (SELECT payload_json FROM orchestration_v2_projection_turn_items
          WHERE latest.status='failed' AND turn_item_id={item}) AS failure_item",
        item = failure_item("latest"),
    )
}

/// Node's `threadErrorSummary`: a session error that differs from the run's failure replaces it.
pub(super) fn set_error(thread: &mut Value, item: Option<&str>, session: Option<String>) {
    let failure = item
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .map_or(Value::Null, |mut item| item["failure"].take());
    let replaced = session
        .as_deref()
        .is_some_and(|session| failure["message"] != session);
    let current = if replaced { &Value::Null } else { &failure };
    thread["usageLimitResetAt"] = if current["class"] == "usage_limit" {
        current["resetAt"].clone()
    } else {
        Value::Null
    };
    thread["lastErrorClass"] = current["class"].clone();
    thread["lastErrorCode"] = current["code"].clone();
    thread["lastError"] = session.map_or_else(|| failure["message"].clone(), Value::String);
}
