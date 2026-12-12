use super::*;
use rusqlite::OptionalExtension;
use serde::Deserialize;
use std::collections::VecDeque;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub(super) const ACTIONS: &[&str] = &[
    "list",
    "read",
    "edit",
    "cancel",
    "reorder",
    "promote_to_steer",
];

pub(super) fn caller(db: &Connection, principal: &McpPrincipal) -> Result<Option<String>> {
    let table = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='native_agent_mcp_sessions')",
        [],
        |row| row.get::<_, bool>(0),
    )?;
    if !table {
        return Ok(None);
    }
    Ok(db
        .query_row(
            "SELECT thread_id FROM native_agent_mcp_sessions WHERE session_id=?",
            [&principal.session_id],
            |row| row.get(0),
        )
        .optional()?)
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Input {
    action: String,
    thread_id: Option<String>,
    queued_run_id: Option<String>,
    target_run_id: Option<String>,
    text: Option<String>,
    cursor: Option<usize>,
    limit: Option<usize>,
}

pub(super) fn call(dir: &Path, principal: &McpPrincipal, args: &Value) -> Result<Value> {
    let input = Input::deserialize(args)?;
    let db =
        Connection::open_with_flags(dir.join("statev2.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::from_secs(5))?;
    let tx = db.unchecked_transaction()?;
    let caller = caller(&tx, principal)?;
    let thread = input
        .thread_id
        .as_deref()
        .or(caller.as_deref())
        .filter(|id| !id.trim().is_empty())
        .ok_or("A threadId is required outside a thread.")?;
    if !matches!(input.action.as_str(), "list" | "read") {
        if !principal
            .scopes
            .iter()
            .any(|scope| scope == "orchestration:operate")
        {
            return Err("Access denied.".into());
        }
        tx.commit()?;
        return mutate(dir, &db, principal, &input, args, thread, caller.as_deref());
    }
    if !tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_threads
           WHERE thread_id=? AND deleted_at IS NULL)",
        [thread],
        |row| row.get::<_, bool>(0),
    )? {
        return Err(format!("Thread {thread} was not found.").into());
    }
    if input.action == "read" {
        let run = input
            .queued_run_id
            .as_deref()
            .ok_or("This action needs `queuedRunId`.")?;
        let text: Option<String> = tx.query_row(
            "SELECT json_extract(m.payload_json, '$.text')
             FROM orchestration_v2_projection_runs r JOIN orchestration_v2_projection_messages m
               ON m.thread_id=r.thread_id AND m.message_id=json_extract(r.payload_json,'$.userMessageId')
             WHERE r.thread_id=?1 AND r.run_id=?2 AND r.status='queued'",
            params![thread, run], |row| row.get(0),
        ).optional()?.flatten();
        return Ok(entry(
            run,
            text.as_deref().ok_or("The queued message was not found.")?,
            16000,
        ));
    }
    let limit = input.limit.unwrap_or(20).clamp(1, 100);
    if input.limit == Some(0) {
        return Err("Invalid limit".into());
    }
    let cursor = input.cursor.unwrap_or_default();
    let mut select = tx.prepare(
        "SELECT r.run_id, r.requested_at, json_extract(m.payload_json,'$.text'),
                json_type(m.payload_json,'$.delegatedCompletion') IS NOT NULL
         FROM orchestration_v2_projection_runs r LEFT JOIN orchestration_v2_projection_messages m
           ON m.thread_id=r.thread_id AND m.message_id=json_extract(r.payload_json,'$.userMessageId')
         WHERE r.thread_id=? AND r.status='queued'
         ORDER BY COALESCE(json_extract(r.payload_json,'$.queuePosition'), r.ordinal), r.ordinal",
    )?;
    struct Queued {
        id: String,
        requested: String,
        text: Option<String>,
    }
    let mut messages = VecDeque::new();
    let mut completions = VecDeque::new();
    let mut rows = select.query([thread])?;
    while let Some(row) = rows.next()? {
        let queued = Queued {
            id: row.get(0)?,
            requested: row.get(1)?,
            text: row.get(2)?,
        };
        if row.get::<_, bool>(3)? {
            completions.push_back(queued);
        } else {
            messages.push_back(queued);
        }
    }
    let ordered = std::iter::from_fn(|| match (completions.front(), messages.front()) {
        (Some(completion), Some(message)) if completion.requested <= message.requested => {
            completions.pop_front()
        }
        (_, Some(_)) => messages.pop_front(),
        (_, None) => completions.pop_front(),
    });
    let mut page = ordered.skip(cursor).take(limit + 1).collect::<Vec<_>>();
    let next_cursor = (page.len() > limit).then(|| cursor + limit);
    page.truncate(limit);
    let items = page
        .iter()
        .filter_map(|run| run.text.as_deref().map(|text| entry(&run.id, text, 1000)))
        .collect::<Vec<_>>();
    Ok(json!({"items": items, "nextCursor": next_cursor}))
}

