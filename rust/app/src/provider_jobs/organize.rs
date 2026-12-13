//! The commands that only change thread fields (pin, snooze, archive, rename, modes, order and
//! tags), as Node's decider applies them, and the `t3_thread_organize` MCP tool over some of
//! them. Settle and unsettle are in `settlement`.
use super::*;
use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};

pub(super) const COMMANDS: [&str; 14] = [
    "thread.pin",
    "thread.unpin",
    "thread.snooze",
    "thread.unsnooze",
    "thread.archive",
    "thread.unarchive",
    "thread.mark-unread",
    "thread.pin.reorder",
    "thread.active.reorder",
    "thread.auto-settle.set",
    "thread.tag.set",
    "thread.runtime-mode.set",
    "thread.interaction-mode.set",
    "thread.metadata.update",
];

/// How long a settle requested mid-turn waits for the turn, as Node does.
const SETTLE_AFTER_RUN_WAIT: Duration = Duration::from_secs(24 * 60 * 60);

pub(super) fn dispatch(dir: &Path, input: &Value, authorized: impl Fn() -> bool) -> Result<Value> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Command {
        #[serde(rename = "type")]
        kind: String,
        command_id: String,
        thread_id: String,
        order_key: Option<String>,
        snoozed_until: Option<String>,
        reason: Option<String>,
    }
    let command: Command = serde::Deserialize::deserialize(input)?;
    if !valid_browser_id(&command.command_id) || !valid_browser_id(&command.thread_id) {
        return Err("Invalid command or thread identifier".into());
    }
    if command.kind == "thread.unsnooze" && command.reason.as_deref() != Some("user") {
        return Err("Invalid unsnooze reason".into());
    }
    if command
        .order_key
        .as_deref()
        .is_some_and(|key| key.is_empty() || key != key.trim())
    {
        return Err("Invalid order key".into());
    }
    if command.kind == "thread.metadata.update" {
        check_metadata(input)?;
    }
    let mut db = open(dir)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !authorized() {
        return Err("Missing orchestration permission".into());
    }
    let key = browser_request_key(false, &command.command_id)?;
    if let Some(result) = request_receipt(&tx, &key, input)? {
        return Ok(result);
    }
    let thread_id = command.thread_id.as_str();
    let thread = read_thread(&tx, thread_id)?;
    let archived = !thread["archivedAt"].is_null();
    match command.kind.as_str() {
        "thread.archive" if archived => {
            return Err(format!("Thread {thread_id} is already archived.").into());
        }
        "thread.unarchive" if !archived => {
            return Err(format!("Thread {thread_id} is not archived.").into());
        }
        "thread.pin"
        | "thread.unpin"
        | "thread.snooze"
        | "thread.unsnooze"
        | "thread.pin.reorder"
        | "thread.active.reorder"
        | "thread.auto-settle.set"
            if archived =>
        {
            return Err(format!("Thread {thread_id} is archived.").into());
        }
        _ => {}
    }
    let now_ms = DateTime::<Utc>::from(std::time::SystemTime::now());
    let at = timestamp(now_ms);
    let mut next = thread.clone();
    let event = match command.kind.as_str() {
        "thread.archive" => {
            if has_running_delegated_tasks(&tx, thread_id)? {
                return Err(format!("Thread {thread_id} has running delegated tasks. Wait for them or cancel them before archiving.").into());
            }
            archive(&mut next, &at);
            control::cancel_unstarted(&tx, thread_id, &at)?;
            super::link_request::close_pending(&tx, thread_id, &at)?;
            "thread.archived"
        }
        "thread.unarchive" => {
            next["archivedAt"] = Value::Null;
            next["updatedAt"] = at.clone().into();
            "thread.unarchived"
        }
        "thread.snooze" => {
            let until = command.snoozed_until.as_deref().unwrap_or_default();
            let parsed = DateTime::parse_from_rfc3339(until)
                .ok()
                .filter(|until| *until > now_ms);
            let Some(parsed) = parsed else {
                return Err(format!(
                    "Thread {thread_id} snooze wake time {until} is not in the future."
                )
                .into());
            };
            check_snoozable(&tx, thread_id)?;
            next["snoozedUntil"] = timestamp(parsed.with_timezone(&Utc)).into();
            next["snoozedAt"] = at.clone().into();
            next["updatedAt"] = at.clone().into();
            match next["limitRecovery"].as_object_mut() {
                Some(recovery) => {
                    recovery.insert("snooze".into(), false.into());
                }
                None => next["limitRecovery"] = Value::Null,
            }
            "thread.snoozed"
        }
        "thread.unsnooze" => {
            if !next["snoozedUntil"].is_null() {
                next["lastSnoozeWakeAt"] = at.clone().into();
                next["updatedAt"] = at.clone().into();
            }
            next["snoozedUntil"] = Value::Null;
            next["snoozedAt"] = Value::Null;
            "thread.unsnoozed"
        }
        "thread.pin" => {
            let pinned = !next["pinnedAt"].is_null();
            let settled = next["settledOverride"] == "settled";
            let snoozed = !next["snoozedUntil"].is_null();
            if !pinned {
                next["pinnedAt"] = at.clone().into();
                if let Some(order) = &command.order_key {
                    next["pinOrderKey"] = order.as_str().into();
                }
            }
            if settled {
                next["settledOverride"] = "active".into();
                next["settledAt"] = Value::Null;
                next["unsettledAt"] = at.clone().into();
            }
            next["snoozedUntil"] = Value::Null;
            next["snoozedAt"] = Value::Null;
            if snoozed {
                next["lastSnoozeWakeAt"] = at.clone().into();
            }
            if !pinned || settled || snoozed {
                next["updatedAt"] = at.clone().into();
            }
            "thread.pinned"
        }
        "thread.unpin" => {
            if !next["pinnedAt"].is_null() {
                next["updatedAt"] = at.clone().into();
            }
            next["pinnedAt"] = Value::Null;
            next["pinOrderKey"] = Value::Null;
            "thread.unpinned"
        }
        "thread.pin.reorder" => {
            // Refused after an unpin, so a late request cannot restore a cleared pin.
            if next["pinnedAt"].is_null() {
                return Err(
                    format!("Thread {thread_id} is not pinned and cannot be reordered.").into(),
                );
            }
            let order = command.order_key.as_deref().ok_or("Missing order key")?;
            if next["pinOrderKey"] != order {
                next["pinOrderKey"] = order.into();
                next["updatedAt"] = at.clone().into();
            }
            "thread.pin-reordered"
        }
        "thread.active.reorder" => {
            if !next["pinnedAt"].is_null() || next["settledOverride"] == "settled" {
                return Err(
                    format!("Thread {thread_id} is not active and cannot be reordered.").into(),
                );
            }
            next["activeOrderKey"] = command
                .order_key
                .as_deref()
                .ok_or("Missing order key")?
                .into();
            "thread.active-reordered"
        }
        "thread.auto-settle.set" => {
            let enabled = input["enabled"]
                .as_bool()
                .ok_or("Missing auto-settle value")?;
            if enabled != next["autoSettleDisabledAt"].is_null() {
                next["autoSettleDisabledAt"] = (!enabled).then(|| at.clone()).into();
                next["updatedAt"] = at.clone().into();
            }
            "thread.auto-settle-set"
        }
        "thread.tag.set" => {
            let tag = input["tag"]
                .as_str()
                .map(str::trim)
                .filter(|tag| {
                    (1..=64).contains(&tag.encode_utf16().count())
                        && !tag.chars().any(char::is_control)
                })
                .ok_or("Invalid thread tag")?;
            let tagged = input["tagged"].as_bool().ok_or("Missing tag state")?;
            let mut tags = next["tags"].as_array().cloned().unwrap_or_default();
            if !tagged {
                tags.retain(|existing| existing != tag);
            } else if !tags.iter().any(|existing| existing == tag) {
                tags.push(tag.into());
            }
            next["tags"] = tags.into();
            "thread.tags-updated"
        }
        "thread.runtime-mode.set" => {
            let mode = input["runtimeMode"]
                .as_str()
                .ok_or("Missing runtime mode")?;
            rank(mode)?;
            next["runtimeMode"] = mode.into();
            next["updatedAt"] = at.clone().into();
            "thread.runtime-mode-updated"
        }
        "thread.interaction-mode.set" => {
            let mode = input["interactionMode"]
                .as_str()
                .filter(|mode| matches!(*mode, "default" | "plan"))
                .ok_or("Unsupported interaction mode")?;
            next["interactionMode"] = mode.into();
            next["updatedAt"] = at.clone().into();
            "thread.interaction-mode-updated"
        }
        "thread.metadata.update" => {
            update_metadata(&tx, thread_id, &mut next, input)?;
            if input["regenerateTitle"] == true {
                let request = command.command_id.as_str();
                next["titleRegeneration"] = json!({"requestId":request,"startedAt":at});
                super::title::regeneration::queue(&tx, thread_id, request)?;
            }
            next["updatedAt"] = at.clone().into();
            "thread.metadata-updated"
        }
        _ => {
            let completed: Option<String> = tx
                .query_row(
                    "SELECT completed_at FROM orchestration_v2_projection_runs
                     WHERE thread_id=?1 ORDER BY ordinal DESC LIMIT 1",
                    [thread_id],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            let Some(completed) = completed else {
                return Err(
                    format!("Thread {thread_id} has no completed run to mark unread.").into(),
                );
            };
            let completed = DateTime::parse_from_rfc3339(&completed)?.with_timezone(&Utc);
            // Retire an expired wake before rewinding the visit.
            let expired = next["snoozedUntil"]
                .as_str()
                .and_then(|until| DateTime::parse_from_rfc3339(until).ok())
                .is_some_and(|until| until <= now_ms);
            if expired {
                next["lastSnoozeWakeAt"] = next["snoozedUntil"].take();
                next["snoozedAt"] = Value::Null;
            }
            next["lastVisitedAt"] = timestamp(completed - TimeDelta::milliseconds(1)).into();
            "thread.marked-unread"
        }
    };
    save_thread(&tx, thread_id, event, &next, &at)?;
    let mut changed = vec![thread_id.to_owned()];
    if matches!(event, "thread.archived" | "thread.unarchived") {
        // Side chats follow their parent. Unarchive restores only those this archive took.
        for side in side_chats(&tx, thread_id)? {
            let mut chat = read_thread(&tx, &side)?;
            let follows = if event == "thread.archived" {
                chat["archivedAt"].is_null() && !has_running_delegated_tasks(&tx, &side)?
            } else {
                matches!((chat["archivedAt"].as_str(), thread["archivedAt"].as_str()), (Some(side), Some(parent)) if side >= parent)
            };
            if !follows {
                continue;
            }
            if event == "thread.archived" {
                archive(&mut chat, &at);
                control::cancel_unstarted(&tx, &side, &at)?;
            } else {
                chat["archivedAt"] = Value::Null;
                chat["updatedAt"] = at.clone().into();
            }
            save_thread(&tx, &side, event, &chat, &at)?;
            changed.push(side);
        }
    }
    let result = control::commit(tx, thread_id, &key, input)?;
    for thread in changed {
        publish_projection(&thread);
    }
    Ok(result)
}

