//! Node's `t3_thread_import` and `ThreadImportService`: a thread that continues a conversation
//! handed off over a link. Its history is run-less and marked imported, so the first run gets it
//! as context. Ids derive from the source and handoff, so a retry returns the same thread.
use super::create_threads::{agent_mode_pick, runtime_mode, snapshot};
use super::thread_handoff::arrival::{self, Arrival, Bundle};
use super::*;
use sha2::{Digest, Sha256};

type Failure = (&'static str, String);
type Outcome<T> = std::result::Result<T, Failure>;

fn invalid(message: impl Into<String>) -> Failure {
    ("invalid_request", message.into())
}

fn broken(error: impl std::fmt::Display) -> Failure {
    ("orchestration_error", error.to_string())
}

/// Node's `threadHandoff.adopt`: a user here makes a moved thread an ordinary one, which
/// lifts the fence its link put on it. `None` is an input Node's schema would refuse.
pub(crate) fn adopt(dir: &Path, payload: &Value) -> Option<std::result::Result<Value, Value>> {
    let id = payload["threadId"].as_str()?.trim();
    if id.is_empty() {
        return None;
    }
    let error = |reason: &str, message: String| {
        json!({"_tag":"ThreadHandoffError","reason":reason,"message":message})
    };
    let run = || -> std::result::Result<Value, Value> {
        let failed = |e: Box<dyn std::error::Error + Send + Sync>| {
            eprintln!("Adopting a moved thread failed: {e}");
            error("refused", format!(
                "Failed to dispatch orchestration command thread.link-origin.adopt (command:handoff:{id}:adopt)."
            ))
        };
        let mut db = open(dir).map_err(|e| failed(e.into()))?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| failed(e.into()))?;
        // Not `read_thread`: a deleted thread is refused, not missing.
        let raw: Option<String> = tx
            .query_row(
                "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?1",
                [id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| failed(e.into()))?;
        let Some(raw) = raw else {
            return Err(error("not_found", "The thread was not found.".into()));
        };
        let mut thread: Value = serde_json::from_str(&raw).map_err(|e| failed(e.into()))?;
        if !id.starts_with("thread:import:") || !thread["linkOrigin"].is_object() {
            return Err(error(
                "refused",
                "This thread was not moved here from a linked environment.".into(),
            ));
        }
        if !thread["deletedAt"].is_null() {
            return Err(failed("the thread is deleted".into()));
        }
        if thread["linkOrigin"]["adopted"] != true {
            let at = now();
            thread["linkOrigin"]["adopted"] = true.into();
            thread["updatedAt"] = at.clone().into();
            super::organize::save_thread(&tx, id, "thread.metadata-updated", &thread, &at)
                .map_err(failed)?;
            tx.commit().map_err(|e| failed(e.into()))?;
            publish_projection(id);
        }
        Ok(json!({}))
    };
    Some(run())
}

/// Node's `threadHandoff.cancel`: declines a move request card, or drops a move still waiting
/// for its turn to end. This server raises neither yet; both can arrive in a database Node wrote.
pub(crate) fn cancel_move(dir: &Path, payload: &Value) -> Option<std::result::Result<Value, Value>> {
    let id = payload["threadId"].as_str()?.trim();
    let card_id = match payload.get("turnItemId") {
        None => None,
        Some(value) => Some(value.as_str()?.trim()).filter(|card| !card.is_empty()),
    };
    if id.is_empty() || (payload.get("turnItemId").is_some() && card_id.is_none()) {
        return None;
    }
    let error = |reason: &str, message: &str| {
        json!({"_tag":"ThreadHandoffError","reason":reason,"message":message})
    };
    let run = || -> std::result::Result<Value, Value> {
        let failed = |e: Box<dyn std::error::Error + Send + Sync>| {
            eprintln!("Cancelling a thread move failed: {e}");
            error("refused", "The move could not be cancelled.")
        };
        let mut db = open(dir).map_err(|e| failed(e.into()))?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| failed(e.into()))?;
        let raw: Option<String> = tx
            .query_row(
                "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?1",
                [id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| failed(e.into()))?;
        let Some(raw) = raw else {
            return Err(error("not_found", "The thread was not found."));
        };
        let at = now();
        if let Some(card_id) = card_id {
            let card: Option<(String, String)> = tx
                .query_row(
                    "SELECT payload_json,run_id FROM orchestration_v2_projection_turn_items
                     WHERE turn_item_id=?1 AND thread_id=?2 AND type='handoff_request'
                       AND run_id IS NOT NULL AND node_id IS NOT NULL",
                    params![card_id, id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(|e| failed(e.into()))?;
            let answered = || error("refused", "This request to move the thread was already answered.");
            let (card, run_id) = card.ok_or_else(answered)?;
            let mut card: Value = serde_json::from_str(&card).map_err(|e| failed(e.into()))?;
            if card["handoffStatus"] != "pending" {
                return Err(answered());
            }
            card["handoffStatus"] = "declined".into();
            card["status"] = "cancelled".into();
            card["completedAt"] = at.clone().into();
            card["updatedAt"] = at.clone().into();
            tx.execute(
                "UPDATE orchestration_v2_projection_turn_items
                 SET status='cancelled',updated_at=?2,payload_json=?3 WHERE turn_item_id=?1",
                params![card_id, at, card.to_string()],
            )
            .map_err(|e| failed(e.into()))?;
            projection::event(&tx, id, Some(&run_id), "turn-item.updated", &card, &at)
                .map_err(failed)?;
        } else {
            let mut thread: Value = serde_json::from_str(&raw).map_err(|e| failed(e.into()))?;
            if thread["handoff"]["state"] != "pending" {
                return Err(error("refused", "This thread has no move to cancel."));
            }
            if !thread["deletedAt"].is_null() {
                return Err(failed("the thread is deleted".into()));
            }
            if let Some(fields) = thread.as_object_mut() {
                fields.remove("handoff");
            }
            thread["updatedAt"] = at.clone().into();
            super::organize::save_thread(&tx, id, "thread.metadata-updated", &thread, &at)
                .map_err(failed)?;
        }
        tx.commit().map_err(|e| failed(e.into()))?;
        publish_projection(id);
        Ok(Value::Null)
    };
    Some(run())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adopting_unfences_only_a_thread_that_was_moved_here() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        crate::migrations::startup::standalone(&dir.join("statev2.sqlite"), |_| Ok(())).unwrap();
        let mut db = open(dir).unwrap();
        let at = now();
        let selection = json!({"instanceId":"codex","model":"gpt-5"});
        let tx = db.transaction().unwrap();
        for id in ["thread:import:a", "local"] {
            projection::create_thread(&tx, id, "project", "Thread", &selection, "codex",
                "approval-required", "default", "web", None, None, None, None, &at).unwrap();
            tx.execute("UPDATE orchestration_v2_projection_threads SET payload_json=json_set(payload_json,'$.linkOrigin',
                json('{\"sessionId\":\"s\",\"label\":\"Laptop\",\"access\":\"approval-required\"}')) WHERE thread_id=?1", [id]).unwrap();
        }
        tx.commit().unwrap();
        let ask = |id: &str| adopt(dir, &json!({"threadId":id})).unwrap();
        assert_eq!(ask("missing").unwrap_err()["reason"], "not_found");
        assert_eq!(
            ask("local").unwrap_err()["message"],
            "This thread was not moved here from a linked environment."
        );
        assert_eq!(ask("thread:import:a").unwrap(), json!({}));
        // A second answer changes nothing.
        assert_eq!(ask("thread:import:a").unwrap(), json!({}));
        let (adopted, events): (bool, i64) = db.query_row(
            "SELECT json_extract(payload_json,'$.linkOrigin.adopted'),
                (SELECT count(*) FROM orchestration_events WHERE event_type='thread.metadata-updated')
             FROM orchestration_v2_projection_threads WHERE thread_id='thread:import:a'",
            [], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
        assert_eq!((adopted, events), (true, 1));
        assert!(adopt(dir, &json!({})).is_none());
    }
}

struct Message<'a> {
    user: bool,
    text: &'a str,
    at: String,
}

struct Import<'a> {
    environment: &'a str,
    thread: &'a str,
    handoff: &'a str,
    project: &'a str,
    title: &'a str,
    selection: &'a Value,
    runtime: Option<&'a str>,
    interaction: Option<&'a str>,
    worktree: Option<&'a str>,
    branch: Option<&'a str>,
    messages: Vec<Message<'a>>,
    prompt: Option<&'a str>,
    bundle: Option<Bundle<'a>>,
}

/// A trimmed, non-empty string bounded in UTF-16 units, as Node's schemas are.
fn required<'a>(value: &'a Value, field: &str, max: usize) -> Outcome<&'a str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty() && text.encode_utf16().count() <= max)
        .ok_or_else(|| invalid(format!("Invalid {field}")))
}

