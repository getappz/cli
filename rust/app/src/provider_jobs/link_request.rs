//! Node's `PeerLinkRequests`: the link card an agent asks for with `t3_environment_link`, and the
//! `peerLinks.answerRequest` that closes it. The pairing code goes straight to the link, never into
//! the card or the agent's wake.
use super::*;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use std::sync::Mutex;

pub(crate) type Failure = (&'static str, String);

/// The characters `encodeURIComponent` leaves as they are.
const COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');
const LINKS_OFF: &str =
    "Linked environments is off on this machine. Turn it on in Settings → Labs.";
const NO_RUN: &str =
    "Asking to link an environment requires an active run owned by this MCP provider session.";

/// Node's `answerLocks`: two answers racing on one card must not both link.
static ANSWERING: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Answering(String);
impl Answering {
    fn claim(card: &str) -> Option<Self> {
        let mut held = ANSWERING.lock().unwrap_or_else(|e| e.into_inner());
        if held.iter().any(|c| c == card) {
            return None;
        }
        held.push(card.to_owned());
        Some(Self(card.to_owned()))
    }
}
impl Drop for Answering {
    fn drop(&mut self) {
        ANSWERING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|c| *c != self.0);
    }
}
fn answering() -> Vec<String> {
    ANSWERING.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Turn item ids are global, so the key is scoped to the thread and the caller's MCP session.
fn card_id(thread: &str, namespace: &str, key: &str) -> String {
    let e = |s: &str| utf8_percent_encode(s, COMPONENT).to_string();
    format!(
        "turn-item:link-request:{}:{}:{}",
        e(thread),
        e(namespace),
        e(key)
    )
}

/// A `TrimmedNonEmptyString` field: trimmed, and refused when empty.
fn text(input: &Value, key: &str) -> std::result::Result<Option<String>, ()> {
    match input.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| Some(s.to_owned()))
            .ok_or(()),
    }
}

fn read_card(db: &Connection, thread: &str, card: &str) -> Result<Option<Value>> {
    // A deleted thread's cards went with it.
    let raw: Option<String> = db
        .query_row(
            "SELECT i.payload_json FROM orchestration_v2_projection_turn_items i
             JOIN orchestration_v2_projection_threads t ON t.thread_id=i.thread_id
             WHERE i.turn_item_id=?1 AND i.thread_id=?2 AND i.type='link_request' AND t.deleted_at IS NULL",
            [card, thread],
            |r| r.get(0),
        )
        .optional()?;
    Ok(raw.map(|raw| serde_json::from_str(&raw)).transpose()?)
}

fn linked(link: &Value) -> Value {
    json!({"linkStatus":"linked","linkedEnvironmentId":link["environmentId"],
        "linkedLabel":link["label"],"linkedAccess":link["access"]})
}

fn target(card: &Value) -> String {
    card["url"]
        .as_str()
        .or(card["environmentId"].as_str())
        .unwrap_or("a machine")
        .to_owned()
}

/// What a retry hears: the card's outcome, without anything the user typed.
fn result_of(card: &Value) -> Value {
    match card["linkStatus"].as_str() {
        Some("pending") => json!({"status":"pending","turnItemId":card["id"]}),
        Some("linked") => json!({"status":"linked","environmentId":card["linkedEnvironmentId"],
            "label":card["linkedLabel"].as_str().map_or_else(|| target(card), str::to_owned),
            "access":card["linkedAccess"]}),
        Some("failed") => json!({"status":"failed",
            "message":card["failure"].as_str().unwrap_or("The link could not be made.")}),
        _ => json!({"status":card["linkStatus"]}),
    }
}