fn timestamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Node's `assertTargetWithinLimits`: a tool may not change a thread above the caller's modes.
/// A thread that does not exist is left for the handler to refuse.
pub(super) fn check_target_limits(
    db: &Connection,
    principal: &McpPrincipal,
    plan_caller: bool,
    thread_id: &str,
) -> std::result::Result<(), Refusal> {
    let failed = |error: Box<dyn std::error::Error + Send + Sync>| ("orchestration_error", error.to_string());
    let modes: Option<(String, String)> = db
        .query_row(
            "SELECT runtime_mode,interaction_mode FROM orchestration_v2_projection_threads
             WHERE thread_id=?1 AND deleted_at IS NULL",
            [thread_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|error| failed(error.into()))?;
    let Some((mode, interaction)) = modes else { return Ok(()) };
    let ceiling = &principal.runtime_mode_ceiling;
    let code = if rank(&mode).map_err(failed)? > rank(ceiling).map_err(failed)? {
        "runtime_mode_escalation_denied"
    } else if plan_caller && interaction != "plan" {
        "interaction_mode_escalation_denied"
    } else {
        return Ok(());
    };
    let limit = if plan_caller { "plan" } else { "default" };
    Err((code, format!("Thread \"{thread_id}\" runs in {mode}/{interaction}, above this caller's {ceiling}/{limit} limit. For linked calls, this limit is also capped by the link's approved access. This call does not create an approval request. Have the user act directly in the target thread through an authorized client.")))
}

pub(super) fn read_thread(tx: &Transaction, thread_id: &str) -> Result<Value> {
    let raw: String = tx
        .query_row(
            "SELECT thread.payload_json FROM orchestration_v2_projection_threads AS thread
             JOIN projection_projects AS project ON project.project_id=thread.project_id
             WHERE thread.thread_id=?1 AND thread.deleted_at IS NULL AND project.deleted_at IS NULL",
            [thread_id],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| format!("Thread {thread_id} was not found."))?;
    Ok(serde_json::from_str(&raw)?)
}

fn archive(thread: &mut Value, at: &str) {
    thread["archivedAt"] = at.into();
    thread["updatedAt"] = at.into();
    thread["titleRegeneration"] = Value::Null;
    thread["guestShare"] = Value::Null;
    if let Some(links) = thread.get_mut("pullRequests").and_then(Value::as_array_mut) {
        for link in links.iter_mut().filter_map(Value::as_object_mut) {
            if let Some(watch) = link.remove("watch") {
                link.insert("endedWatch".into(), watch);
            }
        }
    }
}

/// Records the event, then restores the `updatedAt` the command decided on: several of these
/// leave it unchanged, which `projection::event` alone would not.
pub(super) fn save_thread(
    tx: &Transaction,
    thread_id: &str,
    event: &str,
    thread: &Value,
    at: &str,
) -> Result<()> {
    projection::event(tx, thread_id, None, event, thread, at)?;
    tx.execute(
        "UPDATE orchestration_v2_projection_threads
         SET payload_json=?2,updated_at=coalesce(?3,updated_at),archived_at=?4,
             title=coalesce(?5,title),runtime_mode=coalesce(?6,runtime_mode),
             interaction_mode=coalesce(?7,interaction_mode)
         WHERE thread_id=?1",
        params![
            thread_id,
            thread.to_string(),
            thread["updatedAt"].as_str(),
            thread["archivedAt"].as_str(),
            thread["title"].as_str(),
            thread["runtimeMode"].as_str(),
            thread["interactionMode"].as_str()
        ],
    )?;
    Ok(())
}

/// Refuses the parts of `thread.metadata.update` that need work this server does not do yet, so
/// none is silently dropped.
fn check_metadata(input: &Value) -> Result<()> {
    if ["continuation", "limitRecovery", "linkedPullRequest"]
        .iter()
        .any(|field| input.get(field).is_some())
    {
        return Err("This thread update is not supported by the native server yet.".into());
    }
    let named = |value: &Value| value.as_str().is_some_and(|text| !text.trim().is_empty());
    if input.get("title").is_some_and(|title| !named(title))
        || ["branch", "worktreePath"].iter().any(|field| {
            input
                .get(field)
                .is_some_and(|value| !value.is_null() && !named(value))
        })
    {
        return Err("Invalid thread title, branch or worktree".into());
    }
    Ok(())
}

/// The rename and workspace parts of `thread.metadata.update`, with Node's preconditions.
fn update_metadata(
    tx: &Transaction,
    thread_id: &str,
    next: &mut Value,
    input: &Value,
) -> Result<()> {
    for (expected, field, name) in [
        ("expectedWorktreePath", "worktreePath", "worktree"),
        ("expectedBranch", "branch", "branch"),
    ] {
        if input
            .get(expected)
            .is_some_and(|value| *value != next[field])
        {
            return Err(format!(
                "Thread {thread_id} {name} changed before the metadata update could be applied."
            )
            .into());
        }
    }
    let exists = |sql: &str| tx.query_row(sql, [thread_id], |row| row.get::<_, bool>(0));
    if input["expectedEmpty"] == true
        && exists(
            "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_messages WHERE thread_id=?1)
                 OR EXISTS(SELECT 1 FROM orchestration_v2_projection_runs WHERE thread_id=?1)",
        )?
    {
        return Err(format!("Thread {thread_id} is no longer empty.").into());
    }
    // A compare-and-set move ends its own caller's turn on purpose; any other waits for it.
    if input
        .get("worktreePath")
        .is_some_and(|path| path.as_str().map(str::trim) != next["worktreePath"].as_str())
        && input.get("expectedWorktreePath").is_none()
        && exists(
            "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runs
             WHERE thread_id=?1 AND status IN ('starting','running'))",
        )?
    {
        return Err(format!(
            "Thread {thread_id} has an active turn. Stop the current turn to switch worktrees."
        )
        .into());
    }
    if let Some(title) = input["title"].as_str() {
        next["title"] = title.trim().into();
        next["titleRenamed"] = true.into();
        next["titleRegeneration"] = Value::Null;
    }
    if input["regenerateTitle"] == false {
        next["titleRegeneration"] = Value::Null;
    }
    for field in ["branch", "worktreePath"] {
        if let Some(value) = input.get(field) {
            next[field] = value.as_str().map(str::trim).into();
        }
    }
    Ok(())
}