fn optional<'a>(value: &'a Value, field: &str, max: usize) -> Outcome<Option<&'a str>> {
    if value.is_null() {
        return Ok(None);
    }
    required(value, field, max).map(Some)
}

fn only(value: &Value, allowed: &[&str], what: &str) -> Outcome<()> {
    let object = value
        .as_object()
        .ok_or_else(|| invalid(format!("Expected {what} to be an object")))?;
    match object.keys().find(|key| !allowed.contains(&key.as_str())) {
        Some(unknown) => Err(invalid(format!("Unknown argument \"{unknown}\""))),
        None => Ok(()),
    }
}

fn bundle(value: &Value) -> Outcome<Option<Bundle<'_>>> {
    if value.is_null() {
        return Ok(None);
    }
    only(value, &["attachmentId", "branch", "tip", "snapshot"], "bundle")?;
    let branch = match value.get("branch") {
        Some(Value::Null) => None,
        // Node's `GitRefName` trims ASCII whitespace only.
        Some(Value::String(name)) => Some(name.trim_matches(|c: char| c.is_ascii_whitespace()))
            .filter(|name| !name.is_empty()),
        _ => return Err(invalid("Invalid bundle.branch")),
    };
    if value["branch"].is_string() && branch.is_none() {
        return Err(invalid("Invalid bundle.branch"));
    }
    Ok(Some(Bundle {
        attachment: required(&value["attachmentId"], "bundle.attachmentId", 256)?,
        branch,
        tip: required(&value["tip"], "bundle.tip", 64)?,
        snapshot: required(&value["snapshot"], "bundle.snapshot", 64)?,
    }))
}