/// The notification an answer sends the agent. It carries the outcome only, never the pairing code.
fn notice(card: &Value, outcome: &Value) -> (String, Value) {
    let target = target(card);
    let notification = |outcome: &str, summary: String| json!({"source":{"kind":"background_task"},"outcome":outcome,"summary":summary});
    match outcome["linkStatus"].as_str() {
        Some("linked") => {
            let label = outcome["linkedLabel"]
                .as_str()
                .map_or(target, str::to_owned);
            (
                format!(
                    "The user linked {label} with {} access. Pass environmentId {} to act there.",
                    outcome["linkedAccess"].as_str().unwrap_or_default(),
                    outcome["linkedEnvironmentId"].as_str().unwrap_or_default()
                ),
                notification("completed", format!("Linked {label}")),
            )
        }
        Some("failed") => (
            format!(
                "Linking {target} failed: {}. Call t3_environment_link again if the user still wants it.",
                outcome["failure"]
                    .as_str()
                    .unwrap_or("the other environment refused")
            ),
            notification("failed", format!("Could not link {target}")),
        ),
        _ => (
            format!("The user declined to link {target}."),
            notification("cancelled", format!("Declined to link {target}")),
        ),
    }
}

/// Node's `askedForLinkedMachine`: an older card this link answers.
fn asked_for(card: &Value, linked: &Value) -> bool {
    if card["requestedAccess"] != linked["requestedAccess"] {
        return false;
    }
    if card["environmentId"].is_string() {
        return card["environmentId"] == linked["linkedEnvironmentId"];
    }
    if card["url"].is_string() {
        return card["url"] == linked["url"];
    }
    let normalize = |v: &Value| v.as_str().unwrap_or_default().trim().to_lowercase();
    let hint = normalize(&card["hint"]);
    !hint.is_empty()
        && hint == normalize(&linked["hint"])
        && hint == normalize(&linked["linkedLabel"])
}

fn cancel(tx: &Transaction, thread: &str, mut item: Value, at: &str) -> Result<()> {
    item["status"] = "cancelled".into();
    item["linkStatus"] = "cancelled".into();
    item["completedAt"] = at.into();
    item["updatedAt"] = at.into();
    tx.execute(
        "UPDATE orchestration_v2_projection_turn_items SET status='cancelled',updated_at=?2,payload_json=?3
         WHERE turn_item_id=?1",
        params![item["id"].as_str(), at, item.to_string()],
    )?;
    projection::event(
        tx,
        thread,
        item["runId"].as_str(),
        "turn-item.updated",
        &item,
        at,
    )
}