/// Whether a run or a request of the thread is still open, as Node's `threadHasUnfinishedWork`.
pub(crate) fn unfinished_work(db: &Connection, thread_id: &str) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runs WHERE thread_id=?1
                AND status NOT IN ('completed','failed','cancelled','interrupted','rolled_back'))
             OR EXISTS(SELECT 1 FROM orchestration_v2_projection_runtime_requests
                WHERE thread_id=?1 AND status='pending')",
        [thread_id],
        |row| row.get(0),
    )
}

/// Node's `thread.project.adopt-folder` for each `(id, title)`, with the threads' scheduled
/// tasks. One transaction, so a failure moves nothing.
pub(crate) fn adopt_folder(
    dir: &Path,
    threads: &[(String, String)],
    project_id: &str,
) -> std::result::Result<(), String> {
    let run = || -> Result<()> {
        let mut db = open(dir)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let at = timestamp(Utc::now());
        for (thread_id, title) in threads {
            if unfinished_work(&tx, thread_id)? {
                return Err(format!("\"{title}\" is still working. Finish or stop it first.").into());
            }
            tx.execute(
                "UPDATE scheduled_tasks SET project_id=?1 WHERE project_id<>?1 AND thread_id=?2",
                [project_id, thread_id],
            )?;
            let mut thread = read_thread(&tx, thread_id)?;
            // The thread lands in the project root, which is the folder it already works in.
            thread["projectId"] = project_id.into();
            thread["worktreePath"] = Value::Null;
            thread["updatedAt"] = at.clone().into();
            save_thread(&tx, thread_id, "thread.metadata-updated", &thread, &at)?;
            tx.execute(
                "UPDATE orchestration_v2_projection_threads SET project_id=?1 WHERE thread_id=?2",
                [project_id, thread_id],
            )?;
        }
        tx.commit()?;
        for (thread_id, _) in threads {
            publish_projection(thread_id);
        }
        Ok(())
    };
    run().map_err(|error| error.to_string())
}