fn parse(args: &Value) -> Outcome<Import<'_>> {
    only(
        args,
        &[
            "source",
            "projectId",
            "title",
            "modelSelection",
            "runtimeMode",
            "interactionMode",
            "worktreePath",
            "branch",
            "bundle",
            "messages",
            "continuationPrompt",
        ],
        "the arguments",
    )?;
    let source = &args["source"];
    only(
        source,
        &["environmentId", "threadId", "handoffId"],
        "source",
    )?;
    let selection = &args["modelSelection"];
    required(&selection["instanceId"], "modelSelection.instanceId", 256)?;
    required(&selection["model"], "modelSelection.model", 256)?;
    let messages = args["messages"]
        .as_array()
        .filter(|messages| messages.len() <= 2000)
        .ok_or_else(|| invalid("messages takes at most 2000 entries"))?
        .iter()
        .map(|message| {
            only(message, &["role", "text", "createdAt"], "a message")?;
            let user = match message["role"].as_str() {
                Some("user") => true,
                Some("assistant") => false,
                _ => return Err(invalid("A message role is user or assistant")),
            };
            let text = message["text"]
                .as_str()
                .filter(|text| text.encode_utf16().count() <= 200_000)
                .ok_or_else(|| invalid("Invalid message text"))?;
            let at = message["createdAt"]
                .as_str()
                .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
                .ok_or_else(|| invalid("Every message needs a createdAt that is a date."))?
                .with_timezone(&chrono::Utc)
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            Ok(Message { user, text, at })
        })
        .collect::<Outcome<Vec<_>>>()?;
    Ok(Import {
        environment: required(&source["environmentId"], "source.environmentId", 256)?,
        thread: required(&source["threadId"], "source.threadId", 512)?,
        handoff: required(&source["handoffId"], "source.handoffId", 128)?,
        project: required(&args["projectId"], "projectId", 512)?,
        title: required(&args["title"], "title", 512)?,
        selection,
        runtime: optional(&args["runtimeMode"], "runtimeMode", 64)?,
        interaction: optional(&args["interactionMode"], "interactionMode", 64)?,
        worktree: optional(&args["worktreePath"], "worktreePath", 4096)?,
        branch: optional(&args["branch"], "branch", 512)?,
        messages,
        prompt: optional(&args["continuationPrompt"], "continuationPrompt", 120_000)?,
        bundle: bundle(&args["bundle"])?,
    })
}