/// Node's `closePendingLinkRequests`: stopping, settling or archiving a thread closes the cards
/// still waiting, and wakes nobody.
pub(super) fn close_pending(tx: &Transaction, thread: &str, at: &str) -> Result<()> {
    let waiting: Vec<String> = tx
        .prepare(
            "SELECT payload_json FROM orchestration_v2_projection_turn_items
             WHERE thread_id=?1 AND type='link_request' AND status='waiting'",
        )?
        .query_map([thread], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for raw in waiting {
        let item: Value = serde_json::from_str(&raw)?;
        if item["linkStatus"] == "pending" {
            cancel(tx, thread, item, at)?;
        }
    }
    Ok(())
}

/// Node's `link_request.record`: writes the card, ends older cards this link answers, and wakes
/// the agent. A card already answered, or a retry of a pending one, stays as it is.
fn record(
    tx: &Transaction,
    dir: &Path,
    ask: &Value,
    outcome: &Value,
    wake: bool,
    answering: &[String],
) -> Result<()> {
    let (Some(card), Some(thread), Some(run)) = (
        ask["id"].as_str(),
        ask["threadId"].as_str(),
        ask["runId"].as_str(),
    ) else {
        return Err("Invalid link request.".into());
    };
    let existing: Option<Value> = tx
        .query_row(
            "SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE turn_item_id=?1",
            [card],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .map(|raw| serde_json::from_str(&raw))
        .transpose()?;
    if let Some(item) = &existing {
        if item["type"] != "link_request" {
            return Err(format!("Turn item {card} is not a link request.").into());
        }
        if item["runId"] != ask["runId"] {
            return Err(format!("Link request {card} belongs to another run.").into());
        }
    }
    let pending = outcome["linkStatus"] == "pending";
    if existing
        .as_ref()
        .is_some_and(|item| item["linkStatus"] != "pending" || pending)
    {
        return Ok(());
    }
    let at = now();
    let mut item = ask.clone();
    for (key, value) in outcome.as_object().into_iter().flatten() {
        item[key] = value.clone();
    }
    match &existing {
        None => {
            let (raw, status): (String, String) = tx.query_row(
                "SELECT payload_json,status FROM orchestration_v2_projection_runs WHERE run_id=?1 AND thread_id=?2",
                [run, thread],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let payload: Value = serde_json::from_str(&raw)?;
            if payload["rootNodeId"] != ask["nodeId"] {
                return Err(format!("Node {} is not the root of run {run}.", ask["nodeId"]).into());
            }
            if !matches!(
                status.as_str(),
                "preparing" | "starting" | "running" | "waiting"
            ) {
                return Err(format!("Run {run} is not active.").into());
            }
            item["providerThreadId"] = payload["providerThreadId"].clone();
            item["providerTurnId"] = Value::Null;
            item["startedAt"] = at.clone().into();
            item["ordinal"] = tx
                .query_row(
                    "SELECT coalesce(max(ordinal),0)+1 FROM orchestration_v2_projection_turn_items WHERE thread_id=?1",
                    [thread],
                    |r| r.get::<_, i64>(0),
                )?
                .into();
        }
        Some(old) => {
            for key in [
                "nodeId",
                "providerThreadId",
                "providerTurnId",
                "ordinal",
                "startedAt",
            ] {
                item[key] = old[key].clone();
            }
        }
    }
    let status = match outcome["linkStatus"].as_str() {
        Some("pending") => "waiting",
        Some("linked") => "completed",
        Some("failed") => "failed",
        _ => "cancelled",
    };
    item["nativeItemRef"] = Value::Null;
    item["parentItemId"] = Value::Null;
    item["status"] = status.into();
    item["title"] = ask["url"].as_str().unwrap_or("Link an environment").into();
    item["completedAt"] = if pending {
        Value::Null
    } else {
        at.clone().into()
    };
    item["updatedAt"] = at.clone().into();
    item["type"] = "link_request".into();
    tx.execute(
        "INSERT INTO orchestration_v2_projection_turn_items
         (turn_item_id,thread_id,run_id,node_id,ordinal,type,status,updated_at,payload_json)
         VALUES (?1,?2,?3,?4,?5,'link_request',?6,?7,?8)
         ON CONFLICT(turn_item_id) DO UPDATE SET status=excluded.status,updated_at=excluded.updated_at,
           payload_json=excluded.payload_json",
        params![card, thread, run, item["nodeId"].as_str(), item["ordinal"].as_i64(), status, at, item.to_string()],
    )?;
    projection::event(tx, thread, Some(run), "turn-item.updated", &item, &at)?;
    let (raw, closed): (String, bool) = tx.query_row(
        "SELECT payload_json,archived_at IS NOT NULL OR deleted_at IS NOT NULL
         FROM orchestration_v2_projection_threads WHERE thread_id=?1",
        [thread],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if outcome["linkStatus"] == "linked" {
        let mut snoozed: Value = serde_json::from_str(&raw)?;
        if !snoozed["snoozedUntil"].is_null() {
            snoozed["snoozedUntil"] = Value::Null;
            snoozed["snoozedAt"] = Value::Null;
            snoozed["updatedAt"] = at.clone().into();
            organize::save_thread(tx, thread, "thread.unsnoozed", &snoozed, &at)?;
        }
        // The link answers older cards that asked for the same machine and access. A card still
        // being answered stays open for its own answer to end.
        let older: Vec<String> = tx
            .prepare(
                "SELECT payload_json FROM orchestration_v2_projection_turn_items
                 WHERE thread_id=?1 AND type='link_request' AND status='waiting' AND ordinal<?2",
            )?
            .query_map(params![thread, item["ordinal"].as_i64()], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for raw in older {
            let other: Value = serde_json::from_str(&raw)?;
            let id = other["id"].as_str().unwrap_or_default();
            if other["linkStatus"] == "pending"
                && !answering.iter().any(|a| a == id)
                && asked_for(&other, &item)
            {
                cancel(tx, thread, other, &at)?;
            }
        }
    }
    // The agent asked without waiting, so the answer reaches it as a notification. Never a
    // closed thread.
    if wake && !closed {
        let (text, notification) = notice(&item, outcome);
        let command = format!(
            "link-request:{card}:{}",
            outcome["linkStatus"].as_str().unwrap_or_default()
        );
        queue_wake(
            tx,
            dir,
            thread,
            &command,
            &format!("message:link-request:{card}"),
            &text,
            &notification,
        )?;
    }
    Ok(())
}

/// Queues `text` behind the thread's active run as a server notification, as Node's
/// `message.dispatch` with `queue_after_active` and a `notification` does.
fn queue_wake(
    tx: &Transaction,
    dir: &Path,
    thread: &str,
    command: &str,
    message: &str,
    text: &str,
    notification: &Value,
) -> Result<()> {
    let args = json!({"threadId":thread,"message":text,"mode":"queue"});
    let agent = AgentSend {
        ceiling: "full-access",
        sender: None,
        existing: &[],
    };
    let browser = BrowserIds {
        thread: None,
        message: Some(message),
        attachments: &[],
        model_selection: None,
        source: "server",
        command_id: command,
        input: &args,
        title_seed: None,
        worktree: None,
        scheduled: None,
        workflow_origin: None,
        agent: Some(&agent),
    };
    let mut claimed = ClaimedAttachments::default();
    let scopes = ["orchestration:operate".to_owned()];
    submit_tx(
        tx,
        dir,
        "t3_thread_send",
        &args,
        &scopes,
        "full-access",
        Some(&browser),
        &mut claimed,
        None,
        None,
        &|| true,
    )?;
    let raw: String = tx.query_row(
        "SELECT payload_json FROM orchestration_v2_projection_messages WHERE message_id=?1",
        [message],
        |r| r.get(0),
    )?;
    let mut payload: Value = serde_json::from_str(&raw)?;
    if payload.get("notification").is_some() {
        return Ok(());
    }
    payload["notification"] = notification.clone();
    tx.execute(
        "UPDATE orchestration_v2_projection_messages SET payload_json=?2 WHERE message_id=?1",
        params![message, payload.to_string()],
    )?;
    let item_id = format!("item:{message}");
    let raw: String = tx.query_row(
        "SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE turn_item_id=?1",
        [&item_id],
        |r| r.get(0),
    )?;
    let mut item: Value = serde_json::from_str(&raw)?;
    // Node's `notificationTurnItem`: the message's fields give way to the notification's.
    if let Some(fields) = item.as_object_mut() {
        for key in [
            "messageId",
            "inputIntent",
            "text",
            "attachments",
            "createdBy",
            "creationSource",
            "scheduledTaskId",
            "modelSwitch",
        ] {
            fields.remove(key);
        }
        fields.insert("type".into(), "notification".into());
        for (key, value) in notification.as_object().into_iter().flatten() {
            fields.insert(key.clone(), value.clone());
        }
    }
    tx.execute(
        "UPDATE orchestration_v2_projection_turn_items SET type='notification',payload_json=?2 WHERE turn_item_id=?1",
        params![item_id, item.to_string()],
    )?;
    for (event, id, payload) in [
        ("message.updated", message, &payload),
        ("turn-item.updated", item_id.as_str(), &item),
    ] {
        tx.execute(
            "UPDATE orchestration_events SET payload_json=?4
             WHERE aggregate_kind='thread' AND stream_id=?1 AND event_type=?2 AND json_extract(payload_json,'$.id')=?3",
            params![thread, event, id, payload.to_string()],
        )?;
    }
    Ok(())
}

fn caller(db: &Connection, session: &str) -> Result<Option<(String, String)>> {
    let bound: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='native_agent_mcp_sessions')",
        [],
        |r| r.get(0),
    )?;
    if !bound {
        return Ok(None);
    }
    Ok(db
        .query_row(
            "SELECT thread_id,run_id FROM native_agent_mcp_sessions WHERE session_id=?1",
            [session],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

/// Closes a card still waiting when its agent retries naming a machine linked meanwhile. Nothing
/// wakes the agent: the retry itself returns the link.
fn close_as_linked(
    db: &mut Connection,
    dir: &Path,
    thread: &str,
    card: &str,
    link: &Value,
) -> Result<()> {
    let Some(_held) = Answering::claim(card) else {
        return Ok(());
    };
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(item) = read_card(&tx, thread, card)?.filter(|item| item["linkStatus"] == "pending")
    {
        record(&tx, dir, &item, &linked(link), false, &answering())?;
    }
    tx.commit()?;
    publish_projection(thread);
    Ok(())
}

/// MCP `t3_environment_link`. Shows a card in the caller's thread and returns at once; a retry with
/// the same `clientRequestId` returns the card's outcome.
/// `check` is Node's `writesEnvironment` caller check.
pub(crate) fn request(
    dir: &Path,
    session: &str,
    args: &Value,
    check: impl Fn() -> std::result::Result<(), Failure>,
) -> std::result::Result<Value, Failure> {
    let invalid = |key: &str| ("invalid_params", format!("Invalid {key}."));
    let field = |key: &'static str| text(args, key).map_err(|()| invalid(key));
    let (environment, url, hint, reason) = (
        field("environmentId")?,
        field("url")?,
        field("hint")?,
        field("reason")?,
    );
    let client = field("clientRequestId")?.filter(|c| c.chars().count() <= 256);
    if args.get("clientRequestId").is_some_and(|v| !v.is_null()) && client.is_none() {
        return Err(invalid("clientRequestId"));
    }
    let access = match args.get("requestedAccess") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_str()
                .filter(|a| crate::environment_cli::access(a).is_some())
                .ok_or_else(|| invalid("requestedAccess"))?,
        ),
    };
    check()?;
    let unreadable = |e: Box<dyn std::error::Error + Send + Sync>| {
        (
            "orchestration_error",
            format!("Unable to read the link request: {e}"),
        )
    };
    let mut db = open(dir).map_err(unreadable)?;
    let Some((thread, run)) = caller(&db, session).map_err(unreadable)? else {
        return Err(("thread_credential_required", "t3_environment_link acts as the calling T3 thread, so it needs an agent running inside T3 Code. This MCP client signed in from outside a thread.".into()));
    };
    if !crate::environment_cli::enabled(dir) {
        return Err(("capability_denied", LINKS_OFF.into()));
    }
    if url.is_some() && environment.is_some() {
        return Err(("invalid_request", "Pass either environmentId or url, not both. Pass neither to let the user pick the machine.".into()));
    }
    // A machine already linked needs no card: the agent can use it now.
    if let Some(id) = &environment
        && let Some(link) = crate::environment_cli::live_link(&db, id)
            .map_err(|e| ("orchestration_error", e.to_string()))?
    {
        if let Some(key) = &client {
            close_as_linked(
                &mut db,
                dir,
                &thread,
                &card_id(&thread, session, key),
                &link,
            )
            .map_err(|e| {
                (
                    "orchestration_error",
                    format!("Could not close the link request: {e}"),
                )
            })?;
        }
        return Ok(
            json!({"status":"linked","environmentId":link["environmentId"],"label":link["label"],"access":link["access"]}),
        );
    }
    let card = card_id(&thread, session, client.as_deref().unwrap_or(&id()));
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| unreadable(e.into()))?;
    if client.is_some()
        && let Some(existing) = read_card(&tx, &thread, &card).map_err(unreadable)?
    {
        return Ok(result_of(&existing));
    }
    let active: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runs
             WHERE run_id=?1 AND thread_id=?2 AND status IN ('preparing','starting','running','waiting'))",
            [&run, &thread],
            |r| r.get(0),
        )
        .map_err(|e| unreadable(e.into()))?;
    if !active {
        return Err(("parent_not_active", NO_RUN.into()));
    }
    // Anything can answer at an address as any machine, so a card for an address names none.
    let mut ask = json!({"id":card,"threadId":thread,"runId":run,"nodeId":format!("node:{run}"),
        "reason":reason.unwrap_or_default()});
    for (key, value) in [
        ("url", url.as_deref()),
        ("environmentId", environment.as_deref()),
        ("hint", hint.as_deref()),
        ("requestedAccess", access),
    ] {
        if let Some(value) = value {
            ask[key] = value.into();
        }
    }
    let recorded = record(&tx, dir, &ask, &json!({"linkStatus":"pending"}), false, &[])
        .and_then(|()| Ok(tx.commit()?));
    recorded.map_err(|e| {
        (
            "orchestration_error",
            format!("Could not record the link request: {e}"),
        )
    })?;
    publish_projection(&thread);
    Ok(json!({"status":"pending","turnItemId":card}))
}

fn request_error(reason: &str) -> Value {
    let message = match reason {
        "load_failed" => "Could not load the link request.",
        "not_found" => "This link request no longer exists.",
        "already_answered" => "This link request was already answered.",
        _ => "Could not update the link request.",
    };
    json!({"_tag":"PeerLinkRequestError","reason":reason,"message":message})
}

/// `peerLinks.answerRequest`. `None` is an input Node's schema would refuse before the call.
pub(crate) fn answer(dir: &Path, input: &Value) -> Option<std::result::Result<Value, Value>> {
    let thread = input["threadId"].as_str().filter(|s| !s.is_empty())?;
    let card = input["turnItemId"].as_str().filter(|s| !s.is_empty())?;
    let answer = &input["answer"];
    let kind = answer["type"].as_str()?;
    let link = match kind {
        "decline" => None,
        "use-existing" => {
            answer["environmentId"].as_str().filter(|s| !s.is_empty())?;
            None
        }
        "link" => {
            let urls: Vec<String> = answer["urls"]
                .as_array()?
                .iter()
                .map(|u| {
                    u.as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                })
                .collect::<Option<_>>()?;
            let (url, more) = urls.split_first()?;
            let access = answer["access"]
                .as_str()
                .filter(|a| crate::environment_cli::access(a).is_some())?;
            let code = text(answer, "pairingCode").ok()??;
            let label = text(answer, "label").ok()?;
            let mut link = json!({"url":url,"pairingCode":code,"access":access});
            if !more.is_empty() {
                link["alternateUrls"] = json!(more);
            }
            if let Some(id) = answer.get("environmentId") {
                link["expectedEnvironmentId"] = id.as_str().filter(|s| !s.is_empty())?.into();
                if let Some(label) = label {
                    link["expectedLabel"] = label.into();
                }
            }
            Some(link)
        }
        _ => return None,
    };
    let run = || -> std::result::Result<(), Value> {
        let _held = Answering::claim(card).ok_or_else(|| request_error("already_answered"))?;
        let mut db = open(dir).map_err(|_| request_error("load_failed"))?;
        let ask = read_card(&db, thread, card)
            .map_err(|_| request_error("load_failed"))?
            .filter(|item| item["runId"].is_string() && item["nodeId"].is_string())
            .ok_or_else(|| request_error("not_found"))?;
        if ask["linkStatus"] != "pending" {
            return Err(request_error("already_answered"));
        }
        let failed = |message: String| json!({"linkStatus":"failed","failure":message});
        // An id beside an address is what answered there, recorded by an older server. Linking that
        // machine could send its pairing code to the address.
        let outcome = if ask["url"].is_string()
            && ask["environmentId"].is_string()
            && kind == "link"
            && answer.get("environmentId").is_some()
        {
            failed("This request is from before an update. Ask for the link again.".into())
        } else if let Some(link) = &link {
            match crate::environment_cli::rpc::link(dir, link) {
                Some(Ok(made)) => linked(&made),
                Some(Err(error)) => {
                    failed(error["message"].as_str().unwrap_or_default().to_owned())
                }
                None => failed("The link could not be made.".into()),
            }
        } else if kind == "use-existing" {
            match crate::environment_cli::live_link(&db, answer["environmentId"].as_str().unwrap_or_default()) {
                Ok(Some(made)) => linked(&made),
                Ok(None) => failed("That environment is no longer linked here, or its link expired. Link it again.".into()),
                Err(error) => failed(error.to_string()),
            }
        } else {
            json!({"linkStatus":"declined"})
        };
        // If Stop closed the card while linking, the card keeps that; the link itself stands.
        let recorded = (|| -> Result<()> {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            record(&tx, dir, &ask, &outcome, true, &answering())?;
            tx.commit()?;
            Ok(())
        })();
        recorded.map_err(|error| {
            eprintln!("Recording a link request answer failed: {error}");
            request_error("record_failed")
        })?;
        worker::notify();
        publish_projection(thread);
        Ok(())
    };
    Some(run().map(|()| Value::Null))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        crate::migrations::startup::standalone(&dir.path().join("statev2.sqlite"), |_| Ok(()))
            .unwrap();
        let _workers = worker::prepare(dir.path(), None).unwrap();
        fs::write(dir.path().join("environment-id"), "env-here").unwrap();
        fs::write(dir.path().join("settings.json"), r#"{"linkedEnvironmentsEnabled":true,"providerInstances":{"codex":{"driver":"codex","enabled":true}}}"#).unwrap();
        let mut db = open(dir.path()).unwrap();
        let at = now();
        let selection = json!({"instanceId":"codex","model":"gpt-5"});
        let tx = db.transaction().unwrap();
        tx.execute("INSERT INTO projection_projects(project_id,title,workspace_root,scripts_json,created_at,updated_at,tracked_folders_json)
            VALUES('project','Project',?1,'[]',?2,?2,'[]')", params![dir.path().to_str(), at]).unwrap();
        projection::create_thread(
            &tx,
            "thread",
            "project",
            "Thread",
            &selection,
            "codex",
            "full-access",
            "default",
            "web",
            None,
            None,
            None,
            None,
            &at,
        )
        .unwrap();
        projection::create_run(
            &tx, "thread", "run", "message", &selection, "codex", "running", false, None, &at,
        )
        .unwrap();
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS native_agent_mcp_sessions(session_id TEXT PRIMARY KEY,thread_id TEXT,run_id TEXT);
             INSERT INTO native_agent_mcp_sessions(session_id,thread_id,run_id) VALUES('session','thread','run');
             INSERT INTO peer_environment_links(environment_id,secret_name,label,urls_json,access,linked_at,expires_at,last_reached_at,last_error,fenced)
             VALUES('peer','peer-link-0123456789abcdef0123456789abcdef','VPS','[\"https://vps.test\"]','read-only',
               '2026-01-01T00:00:00.000Z','2999-01-01T00:00:00.000Z',NULL,NULL,1)",
        ).unwrap();
        tx.commit().unwrap();
        dir
    }

    fn item(dir: &Path, id: &str) -> Value {
        let raw: String = open(dir).unwrap().query_row(
            "SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE turn_item_id=?1", [id], |r| r.get(0),
        ).unwrap();
        serde_json::from_str(&raw).unwrap()
    }

    fn card(result: std::result::Result<Value, Failure>) -> String {
        result.unwrap()["turnItemId"].as_str().unwrap().to_owned()
    }

    #[test]
    fn cards_are_asked_answered_and_closed_as_node_records_them() {
        let tmp = fixture();
        let dir = tmp.path();
        let ask = |args: Value| request(dir, "session", &args, || Ok(()));

        let first =
            ask(json!({"hint":" vps ","requestedAccess":"read-only","clientRequestId":"c1"}))
                .unwrap();
        assert_eq!(
            first,
            json!({"status":"pending","turnItemId":"turn-item:link-request:thread:session:c1"})
        );
        assert_eq!(
            ask(json!({"hint":"vps","clientRequestId":"c1"})).unwrap(),
            first
        );
        let pending = item(dir, "turn-item:link-request:thread:session:c1");
        assert_eq!(
            (pending["status"].as_str(), pending["linkStatus"].as_str()),
            (Some("waiting"), Some("pending"))
        );
        assert_eq!(
            (
                pending["hint"].as_str(),
                pending["reason"].as_str(),
                pending["title"].as_str()
            ),
            (Some("vps"), Some(""), Some("Link an environment"))
        );

        let second = card(ask(
            json!({"hint":"vps","requestedAccess":"read-only","clientRequestId":"c2"}),
        ));
        let use_peer = json!({"threadId":"thread","turnItemId":second,
            "answer":{"type":"use-existing","environmentId":"peer"}});
        assert_eq!(answer(dir, &use_peer), Some(Ok(Value::Null)));
        let linked = item(dir, &second);
        assert_eq!(
            (
                linked["status"].as_str(),
                linked["linkStatus"].as_str(),
                linked["linkedLabel"].as_str(),
                linked["linkedAccess"].as_str()
            ),
            (
                Some("completed"),
                Some("linked"),
                Some("VPS"),
                Some("read-only")
            )
        );
        // The older card asked for the same machine and access, so this link answers it too.
        assert_eq!(
            item(dir, "turn-item:link-request:thread:session:c1")["linkStatus"],
            "cancelled"
        );
        let wake = item(dir, &format!("item:message:link-request:{second}"));
        assert_eq!(wake["type"], "notification");
        assert_eq!(wake["source"], json!({"kind":"background_task"}));
        assert_eq!(
            (wake["outcome"].as_str(), wake["summary"].as_str()),
            (Some("completed"), Some("Linked VPS"))
        );
        assert!(wake.get("text").is_none());
        let message: String = open(dir)
            .unwrap()
            .query_row(
                "SELECT payload_json FROM orchestration_v2_projection_messages WHERE message_id=?1",
                [format!("message:link-request:{second}")],
                |r| r.get(0),
            )
            .unwrap();
        let message: Value = serde_json::from_str(&message).unwrap();
        assert_eq!(
            message["text"],
            "The user linked VPS with read-only access. Pass environmentId peer to act there."
        );
        assert_eq!(
            (
                message["createdBy"].as_str(),
                message["creationSource"].as_str()
            ),
            (Some("agent"), Some("server"))
        );
        assert_eq!(message["notification"]["outcome"], "completed");
        assert_eq!(
            answer(dir, &use_peer).unwrap().unwrap_err()["reason"],
            "already_answered"
        );
        let missing = json!({"threadId":"thread","turnItemId":"nope","answer":{"type":"decline"}});
        assert_eq!(
            answer(dir, &missing).unwrap().unwrap_err()["message"],
            "This link request no longer exists."
        );
        let no_urls = json!({"threadId":"thread","turnItemId":"x","answer":{"type":"link","urls":[],"access":"auto","pairingCode":"C"}});
        assert_eq!(answer(dir, &no_urls), None);

        // A machine already linked needs no card.
        assert_eq!(
            ask(json!({"environmentId":"peer"})).unwrap(),
            json!({"status":"linked","environmentId":"peer","label":"VPS","access":"read-only"})
        );
        assert_eq!(
            ask(json!({"environmentId":"peer","url":"https://vps.test"}))
                .unwrap_err()
                .0,
            "invalid_request"
        );

        let open_card = card(ask(
            json!({"url":"https://box.test","clientRequestId":"c3"}),
        ));
        assert_eq!(item(dir, &open_card)["title"], "https://box.test");
        let mut db = open(dir).unwrap();
        let tx = db.transaction().unwrap();
        close_pending(&tx, "thread", &now()).unwrap();
        tx.commit().unwrap();
        assert_eq!(item(dir, &open_card)["linkStatus"], "cancelled");
        assert_eq!(
            ask(json!({"url":"https://box.test","clientRequestId":"c3"})).unwrap(),
            json!({"status":"cancelled"})
        );

        let declined = card(ask(json!({"clientRequestId":"c4"})));
        let decline =
            json!({"threadId":"thread","turnItemId":declined,"answer":{"type":"decline"}});
        assert_eq!(answer(dir, &decline), Some(Ok(Value::Null)));
        assert_eq!(
            item(dir, &format!("item:message:link-request:{declined}"))["summary"],
            "Declined to link a machine"
        );

        fs::write(dir.join("settings.json"), "{}").unwrap();
        assert_eq!(
            ask(json!({"hint":"vps"})).unwrap_err(),
            ("capability_denied", LINKS_OFF.to_owned())
        );
        assert_eq!(
            request(dir, "outsider", &json!({}), || Ok(()))
                .unwrap_err()
                .0,
            "thread_credential_required"
        );
    }
}