fn entry(run: &str, text: &str, limit: usize) -> Value {
    let mut chars = text.chars();
    let text: String = chars.by_ref().take(limit).collect();
    json!({"queuedRunId":run, "truncated":chars.next().is_some(), "text":text})
}

fn mutate(
    dir: &Path,
    db: &Connection,
    principal: &McpPrincipal,
    input: &Input,
    args: &Value,
    thread: &str,
    caller: Option<&str>,
) -> Result<Value> {
    let run = input
        .queued_run_id
        .as_deref()
        .ok_or("This action needs `queuedRunId`.")?;
    let mut command = json!({
        "commandId":uuid::Uuid::new_v4().to_string(), "threadId":thread, "runId":run
    });
    command["type"] = match input.action.as_str() {
        "cancel" => "queued-run.cancel",
        "promote_to_steer" => {
            let target = input
                .target_run_id
                .as_deref()
                .ok_or("This action needs `targetRunId`.")?;
            command.as_object_mut().unwrap().remove("runId");
            command["queuedRunId"] = run.into();
            command["targetRunId"] = target.into();
            "queued-message.promote-to-steer"
        }
        "reorder" => {
            let before = args
                .get("beforeRunId")
                .ok_or("This action needs `beforeRunId`.")?;
            if !before.is_null() && !before.is_string() {
                return Err("Invalid beforeRunId.".into());
            }
            command["beforeRunId"] = before.clone();
            "queued-run.reorder"
        }
        "edit" => {
            let text = input.text.as_deref().ok_or("This action needs `text`.")?;
            if text.encode_utf16().count() > 100_000 {
                return Err("Invalid queued message text.".into());
            }
            if text.trim().eq_ignore_ascii_case("/logout") {
                return Err("A queued message cannot be edited into a provider sign-out.".into());
            }
            command["text"] = text.into();
            "queued-run.edit"
        }
        _ => return Err("Invalid queue action.".into()),
    }
    .into();
    let target_run = (input.action == "promote_to_steer")
        .then_some(input.target_run_id.as_deref())
        .flatten();
    let queued_run = (input.action == "promote_to_steer").then_some(run);
    let authorized =
        || authorize_write(db, principal, caller, thread, target_run, queued_run).is_ok();
    // A parked message later reaches a turn the editor may not be allowed to write to, and a
    // command never steers one, so either edit leaves it an ordinary queued message.
    if input.action == "edit" {
        let unrestricted = authorize_write(db, principal, caller, thread, None, None)
            .map_err(|error| error.to_string())?;
        if !unrestricted
            || command["text"]
                .as_str()
                .is_some_and(|text| text.trim_start().starts_with('/'))
        {
            crate::provider_jobs::unpark(dir, run).map_err(|error| error.to_string())?;
        }
    }
    crate::provider_jobs::dispatch_browser_command(dir, &command, authorized)
        .map_err(|error| error.to_string().into())
}