/// Node's `HandoffImport.applyBundle`: the uploaded git work in a new worktree of the project.
/// The upload is spent either way.
fn arrive(dir: &Path, root: &str, handoff: &str, bundle: &Bundle) -> Outcome<Arrival> {
    use crate::serve::attachments::{delete_pending, pending_upload_file};
    let file = pending_upload_file(dir, bundle.attachment)
        .ok_or_else(|| {
            invalid("The bundle must be a pending upload from t3_attachment_prepare_upload.")
        })?
        .ok_or_else(|| invalid("The bundle upload was not found. Upload it again."))?;
    let settings = super::settings(dir).unwrap_or_default();
    let parent = super::launch_worktree::worktrees_directory(dir, &settings).map_err(|_| {
        invalid("This environment's worktree location is not usable. Fix it in Settings → Storage.")
    })?;
    let applied = arrival::apply(Path::new(root), &parent, handoff, &file, bundle);
    delete_pending(dir, bundle.attachment);
    applied.map_err(invalid)
}

/// The registered worktree of `root` that `requested` names.
fn project_worktree(root: &str, requested: &str) -> Outcome<String> {
    let real = |path: &str| fs::canonicalize(path).unwrap_or_else(|_| path.into());
    let wanted = real(requested);
    checkpoint::git(Path::new(root))
        .args(["worktree", "list", "--porcelain", "-z"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| {
            String::from_utf8_lossy(&output.stdout)
                .split('\0')
                .filter_map(|line| line.strip_prefix("worktree "))
                .find(|path| real(path) == wanted)
                .map(str::to_owned)
        })
        .ok_or_else(|| {
            invalid("worktreePath must be one of the project's git worktrees. t3_worktree_list shows them.")
        })
}

fn record(db: &Connection, thread: &str) -> Result<Option<Value>> {
    db.query_row(
        "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?1",
        [thread],
        |row| row.get::<_, String>(0),
    )
    .optional()?
    .map(|raw| Ok(serde_json::from_str(&raw)?))
    .transpose()
}

/// Node's `importedMessageEvents` for one message.
fn history(tx: &Transaction, thread: &str, index: usize, message: &Message) -> Result<()> {
    let ordinal = i64::try_from(index + 1)?;
    let mid = format!("{thread}:{index:06}");
    let item = format!("thread-import:v1:turn-item:{thread}:{index:06}");
    let (role, kind, created_by) = if message.user {
        ("user", "user_message", "user")
    } else {
        ("assistant", "assistant_message", "agent")
    };
    let at = message.at.as_str();
    let record = json!({"createdBy":created_by,"creationSource":"server","id":mid,"threadId":thread,
        "runId":null,"nodeId":null,"role":role,"text":message.text,"attachments":[],
        "streaming":false,"createdAt":at,"updatedAt":at});
    tx.execute(
        "INSERT INTO orchestration_v2_projection_messages(message_id,thread_id,role,streaming,created_at,updated_at,payload_json,search_text)
         VALUES (?1,?2,?3,0,?4,?4,?5,?6)",
        params![mid, thread, role, at, record.to_string(), message.text],
    )?;
    projection::event(tx, thread, None, "message.updated", &record, at)?;
    let mut turn_item = json!({"id":item,"threadId":thread,"runId":null,"nodeId":null,
        "providerThreadId":null,"providerTurnId":null,"nativeItemRef":null,"parentItemId":null,
        "ordinal":ordinal,"status":"completed","title":null,"startedAt":at,"completedAt":at,
        "updatedAt":at,"type":kind,"messageId":mid,"text":message.text});
    if message.user {
        turn_item["createdBy"] = "user".into();
        turn_item["creationSource"] = "server".into();
        turn_item["inputIntent"] = "turn_start".into();
        turn_item["attachments"] = json!([]);
    } else {
        turn_item["streaming"] = false.into();
    }
    tx.execute(
        "INSERT INTO orchestration_v2_turn_item_positions(thread_id,turn_item_id,ordinal)
         VALUES (?1,?2,?3)",
        params![thread, item, ordinal],
    )?;
    tx.execute(
        "INSERT INTO orchestration_v2_projection_turn_items(turn_item_id,thread_id,ordinal,type,status,updated_at,payload_json)
         VALUES (?1,?2,?3,?4,'completed',?5,?6)",
        params![item, thread, ordinal, kind, at, turn_item.to_string()],
    )?;
    projection::event(tx, thread, None, "turn-item.updated", &turn_item, at)
}

/// The run the continuation prompt started.
fn continuation_run(db: &Connection, message: &str) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT run_id FROM orchestration_v2_projection_messages WHERE message_id=?1",
            [message],
            |row| row.get(0),
        )
        .optional()?
        .flatten())
}

