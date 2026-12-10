//! `t3_thread_send_attachments`: uploads, or files the thread already holds, as a new message.
//! Node's handler is `mcp/toolkits/attachment/handlers.ts`.
use super::*;
use crate::serve::attachments::{pending_upload_problem, thread_attachment_is_pending};
use std::collections::HashSet;

/// A refusal with the code Node's tool reports.
pub(crate) type Refusal = (&'static str, String);

fn invalid(message: impl Into<String>) -> Refusal {
    ("invalid_request", message.into())
}

/// Input Node's schema refuses before its handler runs; MCP reports it as invalid parameters.
fn malformed(message: impl Into<String>) -> Refusal {
    ("invalid_params", message.into())
}

fn storage(error: impl std::fmt::Display) -> Refusal {
    ("orchestration_error", error.to_string())
}

pub(crate) fn send(
    dir: &Path,
    args: &Value,
    principal: &McpPrincipal,
) -> std::result::Result<Value, Refusal> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Input {
        thread_id: Option<String>,
        message: Option<String>,
        attachments: Vec<Value>,
    }
    let input: Input = serde::Deserialize::deserialize(args)
        .map_err(|error: serde_json::Error| malformed(error.to_string()))?;
    if !(1..=8).contains(&input.attachments.len()) {
        return Err(malformed("Send between 1 and 8 attachments."));
    }
    let text = input.message.unwrap_or_default();
    // The schema's limit counts UTF-16 units, as JavaScript does.
    if text.encode_utf16().count() > 120_000 {
        return Err(malformed(
            "The message may contain up to 120000 characters.",
        ));
    }
    let target = input
        .thread_id
        .as_deref()
        .or(principal.thread_id.as_deref())
        .filter(|thread| !thread.trim().is_empty())
        .ok_or_else(|| {
            (
                "target_required",
                "Pass threadId: this MCP client is not running inside a T3 thread.".to_owned(),
            )
        })?;

    let db = open(dir).map_err(storage)?;
    let (mode, archived): (String, bool) = db
        .query_row(
            "SELECT runtime_mode,archived_at IS NOT NULL FROM orchestration_v2_projection_threads
             WHERE thread_id=?1 AND deleted_at IS NULL",
            [target],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(storage)?
        .ok_or_else(|| ("thread_not_found", "The thread was not found.".to_owned()))?;
    if rank(&mode).map_err(storage)? > rank(&principal.runtime_mode_ceiling).map_err(storage)? {
        return Err((
            "runtime_mode_escalation_denied",
            "Thread mode exceeds the credential ceiling".into(),
        ));
    }
    if archived {
        return Err(invalid(
            "Unarchive the target thread before sending attachments.",
        ));
    }

    // Only a pending upload is taken as the caller describes it; anything else must already be
    // on the thread, and goes out with the metadata stored there.
    let mut statement = db
        .prepare(
            "SELECT attachment.value FROM orchestration_v2_projection_messages message,
                    json_each(message.payload_json,'$.attachments') attachment
             WHERE message.thread_id=?1",
        )
        .map_err(storage)?;
    let stored = statement
        .query_map([target], |row| row.get::<_, String>(0))
        .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
        .map_err(storage)?;
    let stored = stored
        .iter()
        .map(|item| serde_json::from_str::<Value>(item))
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(storage)?;
    drop(statement);
    drop(db);
    let attachments = input
        .attachments
        .into_iter()
        .map(|item| {
            if thread_attachment_is_pending(&item) {
                return Ok(item);
            }
            stored
                .iter()
                .find(|held| held["id"] == item["id"])
                .cloned()
                .ok_or_else(|| {
                    invalid("Attachments must be pending uploads or already belong to the target thread.")
                })
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut seen = HashSet::new();
    if !attachments
        .iter()
        .all(|item| seen.insert(item["id"].as_str().map(str::to_owned)))
    {
        return Err(storage("Duplicate attachment ids are not allowed."));
    }
    if let Some(problem) = attachments
        .iter()
        .find_map(|item| pending_upload_problem(dir, item))
    {
        return Err(storage(problem));
    }

    let command = format!("mcp:{}", id());
    let args = json!({"threadId":target,"message":text,"mode":"steer"});
    let agent = AgentSend {
        ceiling: &principal.runtime_mode_ceiling,
        sender: principal.thread_id.as_deref(),
        existing: &stored,
    };
    let browser = BrowserIds {
        thread: None,
        message: Some(&command),
        attachments: &attachments,
        model_selection: None,
        source: "mcp",
        command_id: &command,
        input: &args,
        title_seed: None,
        worktree: None,
        scheduled: None,
        workflow_origin: None,
        agent: Some(&agent),
    };
    let receipt = submit_browser(dir, "t3_thread_send", &args, &browser, || true)
        .map_err(|error| storage(error))?;
    Ok(
        json!({"threadId":receipt["threadId"],"messageId":command,"runId":receipt["runId"],"status":receipt["status"]}),
    )
}