fn has_running_delegated_tasks(tx: &Transaction, thread_id: &str) -> Result<bool> {
    Ok(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_subagents
         WHERE thread_id=?1 AND origin='app_owned' AND child_thread_id IS NOT NULL
           AND status IN ('pending','running','waiting'))",
        [thread_id],
        |row| row.get(0),
    )?)
}

fn side_chats(tx: &Transaction, thread_id: &str) -> Result<Vec<String>> {
    let mut statement = tx.prepare(
        "SELECT thread_id FROM orchestration_v2_projection_threads
         WHERE deleted_at IS NULL AND json_extract(payload_json,'$.lineage.parentThreadId')=?1
           AND json_extract(payload_json,'$.lineage.sideChat')=1",
    )?;
    let ids = statement
        .query_map([thread_id], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(ids)
}

fn check_snoozable(tx: &Transaction, thread_id: &str) -> Result<()> {
    if tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runtime_requests
         WHERE thread_id=?1 AND status='pending' AND json_extract(payload_json,'$.kind') IS NOT 'user_input')",
        [thread_id],
        |row| row.get::<_, bool>(0),
    )? {
        return Err(format!("Thread {thread_id} has a pending approval and cannot be snoozed.").into());
    }
    // Automatic messages may wait behind a snooze; the user's own may not.
    // shortcut: Node also allows messages held behind a provider usage limit.
    if tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runs r
         JOIN orchestration_v2_projection_messages m
           ON m.thread_id=r.thread_id AND m.message_id=json_extract(r.payload_json,'$.userMessageId')
         WHERE r.thread_id=?1 AND r.status='queued'
           AND json_extract(m.payload_json,'$.notification') IS NULL
           AND json_extract(m.payload_json,'$.delegatedCompletion') IS NULL
           AND json_extract(m.payload_json,'$.scheduledTaskId') IS NULL)",
        [thread_id],
        |row| row.get::<_, bool>(0),
    )? {
        return Err(format!("Thread {thread_id} has a queued run and cannot be snoozed.").into());
    }
    Ok(())
}