/// Sends the continuation prompt once; a retry finds the run it started.
fn start_continuation(
    db: &mut Connection,
    dir: &Path,
    thread: &str,
    prompt: &str,
    import: &Import,
    scopes: &[String],
    ceiling: &str,
) -> Result<Option<String>> {
    // Names where the thread came from; clients draw this message as the move's divider.
    let mid = format!("{thread}:continue");
    let sender =
        json!({"environmentId":import.environment,"threadId":import.thread,"title":import.title});
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(run) = continuation_run(&tx, &mid)? {
        return Ok(Some(run));
    }
    let send = json!({"threadId":thread,"message":prompt});
    let PreparedSubmission::New(plan) = prepare_submission(
        &tx,
        dir,
        "t3_thread_send",
        &send,
        scopes,
        ceiling,
        None,
        false,
    )?
    else {
        return Err("Unexpected replay".into());
    };
    let at = now();
    let rid = id();
    let status = if worker::is_load_gated() || plan.active {
        "queued"
    } else {
        "preparing"
    };
    tx.execute(
        "INSERT OR IGNORE INTO native_provider_threads(thread_id) VALUES (?1)",
        [thread],
    )?;
    projection::create_run(
        &tx,
        thread,
        &rid,
        &mid,
        &plan.selection,
        plan.provider,
        status,
        false,
        None,
        &at,
    )?;
    projection::message(
        &tx,
        thread,
        &rid,
        &mid,
        "user",
        "mcp",
        prompt,
        &[],
        None,
        None,
        Some(None),
        &at,
    )?;
    tx.execute(
        "UPDATE orchestration_v2_projection_messages SET payload_json=json_set(payload_json,'$.linkedSender',json(?2))
         WHERE message_id=?1",
        params![mid, sender.to_string()],
    )?;
    tx.execute(
        "UPDATE orchestration_v2_projection_turn_items SET payload_json=json_set(payload_json,'$.linkedSender',json(?2))
         WHERE turn_item_id=?1",
        params![format!("item:{mid}"), sender.to_string()],
    )?;
    tx.execute(
        "UPDATE orchestration_events SET payload_json=json_set(payload_json,'$.linkedSender',json(?2))
         WHERE aggregate_kind='thread' AND stream_id=?1
           AND event_type IN ('message.updated','turn-item.updated')
           AND (json_extract(payload_json,'$.id')=?3 OR json_extract(payload_json,'$.messageId')=?3)",
        params![thread, sender.to_string(), mid],
    )?;
    tx.execute(
        "INSERT INTO native_provider_jobs(run_id,thread_id,project_id,selection,mode,prompt,state)
         VALUES (?1,?2,?3,?4,?5,?6,'queued')",
        params![
            rid,
            thread,
            import.project,
            plan.selection.to_string(),
            plan.mode,
            context::provider_text(prompt, &[])
        ],
    )?;
    tx.commit()?;
    worker::notify();
    publish_projection(thread);
    Ok(Some(rid))
}