/// The broadest modes this client may act with now, as a runtime rank and an
/// interaction mode, with the link its thread's work came through.
fn caller_limits(
    db: &Connection,
    principal: &McpPrincipal,
    caller: Option<&str>,
) -> Result<(usize, String, Option<String>)> {
    use crate::provider_jobs::rank;

    if !db.query_row(
        "SELECT EXISTS(SELECT 1 FROM auth_sessions
         WHERE session_id=? AND subject='mcp-client' AND method='bearer-access-token'
           AND revoked_at IS NULL AND julianday(expires_at)>julianday('now')
           AND EXISTS(SELECT 1 FROM json_each(scopes) WHERE value='orchestration:operate'))",
        [&principal.session_id],
        |row| row.get::<_, bool>(0),
    )? {
        return Err("Access denied.".into());
    }
    let mut runtime = rank(&principal.runtime_mode_ceiling)?;
    let mut interaction = "default".to_owned();
    let mut link: Option<String> = None;
    if let Some(caller) = caller {
        let (mode, caller_interaction, caller_link): (String, String, Option<String>) = db.query_row(
            "SELECT t.runtime_mode,t.interaction_mode,
                CASE WHEN json_extract(t.payload_json,'$.linkOrigin.access') IS NOT 'full-access'
                       AND json_extract(t.payload_json,'$.linkOrigin.adopted') IS NOT 1
                     THEN json_extract(t.payload_json,'$.linkOrigin.sessionId') END
             FROM native_agent_mcp_sessions a
             JOIN native_provider_jobs j ON j.run_id=a.run_id AND j.thread_id=a.thread_id
             JOIN orchestration_v2_projection_runs r ON r.run_id=j.run_id AND r.thread_id=a.thread_id
             JOIN orchestration_v2_projection_threads t ON t.thread_id=a.thread_id
             WHERE a.session_id=?1 AND a.thread_id=?2 AND j.state='running'
               AND j.mode=?3 AND r.status IN ('preparing','starting','running','waiting')
               AND t.provider_instance_id=json_extract(j.selection,'$.instanceId')
               AND t.archived_at IS NULL AND t.deleted_at IS NULL",
            params![principal.session_id, caller, principal.runtime_mode_ceiling],
            |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
        )?;
        runtime = runtime.min(rank(&mode)?);
        interaction = caller_interaction;
        link = caller_link;
    }
    Ok((runtime, interaction, link))
}

/// Whether this client may act with full access, and whether its work is linked.
pub(super) fn caller_access(db: &Connection, principal: &McpPrincipal) -> Result<(bool, bool)> {
    let (runtime, interaction, link) =
        caller_limits(db, principal, principal.thread_id.as_deref())?;
    let full = runtime == crate::provider_jobs::rank("full-access")? && interaction == "default";
    Ok((full, link.is_some()))
}

fn authorize_write(
    db: &Connection,
    principal: &McpPrincipal,
    caller: Option<&str>,
    thread: &str,
    target_run: Option<&str>,
    queued_run: Option<&str>,
) -> Result<bool> {
    use crate::provider_jobs::rank;

    let (runtime, interaction, link) = caller_limits(db, principal, caller)?;
    let within_limits = |mode: &str, target_interaction: &str| -> Result<bool> {
        Ok(rank(mode)? <= runtime
            && (target_interaction == "plan"
                || target_interaction == "default" && interaction == "default"))
    };
    if caller != Some(thread) {
        let (mode, target_interaction, target_link): (String, String, Option<String>) = db.query_row(
            "SELECT runtime_mode,interaction_mode,json_extract(payload_json,'$.linkOrigin.sessionId')
             FROM orchestration_v2_projection_threads WHERE thread_id=?",
            [thread], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
        )?;
        if !within_limits(&mode, &target_interaction)? || link.is_some() && link != target_link {
            return Err("Access denied.".into());
        }
    }
    // A parked message is delivered later, into a turn whose modes are not recorded yet,
    // so only a caller allowed any turn may park one.
    let unrestricted = runtime == rank("full-access")? && interaction == "default";
    if let (Some(run), Some(queued)) = (target_run, queued_run)
        && !crate::provider_jobs::reorders_only(db, queued, run)?
    {
        let started: Option<(String, String)> = db
            .query_row(
                "SELECT json_extract(a.payload_json,'$.startedModes.runtimeMode'),
                    json_extract(a.payload_json,'$.startedModes.interactionMode')
             FROM orchestration_v2_projection_runs r
             JOIN orchestration_v2_projection_run_attempts a
               ON a.attempt_id=json_extract(r.payload_json,'$.activeAttemptId')
             JOIN orchestration_v2_projection_provider_turns t
               ON t.run_attempt_id=a.attempt_id AND t.status='running'
             WHERE r.thread_id=?1 AND r.run_id=?2 AND a.status='running'
               AND NOT EXISTS(SELECT 1 FROM native_provider_restarts s WHERE s.run_id=r.run_id)",
                params![thread, run],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        match started {
            Some((mode, target_interaction)) if !within_limits(&mode, &target_interaction)? => {
                return Err("Access denied.".into());
            }
            None if !unrestricted => return Err("Access denied.".into()),
            _ => {}
        }
    }
    Ok(unrestricted)
}