/// A key above every pinned thread, as `@t3tools/shared/pinOrderKey` makes one. `None` when
/// the smallest existing key is corrupt; the pin then lands without a key.
fn top_of_pinned_run(db: &Connection) -> Option<String> {
    let first: Option<String> = db
        .query_row(
            "SELECT min(json_extract(payload_json,'$.pinOrderKey'))
             FROM orchestration_v2_projection_threads
             WHERE deleted_at IS NULL AND archived_at IS NULL
               AND json_extract(payload_json,'$.pinnedAt') IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .ok()?;
    key_before(first.as_deref())
}

fn key_before(first: Option<&str>) -> Option<String> {
    let Some(first) = first else {
        return Some(midpoint_below(""));
    };
    // A leading "0" marks the tier that sorts before every plain key.
    let (tier, key) = match first.strip_prefix('0') {
        Some(rest) => ("0", rest),
        None => ("", first),
    };
    let valid =
        !key.is_empty() && key.bytes().all(|byte| byte.is_ascii_lowercase()) && !key.ends_with('a');
    valid.then(|| format!("{tier}{}", midpoint_below(key)))
}

/// The midpoint between the open lower bound and `key`; an empty `key` is the open upper bound.
fn midpoint_below(key: &str) -> String {
    if key.is_empty() {
        return "n".into();
    }
    let zeros = key.len() - key.trim_start_matches('a').len();
    if zeros > 0 {
        return format!("{}{}", &key[..zeros], midpoint_below(&key[zeros..]));
    }
    let digit = key.as_bytes()[0] - b'a';
    if digit > 1 {
        char::from(b'a' + digit.div_ceil(2)).to_string()
    } else if key.len() > 1 {
        key[..1].to_owned()
    } else {
        format!("a{}", midpoint_below(""))
    }
}

/// A refusal with the code Node's tool reports.
pub(crate) type Refusal = (&'static str, String);

/// `t3_thread_organize`. `on_settled` closes the thread's idle terminals.
pub(crate) fn mcp_call(
    dir: &Path,
    args: &Value,
    principal: &McpPrincipal,
    plan_caller: bool,
    on_settled: impl FnOnce(&str) + Send + 'static,
) -> std::result::Result<Value, Refusal> {
    // Input Node's schema refuses before its handler runs; MCP reports it as invalid parameters.
    let malformed = |message: String| ("invalid_params", message);
    let failed = |error: Box<dyn std::error::Error + Send + Sync>| {
        ("orchestration_error", error.to_string())
    };
    let object = args
        .as_object()
        .ok_or_else(|| malformed("Expected a tool argument object".into()))?;
    if let Some(unknown) = object.keys().find(|key| {
        !matches!(
            key.as_str(),
            "environmentId" | "threadId" | "action" | "snoozedUntil"
        )
    }) {
        return Err(malformed(format!("Unknown argument \"{unknown}\"")));
    }
    let action = args["action"].as_str().unwrap_or_default();
    let kind = match action {
        "pin" => "thread.pin",
        "unpin" => "thread.unpin",
        "snooze" => "thread.snooze",
        "unsnooze" => "thread.unsnooze",
        "settle" => "thread.settle",
        "unsettle" => "thread.unsettle",
        "archive" => "thread.archive",
        "unarchive" => "thread.unarchive",
        "mark_unread" => "thread.mark-unread",
        _ => return Err(malformed("Unknown action".into())),
    };
    let caller = principal.thread_id.as_deref();
    let thread_id = match args.get("threadId").filter(|value| !value.is_null()) {
        Some(value) => value
            .as_str()
            .filter(|id| valid_browser_id(id))
            .ok_or_else(|| malformed("Invalid threadId".into()))?,
        None => caller.ok_or_else(|| {
            (
                "target_required",
                "Pass threadId: this MCP client is not running inside a T3 thread.".to_owned(),
            )
        })?,
    };
    let db = open(dir).map_err(failed)?;
    let (mode, interaction): (String, String) = db
        .query_row(
            "SELECT runtime_mode,interaction_mode FROM orchestration_v2_projection_threads
             WHERE thread_id=?1 AND deleted_at IS NULL",
            [thread_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|error| failed(error.into()))?
        .ok_or_else(|| ("thread_not_found", "The thread was not found.".to_owned()))?;
    if caller != Some(thread_id) {
        if rank(&mode).map_err(failed)? > rank(&principal.runtime_mode_ceiling).map_err(failed)? {
            return Err((
                "runtime_mode_escalation_denied",
                "Thread mode exceeds the credential ceiling".into(),
            ));
        }
        if plan_caller && interaction != "plan" {
            return Err((
                "interaction_mode_escalation_denied",
                "A plan-mode caller cannot change this thread.".into(),
            ));
        }
    }
    if action == "snooze" && args["snoozedUntil"].as_str().is_none() {
        return Err(("invalid_request", "snooze requires snoozedUntil.".into()));
    }
    let command_id = format!("mcp:{}", id());
    let mut command = json!({"type":kind,"commandId":command_id,"threadId":thread_id});
    match action {
        "snooze" => command["snoozedUntil"] = args["snoozedUntil"].clone(),
        "unsnooze" | "unsettle" => command["reason"] = "user".into(),
        "pin" => {
            if let Some(order) = top_of_pinned_run(&db) {
                command["orderKey"] = order.into();
            }
        }
        _ => {}
    }
    if action == "settle" && caller == Some(thread_id) {
        let active: Option<String> = db
            .query_row(
                "SELECT run_id FROM orchestration_v2_projection_runs
                 WHERE thread_id=?1 AND status IN ('preparing','starting','running','waiting')
                 ORDER BY ordinal DESC LIMIT 1",
                [thread_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| failed(error.into()))?;
        if let Some(run) = active {
            let (dir, thread) = (dir.to_owned(), thread_id.to_owned());
            let requested = timestamp(DateTime::<Utc>::from(std::time::SystemTime::now()));
            // fire-and-forget: Node also forgets a pending settle when the server stops.
            thread::spawn(move || settle_after_run(&dir, &thread, &run, &requested, on_settled));
            return Ok(json!({"settlesWhenTurnEnds":true}));
        }
    }
    drop(db);
    let result = if matches!(action, "settle" | "unsettle") {
        settlement::dispatch(dir, &command, || true, on_settled)
    } else {
        dispatch(dir, &command, || true)
    }
    .map_err(failed)?;
    Ok(json!({"sequence":result["sequence"]}))
}

/// Settles once the turn completes. A failed turn, or a message sent or steered in since the
/// request, leaves the thread active.
fn settle_after_run(
    dir: &Path,
    thread_id: &str,
    run_id: &str,
    requested: &str,
    on_settled: impl FnOnce(&str),
) {
    let deadline = std::time::Instant::now() + SETTLE_AFTER_RUN_WAIT;
    let check = || -> Result<Option<bool>> {
        let db = open(dir)?;
        let status: String = db.query_row(
            "SELECT status FROM orchestration_v2_projection_runs WHERE run_id=?1",
            [run_id],
            |row| row.get(0),
        )?;
        if matches!(
            status.as_str(),
            "queued" | "preparing" | "starting" | "running" | "waiting"
        ) {
            return Ok(None);
        }
        if status != "completed" {
            return Ok(Some(false));
        }
        // A user's message, queued after this run or steered into it, supersedes the request.
        let superseded: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_messages m
             WHERE m.thread_id=?1 AND m.role='user' AND m.created_at>=?3 AND m.run_id IS NOT NULL
               AND json_extract(m.payload_json,'$.notification') IS NULL
               AND json_extract(m.payload_json,'$.delegatedCompletion') IS NULL
               AND (m.run_id<>?2 OR EXISTS(SELECT 1 FROM orchestration_v2_projection_turn_items i
                    WHERE i.thread_id=?1 AND json_extract(i.payload_json,'$.messageId')=m.message_id
                      AND json_extract(i.payload_json,'$.inputIntent') IN ('steer','promoted_queued_to_steer'))))",
            params![thread_id, run_id, requested],
            |row| row.get(0),
        )?;
        Ok(Some(!superseded))
    };
    loop {
        match check() {
            Ok(Some(false)) | Err(_) => return,
            Ok(Some(true)) => break,
            Ok(None) if std::time::Instant::now() >= deadline => return,
            Ok(None) => thread::sleep(Duration::from_millis(500)),
        }
    }
    let command = json!({"type":"thread.settle","commandId":format!("server:settle-after-run:{run_id}"),"threadId":thread_id});
    // Refused while other work remains; that work keeps the thread active.
    let _ = settlement::dispatch(dir, &command, || true, on_settled);
}

#[cfg(test)]
mod tests {
    use super::key_before;

    #[test]
    fn keys_sort_before_the_first_pin_as_the_shared_helper_makes_them() {
        // Expected values come from `topOfPinnedRunOrderKey` in packages/shared.
        for (first, expected) in [
            (None, "n"),
            (Some("n"), "h"),
            (Some("b"), "an"),
            (Some("c"), "b"),
            (Some("an"), "ah"),
            (Some("ab"), "aan"),
            (Some("bn"), "b"),
            (Some("0n"), "0h"),
        ] {
            assert_eq!(
                key_before(first).as_deref(),
                Some(expected),
                "before {first:?}"
            );
        }
        assert_eq!(key_before(Some("N")), None);
        assert_eq!(key_before(Some("a")), None);
    }
}