pub(crate) fn thread_import(dir: &Path, principal: &McpPrincipal, args: &Value) -> Outcome<Value> {
    let import = parse(args)?;
    if !crate::mcp_server::may_receive_move(principal) {
        return Err((
            "capability_denied",
            crate::mcp_server::READ_ONLY_ATTACHMENT.into(),
        ));
    }
    // What the caller may start bounds the modes, so they are resolved before anything else.
    let ceiling = principal.runtime_mode_ceiling.as_str();
    let requested = import.runtime.unwrap_or(ceiling);
    if super::rank(requested).map_err(|error| invalid(error.to_string()))?
        > super::rank(ceiling).map_err(broken)?
    {
        return Err((
            "runtime_mode_escalation_denied",
            format!("Child runtime mode {requested} is broader than parent mode {ceiling}."),
        ));
    }
    let interaction = match import.interaction {
        None => {
            if principal.plan_only {
                "plan"
            } else {
                "default"
            }
        }
        Some("default") if principal.plan_only => {
            return Err((
                "interaction_mode_escalation_denied",
                "Child interaction mode default is broader than parent mode plan.".into(),
            ));
        }
        Some(mode @ ("default" | "plan")) => mode,
        Some(_) => return Err(invalid("Invalid interactionMode")),
    };
    // The receiving half of a move, which only arrives over a link.
    if !principal.peer_link {
        return Err((
            "capability_denied",
            "Only a linked environment moving a thread here can import one.".into(),
        ));
    }
    let mut db = open(dir).map_err(broken)?;
    let root: String = db
        .query_row(
            "SELECT workspace_root FROM projection_projects WHERE project_id=?1 AND deleted_at IS NULL",
            [import.project],
            |row| row.get(0),
        )
        .optional()
        .map_err(broken)?
        .ok_or_else(|| invalid("The project was not found."))?;
    if import.bundle.is_some() && import.worktree.is_some() {
        return Err(invalid(
            "A bundle lands in a new worktree; omit worktreePath.",
        ));
    }
    let worktree = import
        .worktree
        .map(|requested| project_worktree(&root, requested))
        .transpose()?;
    let instance = import.selection["instanceId"].as_str().unwrap_or_default();
    let providers = snapshot(dir);
    let provider = providers
        .iter()
        .find(|provider| provider["instanceId"] == instance)
        .unwrap_or(&Value::Null);
    agent_mode_pick(provider, &import.selection["options"], requested)?;
    // A mode this provider does not offer steps down, so the thread shows what it runs in.
    let supported: Vec<String> = provider["supportedRuntimeModes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|mode| mode.as_str().map(str::to_owned))
        .collect();
    let mode = runtime_mode(requested, None, &supported, instance)?;

    let digest = Sha256::digest(
        format!(
            "{}\n{}\n{}",
            import.environment, import.thread, import.handoff
        )
        .as_bytes(),
    );
    let hex: String = digest
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let tid = format!("thread:import:{hex}");

    // One checkout at a time: two racing for a path would each see it free, and the loser's
    // forced cleanup would take the winner's.
    static LANDING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let landing = import.bundle.as_ref().map(|bundle| {
        let guard = LANDING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (guard, bundle)
    });
    // Git runs before the transaction, so a slow fetch holds no database lock.
    let workspace = match &landing {
        Some((_, bundle)) if record(&db, &tid).map_err(broken)?.is_none() => {
            Some(arrive(dir, &root, import.handoff, bundle)?)
        }
        _ => None,
    };

    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(broken)?;
    let origin = crate::mcp_server::link_origin::caller(&tx, principal).map_err(broken)?;
    let created = match record(&tx, &tid).map_err(broken)? {
        // A retry continues the thread only as the import that made it.
        Some(landed) => {
            let landed_project = landed["projectId"].as_str().unwrap_or_default();
            if landed_project != import.project {
                return Err(invalid(format!(
                    "This handoff was already imported into another project ({landed_project})."
                )));
            }
            if landed["linkOrigin"]["sessionId"].as_str()
                != origin
                    .as_ref()
                    .and_then(|origin| origin["sessionId"].as_str())
            {
                return Err(invalid(
                    "This handoff was already imported over another link.",
                ));
            }
            false
        }
        None => {
            let policy = ExecutionPolicy::read(dir).map_err(broken)?;
            policy.check_mode(&mode).map_err(broken)?;
            let driver = policy.driver(instance).map_err(broken)?.0.driver();
            let at = now();
            let (branch, worktree) = match &workspace {
                Some(made) => (made.branch.as_deref(), Some(made.worktree.as_str())),
                None => (import.branch, worktree.as_deref()),
            };
            let mut thread = json!({"createdBy":"agent","creationSource":"mcp","id":tid,
                "projectId":import.project,"title":import.title,"providerInstanceId":instance,
                "modelSelection":import.selection,"runtimeMode":mode,"interactionMode":interaction,
                "branch":branch,"worktreePath":worktree,"linkedPullRequest":null,
                "branchPullRequest":null,"activeProviderThreadId":null,"historyOrigin":"v1_import",
                "lineage":{"parentThreadId":null,"relationshipToParent":null,"rootThreadId":tid},
                "forkedFrom":null,"createdAt":at,"updatedAt":at,"archivedAt":null,
                "settledOverride":null,"settledAt":null,"unsettledAt":null,"snoozedUntil":null,
                "snoozedAt":null,"pinnedAt":null,"pinOrderKey":null,"activeOrderKey":null,
                "lastVisitedAt":null,"deletedAt":null});
            if let Some(origin) = &origin {
                thread["linkOrigin"] = origin.clone();
            }
            projection::insert_thread(&tx, &thread, driver, &at).map_err(broken)?;
            for (index, message) in import.messages.iter().enumerate() {
                history(&tx, &tid, index, message).map_err(broken)?;
            }
            true
        }
    };
    tx.commit().map_err(broken)?;
    // Only a thread this import created owns the checkout; otherwise dropping it takes it back.
    if let Some(workspace) = workspace.filter(|_| created) {
        workspace.keep();
    }
    drop(landing);
    publish_projection(&tid);
    // The move carries its own first message, whatever the link was narrowed to.
    let mut scopes = principal.scopes.clone();
    scopes.push("orchestration:operate".into());
    // The thread already exists. Confirm the import even if its first run could not start.
    let run = import.prompt.and_then(|prompt| {
        start_continuation(
            &mut db,
            dir,
            &tid,
            prompt,
            &import,
            &scopes,
            &mode,
        )
        .inspect_err(|error| eprintln!("thread-import continuation failed for {tid}: {error}"))
        .ok()
        .flatten()
    });
    Ok(json!({"threadId":tid,"projectId":import.project,"created":created,"runId":run}))
}
