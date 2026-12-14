//! Node's app-owned delegation: `delegate_task`, `task_status`, `task_cancel`, and the lifecycle
//! behind them. A task is a subagent row on the parent whose child thread runs the work. `sweep`
//! settles finished tasks and wakes the parent, so every way a run can end is covered.
use super::create_threads::{Caller, Failure, Outcome, broken, caller, invalid, only, text};
use super::*;

pub(super) mod remote;

const NEXT: &str = "Completion wakes this thread. Do not wait on it or poll it. Continue other work, and end your turn when none is left.";
const LIVE: &str = "('queued','preparing','starting','running','waiting')";
const INLINE_BYTES: usize = 16_000;

fn terminal(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "cancelled" | "interrupted")
}

fn rows(db: &Connection, sql: &str, args: impl rusqlite::Params) -> Result<Vec<Value>> {
    db.prepare(sql)?
        .query_map(args, |row| row.get::<_, String>(0))?
        .map(|raw| Ok(serde_json::from_str(&raw?)?))
        .collect()
}

fn one(db: &Connection, sql: &str, args: impl rusqlite::Params) -> Result<Option<Value>> {
    Ok(rows(db, sql, args)?.into_iter().next())
}

fn thread_record(db: &Connection, thread: &str) -> Result<Option<Value>> {
    one(
        db,
        "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?1",
        [thread],
    )
}

fn run_record(db: &Connection, run: &str) -> Result<Option<Value>> {
    one(
        db,
        "SELECT payload_json FROM orchestration_v2_projection_runs WHERE run_id=?1",
        [run],
    )
}

fn task_record(db: &Connection, parent: &str, task: &str) -> Result<Option<Value>> {
    one(
        db,
        "SELECT payload_json FROM orchestration_v2_projection_subagents
             WHERE thread_id=?1 AND subagent_id=?2 AND origin='app_owned'",
        [parent, task],
    )
}

fn text_of<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

fn save_task(tx: &Transaction, task: &Value, at: &str) -> Result<()> {
    let thread = text_of(task, "threadId");
    tx.execute(
        "INSERT INTO orchestration_v2_projection_subagents
         (subagent_id,thread_id,run_id,parent_node_id,provider,driver,provider_instance_id,provider_thread_id,
          child_thread_id,origin,status,started_at,completed_at,updated_at,completion_delivery_state,payload_json)
         VALUES (?1,?2,?3,?4,?5,?6,?5,?7,?8,'app_owned',?9,?10,?11,?12,?13,?14)
         ON CONFLICT(subagent_id) DO UPDATE SET provider_thread_id=excluded.provider_thread_id,status=excluded.status,
           completed_at=excluded.completed_at,updated_at=excluded.updated_at,
           completion_delivery_state=excluded.completion_delivery_state,payload_json=excluded.payload_json",
        params![
            text_of(task, "id"), thread, task["runId"].as_str(), task["parentNodeId"].as_str(),
            text_of(task, "providerInstanceId"), text_of(task, "driver"), task["providerThreadId"].as_str(),
            task["childThreadId"].as_str(), text_of(task, "status"), task["startedAt"].as_str(),
            task["completedAt"].as_str(), at, task["completionDelivery"]["state"].as_str(), task.to_string()
        ],
    )?;
    projection::event(
        tx,
        thread,
        task["runId"].as_str(),
        "subagent.updated",
        task,
        at,
    )
}

fn delivery_state(tx: &Transaction, task: &mut Value, state: &str, at: &str) -> Result<()> {
    task["completionDelivery"] = json!({"state":state,"observedByRunId":null});
    task["updatedAt"] = at.into();
    save_task(tx, task, at)
}

fn save_node(tx: &Transaction, node: &Value, at: &str) -> Result<()> {
    let thread = text_of(node, "threadId");
    tx.execute(
        "INSERT INTO orchestration_v2_projection_nodes(node_id,thread_id,run_id,root_node_id,kind,status,started_at,completed_at,payload_json)
         VALUES (?1,?2,?3,?4,'subagent',?5,?6,?7,?8) ON CONFLICT(node_id) DO UPDATE SET status=excluded.status,
           completed_at=excluded.completed_at,payload_json=excluded.payload_json",
        params![text_of(node, "id"), thread, node["runId"].as_str(), node["rootNodeId"].as_str(),
            text_of(node, "status"), node["startedAt"].as_str(), node["completedAt"].as_str(), node.to_string()],
    )?;
    projection::event(tx, thread, node["runId"].as_str(), "node.updated", node, at)
}

fn save_item(tx: &Transaction, item: &Value, at: &str) -> Result<()> {
    let thread = text_of(item, "threadId");
    tx.execute(
        "INSERT INTO orchestration_v2_projection_turn_items
         (turn_item_id,thread_id,run_id,node_id,ordinal,type,status,updated_at,payload_json)
         VALUES (?1,?2,?3,?4,?5,'subagent',?6,?7,?8) ON CONFLICT(turn_item_id) DO UPDATE SET
           status=excluded.status,updated_at=excluded.updated_at,payload_json=excluded.payload_json",
        params![text_of(item, "id"), thread, item["runId"].as_str(), item["nodeId"].as_str(),
            item["ordinal"].as_i64(), text_of(item, "status"), at, item.to_string()],
    )?;
    projection::event(
        tx,
        thread,
        item["runId"].as_str(),
        "turn-item.updated",
        item,
        at,
    )
}

/// Ends the task's row, node and timeline item together.
fn finish_rows(tx: &Transaction, task: &Value, at: &str) -> Result<()> {
    let (thread, id) = (text_of(task, "threadId"), text_of(task, "id"));
    if let Some(mut node) = one(
        tx,
        "SELECT payload_json FROM orchestration_v2_projection_nodes WHERE node_id=?1",
        [id],
    )? {
        node["status"] = task["status"].clone();
        node["providerThreadId"] = task["providerThreadId"].clone();
        node["completedAt"] = at.into();
        save_node(tx, &node, at)?;
    }
    if let Some(mut item) = one(
        tx,
        "SELECT payload_json FROM orchestration_v2_projection_turn_items
        WHERE thread_id=?1 AND node_id=?2 AND type='subagent'",
        [thread, id],
    )? {
        item["status"] = task["status"].clone();
        item["result"] = task["result"].clone();
        item["completedAt"] = at.into();
        item["updatedAt"] = at.into();
        save_item(tx, &item, at)?;
    }
    Ok(())
}

/// The requested model of a run and the one its provider reported on the latest turn of the
/// active attempt.
fn run_models(db: &Connection, run: &str) -> Result<(Option<String>, Option<String>)> {
    Ok(db
        .query_row(
            "SELECT json_extract(r.payload_json,'$.modelSelection.model'),json_extract(t.payload_json,'$.model')
             FROM orchestration_v2_projection_runs r JOIN orchestration_v2_projection_provider_turns t
               ON t.thread_id=r.thread_id AND t.run_attempt_id=json_extract(r.payload_json,'$.activeAttemptId')
             WHERE r.run_id=?1 ORDER BY t.ordinal DESC,t.provider_thread_id LIMIT 1",
            [run],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .unwrap_or_default())
}

/// Node's `subagentResultForRun`, without the earlier-report note.
fn result_text(db: &Connection, run: &str, status: &str) -> Result<String> {
    let text = outcome_text(db, run, status)?;
    Ok(match run_models(db, run)? {
        (Some(requested), Some(executed)) if requested != executed => format!(
            "Requested model {requested}; the provider reported running {executed}.\n\n{text}"
        ),
        _ => text,
    })
}

fn outcome_text(db: &Connection, run: &str, status: &str) -> Result<String> {
    if status == "failed"
        && let Some(message) = one(
            db,
            "SELECT payload_json FROM orchestration_v2_projection_turn_items
            WHERE run_id=?1 AND type='error' ORDER BY ordinal DESC LIMIT 1",
            [run],
        )?
        .and_then(|item| item["failure"]["message"].as_str().map(str::to_owned))
    {
        return Ok(message);
    }
    let report = one(
        db,
        "SELECT payload_json FROM orchestration_v2_projection_messages
        WHERE run_id=?1 AND role='assistant' AND trim(json_extract(payload_json,'$.text'))<>''
        ORDER BY updated_at DESC,created_at DESC,rowid DESC LIMIT 1",
        [run],
    )?;
    Ok(match report {
        Some(message) => text_of(&message, "text").to_owned(),
        None if status == "completed" => "Child task completed without an assistant result.".into(),
        None => format!("Child task ended with status {status}."),
    })
}

/// The child's latest run that ran, once nothing on the child is live or waiting on its own tasks.
fn finished_run(db: &Connection, child: &str) -> Result<Option<Value>> {
    let busy: bool = db.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runs WHERE thread_id=?1 AND status IN {LIVE})
              OR EXISTS(SELECT 1 FROM orchestration_v2_projection_subagents WHERE thread_id=?1 AND origin='app_owned'
                  AND (status IN ('idle','pending','running','waiting') OR completion_delivery_state IN ('pending','claimed')))"
        ),
        [child],
        |row| row.get(0),
    )?;
    if busy {
        return Ok(None);
    }
    one(
        db,
        "SELECT payload_json FROM orchestration_v2_projection_runs
        WHERE thread_id=?1 ORDER BY ordinal DESC LIMIT 1",
        [child],
    )
}

/// Node's `finalizeAppOwnedSubagentTask`.
fn settle(tx: &Transaction, mut task: Value, at: &str) -> Result<bool> {
    let child = text_of(&task, "childThreadId").to_owned();
    let Some(run) = finished_run(tx, &child)? else {
        return Ok(false);
    };
    let mut status = match text_of(&run, "status") {
        "rolled_back" => "cancelled",
        status => status,
    };
    if !terminal(status) {
        return Ok(false);
    }
    let cancelled = !task["cancelledRunId"].is_null();
    if cancelled && status == "completed" {
        status = "interrupted";
    }
    let parent = text_of(&task, "threadId").to_owned();
    let rid = text_of(&run, "id").to_owned();
    let mut result = result_text(tx, &rid, status)?;
    if let Some(reason) = task["cancelReason"].as_str() {
        result = format!("{result}\n\n{reason}");
    }
    let parent_record = thread_record(tx, &parent)?.ok_or("The parent thread is gone")?;
    let parent_run = match task["runId"].as_str() {
        Some(run) => run_record(tx, run)?,
        None => None,
    };
    task["providerThreadId"] = run["providerThreadId"].clone();
    task["status"] = status.into();
    task["result"] = result.into();
    task["completedAt"] = at.into();
    task["updatedAt"] = at.into();
    let gone = !parent_record["archivedAt"].is_null() || !parent_record["deletedAt"].is_null();
    let settled = task["completionDelivery"]["state"].as_str();
    if !matches!(settled, Some("acknowledged" | "delivered" | "disposed")) {
        let state = if cancelled || gone || parent_run.is_none() {
            "disposed"
        } else {
            "pending"
        };
        task["completionDelivery"] = json!({"state":state,"observedByRunId":null});
    }
    save_task(tx, &task, at)?;
    finish_rows(tx, &task, at)?;
    let target = parent_run.unwrap_or(Value::Null);
    let mut transfer = json!({"id":format!("context-transfer:subagent-result:{rid}"),"type":"subagent_result",
        "sourceThreadId":child,"targetThreadId":parent,"sourcePoint":{"threadId":child,"runId":rid},"basePoint":null,
        "sourceProviderInstanceId":run["providerInstanceId"],
        "targetProviderInstanceId":if target.is_null() { &parent_record["providerInstanceId"] } else { &target["providerInstanceId"] },
        "targetRunId":target["id"],"status":"consumed","resolution":null,"createdBy":"system","error":null,
        "createdAt":at,"updatedAt":at,"consumedAt":at});
    merge_back::save(tx, &mut transfer, at, "context-transfer.created")?;
    Ok(true)
}

fn wake_text(db: &Connection, parent: &str, ids: &[String]) -> Result<String> {
    let mut remaining = INLINE_BYTES;
    let mut parts = Vec::new();
    for id in ids {
        let task = task_record(db, parent, id)?.unwrap_or(Value::Null);
        let title = task["title"]
            .as_str()
            .map(|title| format!(" ({title})"))
            .unwrap_or_default();
        let thread = task["childThreadId"]
            .as_str()
            .map(|child| format!(" in child thread {child}"))
            .unwrap_or_default();
        let state = task["status"].as_str().map_or_else(
            || " reached a terminal state".into(),
            |status| format!(" [{status}]"),
        );
        let label = format!("Delegated task {id}{title}{thread}{state}");
        parts.push(
            match task["result"]
                .as_str()
                .map(|result| format!("{label}:\n{result}"))
            {
                Some(detail) if detail.len() <= remaining => {
                    remaining -= detail.len();
                    detail
                }
                _ => format!("{label}. Use task_status with taskId {id} to read the result."),
            },
        );
    }
    Ok(parts.join("\n\n"))
}

fn save_parent_run(tx: &Transaction, parent: &str, run: &Value, at: &str) -> Result<()> {
    let rid = text_of(run, "id");
    tx.execute(
        "UPDATE orchestration_v2_projection_runs SET payload_json=?2 WHERE run_id=?1",
        params![rid, run.to_string()],
    )?;
    projection::event(tx, parent, Some(rid), "run.updated", run, at)
}

/// The run carrying the parent's claimed wake, if it was sent.
fn delivery_run(db: &Connection, delivery: &Value) -> Result<Option<Value>> {
    one(
        db,
        "SELECT r.payload_json FROM orchestration_v2_projection_messages m
        JOIN orchestration_v2_projection_runs r ON r.run_id=m.run_id WHERE m.message_id=?1",
        [text_of(delivery, "messageId")],
    )
}

/// Marks a wake the provider received delivered, or dropped if its queued run was removed.
fn accept(tx: &Transaction, parent: &str, mut run: Value, at: &str) -> Result<bool> {
    let delivery = run["delegatedCompletion"]["delivery"].clone();
    let Some(sent) = delivery_run(tx, &delivery)? else {
        return Ok(false);
    };
    // A wake steered into a running turn is not received until the provider takes it.
    if tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM native_provider_steers WHERE message_id=?1)",
        [text_of(&delivery, "messageId")],
        |row| row.get(0),
    )? {
        return Ok(false);
    }
    let started = sent["startedAt"].is_string();
    if !started
        && !matches!(
            text_of(&sent, "status"),
            "cancelled" | "failed" | "interrupted"
        )
    {
        return Ok(false);
    }
    // A wake with a run of its own stays claimed until that turn ends, as Node settles it. One
    // that joined a running turn has landed once the provider takes it.
    if sent["userMessageId"] == delivery["messageId"] && !terminal(text_of(&sent, "status")) {
        return Ok(false);
    }
    for id in delivery["taskIds"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        if let Some(mut task) = task_record(tx, parent, id)?
            && task["completionDelivery"]["state"] == "claimed"
        {
            delivery_state(
                tx,
                &mut task,
                if started { "delivered" } else { "disposed" },
                at,
            )?;
        }
    }
    run["delegatedCompletion"]["delivery"] = Value::Null;
    save_parent_run(tx, parent, &run, at)?;
    Ok(true)
}

/// Node's `reportLabel`: a task's first line, cut to 80 UTF-16 units.
fn report_label(label: &str) -> Option<String> {
    let line = label.trim().split('\n').next().unwrap_or_default().trim();
    if line.is_empty() {
        return None;
    }
    if line.encode_utf16().count() <= 80 {
        return Some(line.to_owned());
    }
    let mut units = 0;
    let cut: String = line
        .chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= 79
        })
        .collect();
    Some(format!("{cut}…"))
}

/// Node's `delegatedCompletionNotification`: the line a wake shows instead of its text.
fn wake_notification(db: &Connection, parent: &str, completion: &Value) -> Result<Value> {
    let ids: Vec<&str> = completion["taskIds"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let mut reports = Vec::new();
    for id in &ids {
        let task = task_record(db, parent, id)?.unwrap_or(Value::Null);
        let outcome = match task["status"].as_str() {
            Some("failed") => "failed",
            Some("cancelled" | "interrupted") => "cancelled",
            Some("completed") => "completed",
            _ => "unknown",
        };
        let title = task["title"]
            .as_str()
            .map(str::trim)
            .filter(|t| !t.is_empty());
        let label = title
            .or_else(|| task["prompt"].as_str())
            .and_then(report_label);
        reports.push((
            label,
            outcome,
            task["childThreadId"].as_str().map(str::to_owned),
        ));
    }
    let outcome = if reports.iter().any(|r| r.1 == "failed") {
        "failed"
    } else if reports.iter().any(|r| r.1 == "cancelled") {
        "cancelled"
    } else if !reports.is_empty() && reports.iter().all(|r| r.1 == "completed") {
        "completed"
    } else {
        "unknown"
    };
    let verb = match outcome {
        "failed" => "failed",
        "cancelled" => "stopped",
        _ => "finished",
    };
    let mut source = json!({"kind":"delegated_task","taskIds":ids});
    let summary = if let [(label, _, child)] = reports.as_slice() {
        if let Some(child) = child {
            source["childThreadId"] = child.as_str().into();
        }
        let named = label
            .as_ref()
            .map(|l| format!(" \"{l}\""))
            .unwrap_or_default();
        format!("Delegated task{named} {verb}")
    } else {
        let delegated: i64 = db.query_row(
            "SELECT count(*) FROM orchestration_v2_projection_subagents
             WHERE thread_id=?1 AND origin='app_owned' AND run_id=?2",
            params![parent, completion["parentRunId"].as_str()],
            |row| row.get(0),
        )?;
        let count = if delegated > ids.len() as i64 {
            format!("{} of {delegated}", ids.len())
        } else {
            ids.len().to_string()
        };
        let labels: Vec<&str> = reports.iter().filter_map(|r| r.0.as_deref()).collect();
        let listed = if labels.is_empty() {
            String::new()
        } else {
            format!(": {}", labels.join(", "))
        };
        format!("{count} delegated tasks {verb}{listed}")
    };
    Ok(json!({"source":source,"outcome":outcome,"summary":summary}))
}

/// Node's `notificationTurnItem`: a wake's turn item is a notification, not a user message.
/// Safe to repeat, so a path that rewrites the item calls it again.
pub(super) fn show_wake(tx: &Transaction, parent: &str, message: &str, at: &str) -> Result<()> {
    let completion: Option<String> = tx.query_row(
        "SELECT json_extract(payload_json,'$.delegatedCompletion')
         FROM orchestration_v2_projection_messages WHERE message_id=?1",
        [message],
        |row| row.get(0),
    )?;
    let Some(completion) = completion else {
        return Ok(());
    };
    let notification = wake_notification(tx, parent, &serde_json::from_str(&completion)?)?;
    let item_id = format!("item:{message}");
    let raw: String = tx.query_row(
        "SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE turn_item_id=?1",
        [&item_id],
        |row| row.get(0),
    )?;
    let mut item: Value = serde_json::from_str(&raw)?;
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
    let run = item["runId"].as_str().map(str::to_owned);
    projection::event(tx, parent, run.as_deref(), "turn-item.updated", &item, at)
}

/// Sends the parent one message for every finished task of one of its runs that is owed a wake:
/// steered into a running turn when all of them wake `always`, queued otherwise.
fn wake(tx: &Transaction, dir: &Path, parent: &str, run_id: &str, at: &str) -> Result<bool> {
    let Some(mut run) = run_record(tx, run_id)? else {
        return Ok(false);
    };
    if run["delegatedCompletion"]["delivery"].is_object() {
        return Ok(false);
    }
    let live = matches!(
        text_of(&run, "status"),
        "queued" | "preparing" | "starting" | "running" | "waiting"
    );
    let mut tasks = rows(tx, "SELECT payload_json FROM orchestration_v2_projection_subagents
        WHERE thread_id=?1 AND run_id=?2 AND origin='app_owned' AND completion_delivery_state='pending'
          AND status IN ('completed','failed','cancelled','interrupted') ORDER BY completed_at,subagent_id",
        [parent, run_id])?;
    // A blocking wait ends with the spawning turn; only `always` wakes a turn still running.
    tasks.retain(|task| !live || task["completionWake"] == "always");
    if tasks.is_empty() {
        return Ok(false);
    }
    let Some(record) = thread_record(tx, parent)? else {
        return Ok(false);
    };
    // A stopped turn, like an archived or deleted parent, is not woken again.
    if matches!(text_of(&run, "status"), "interrupted" | "rolled_back")
        || !record["archivedAt"].is_null()
        || !record["deletedAt"].is_null()
    {
        for task in &mut tasks {
            delivery_state(tx, task, "disposed", at)?;
        }
        return Ok(true);
    }
    // A thread waiting to move, moving or moved starts nothing more here; the results wait.
    if !matches!(record["handoff"]["state"].as_str(), None | Some("failed")) {
        return Ok(false);
    }
    let ids: Vec<String> = tasks
        .iter()
        .map(|task| text_of(task, "id").to_owned())
        .collect();
    let generation = run["delegatedCompletion"]["nextGeneration"]
        .as_u64()
        .unwrap_or(1);
    let mid = format!("message:delegated-completion:{run_id}:{generation}");
    let body = wake_text(tx, parent, &ids)?;
    let mut selection = record["modelSelection"].clone();
    if selection["instanceId"].is_null() {
        selection = run["modelSelection"].clone();
    }
    let instance = text_of(&selection, "instanceId");
    let settings = settings(dir)?;
    let driver: String = match driver(&settings, instance) {
        Ok((provider, _)) => provider.driver().to_owned(),
        Err(_) => tx.query_row(
            "SELECT provider FROM orchestration_v2_projection_runs WHERE run_id=?1",
            [run_id],
            |row| row.get(0),
        )?,
    };
    let busy: bool = tx.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runs WHERE thread_id=?1 AND status IN {LIVE})"),
        [parent], |row| row.get(0))?;
    // Queued behind a long turn the results would not be seen until it ends.
    let target = if tasks.iter().all(|task| task["completionWake"] == "always") {
        control::active_codex(tx, parent)?.map(|(running, _)| running)
    } else {
        None
    };
    let rid = target.clone().unwrap_or_else(id);
    if target.is_none() {
        let status = if busy || worker::is_load_gated() {
            "queued"
        } else {
            "preparing"
        };
        tx.execute(
            "INSERT OR IGNORE INTO native_provider_threads(thread_id) VALUES (?1)",
            [parent],
        )?;
        projection::create_run(
            tx, parent, &rid, &mid, &selection, &driver, status, false, None, at,
        )?;
    }
    projection::message(
        tx,
        parent,
        &rid,
        &mid,
        "user",
        "server",
        &body,
        &[],
        None,
        None,
        None,
        at,
    )?;
    let owned = json!({"parentRunId":run_id,"generation":generation,"taskIds":ids});
    let message: String = tx.query_row(
        "UPDATE orchestration_v2_projection_messages SET payload_json=json_set(payload_json,'$.delegatedCompletion',json(?2))
         WHERE message_id=?1 RETURNING payload_json", params![mid, owned.to_string()], |row| row.get(0))?;
    projection::event(
        tx,
        parent,
        Some(&rid),
        "message.updated",
        &serde_json::from_str(&message)?,
        at,
    )?;
    let prompt = context::provider_text(&body, &[]);
    if target.is_some() {
        control::enqueue_steer(tx, parent, &rid, &mid, &prompt, at)?;
    } else {
        tx.execute(
            "INSERT INTO native_provider_jobs(run_id,thread_id,project_id,selection,mode,prompt,state) VALUES (?1,?2,?3,?4,?5,?6,'queued')",
            params![rid, parent, text_of(&record, "projectId"), selection.to_string(), text_of(&record, "runtimeMode"), prompt],
        )?;
    }
    show_wake(tx, parent, &mid, at)?;
    for task in &mut tasks {
        delivery_state(tx, task, "claimed", at)?;
    }
    run["delegatedCompletion"] = json!({"disposition":"open","nextGeneration":generation + 1,
        "delivery":{"generation":generation,"messageId":mid,"taskIds":ids}});
    save_parent_run(tx, parent, &run, at)?;
    Ok(true)
}

/// Tasks still running or owed a wake. The inner scan stays on the settled index, so no prompt is
/// read for a finished task.
const OPEN: &str = "SELECT payload_json FROM orchestration_v2_projection_subagents WHERE rowid IN (
    SELECT rowid FROM orchestration_v2_projection_subagents
    WHERE status IN ('idle','pending','running','waiting') OR completion_delivery_state IN ('pending','claimed'))
  AND origin='app_owned' AND (child_thread_id IS NOT NULL OR json_type(payload_json,'$.remoteChild')='object')";

fn transact<T>(db: &mut Connection, work: impl FnOnce(&Transaction) -> Result<T>) -> Result<T> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let value = work(&tx)?;
    tx.commit()?;
    Ok(value)
}

/// Sweeps once per journal change, so an idle server does not rescan its tasks.
pub(super) fn sweep_changed(dir: &Path, seen: &mut i64) -> Result<()> {
    let latest: i64 = open(dir)?.query_row(
        "SELECT coalesce(max(sequence),0) FROM orchestration_events",
        [],
        |row| row.get(0),
    )?;
    if latest != *seen {
        sweep(dir)?;
        *seen = latest;
    }
    Ok(())
}

/// Settles finished tasks, records delivered wakes, then sends the wakes still owed. Each task
/// commits on its own, so one that cannot settle does not hold back the rest.
fn sweep(dir: &Path) -> Result<()> {
    let mut db = open(dir)?;
    let mut touched = Vec::new();
    for task in rows(&db, OPEN, [])? {
        if terminal(text_of(&task, "status")) || task["childThreadId"].is_null() {
            continue;
        }
        let (parent, child) = (
            text_of(&task, "threadId").to_owned(),
            text_of(&task, "childThreadId").to_owned(),
        );
        let id = text_of(&task, "id").to_owned();
        let settled = transact(&mut db, |tx| match task_record(tx, &parent, &id)? {
            Some(task) if !terminal(text_of(&task, "status")) => settle(tx, task, &now()),
            _ => Ok(false),
        })?;
        if settled {
            touched.extend([parent, child]);
        }
    }
    let mut parents: Vec<(String, String)> = rows(&db, OPEN, [])?
        .iter()
        .filter_map(|task| {
            Some((
                task["threadId"].as_str()?.to_owned(),
                task["runId"].as_str()?.to_owned(),
            ))
        })
        .collect();
    parents.sort();
    parents.dedup();
    remote::follow_open(dir)?;
    let mut woke = false;
    for (parent, run_id) in parents {
        let accepted = transact(&mut db, |tx| match run_record(tx, &run_id)? {
            Some(run) if run["delegatedCompletion"]["delivery"].is_object() => {
                accept(tx, &parent, run, &now())
            }
            _ => Ok(false),
        })?;
        let sent = transact(&mut db, |tx| wake(tx, dir, &parent, &run_id, &now()))?;
        woke |= sent;
        if accepted || sent {
            touched.push(parent);
        }
    }
    touched.sort();
    touched.dedup();
    for thread in &touched {
        publish_projection(thread);
    }
    if woke {
        worker::notify();
    }
    if !touched.is_empty() {
        worker::notify_settled();
    }
    Ok(())
}

struct Scope<'a> {
    thread: &'a str,
}

fn scope<'a>(principal: &'a McpPrincipal, tool: &str) -> Outcome<Scope<'a>> {
    if !principal
        .scopes
        .iter()
        .any(|s| s == "orchestration:operate")
    {
        return Err((
            "capability_denied",
            crate::mcp_server::READ_ONLY_ATTACHMENT.into(),
        ));
    }
    let thread = principal.thread_id.as_deref().ok_or_else(|| {
        ("thread_credential_required", format!(
            "{tool} acts as the calling T3 thread, so it needs an agent running inside T3 Code. This MCP client signed in from outside a thread."
        ))
    })?;
    Ok(Scope { thread })
}

fn not_found(task: &str) -> Failure {
    (
        "task_not_found",
        format!("Task {task} was not found on this thread."),
    )
}

/// Node's `readTask`. `acknowledge` marks a finished result as seen, so it does not wake the parent.
fn read_task(
    dir: &Path,
    parent: &str,
    task_id: &str,
    acknowledge: bool,
    timed_out: bool,
) -> Outcome<Value> {
    sweep(dir).map_err(broken)?;
    let mut db = open(dir).map_err(broken)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(broken)?;
    let at = now();
    let mut task = task_record(&tx, parent, task_id)
        .map_err(broken)?
        .ok_or_else(|| not_found(task_id))?;
    if task["childThreadId"].is_null() && task["remoteChild"].is_object() {
        let result = remote::read(&task, timed_out);
        let delivery = task["completionDelivery"]["state"].as_str();
        if acknowledge
            && terminal(text_of(&task, "status"))
            && !matches!(delivery, Some("acknowledged" | "disposed"))
        {
            withdraw(&tx, &mut task, "acknowledged", &at).map_err(broken)?;
            tx.commit().map_err(broken)?;
            publish_projection(parent);
        }
        return Ok(result);
    }
    let child = task["childThreadId"]
        .as_str()
        .ok_or_else(|| not_found(task_id))?
        .to_owned();
    let record = thread_record(&tx, &child)
        .map_err(broken)?
        .ok_or_else(|| not_found(task_id))?;
    let run = one(
        &tx,
        "SELECT payload_json FROM orchestration_v2_projection_runs
        WHERE thread_id=?1 ORDER BY ordinal DESC LIMIT 1",
        [&child],
    )
    .map_err(broken)?
    .unwrap_or(Value::Null);
    let done = terminal(text_of(&task, "status"));
    let run_status = run["status"].as_str().unwrap_or("queued");
    let status = if done {
        text_of(&task, "status").to_owned()
    } else if matches!(run_status, "queued" | "starting") {
        run_status.to_owned()
    } else if run_status == "preparing" {
        "starting".to_owned()
    } else {
        "running".to_owned()
    };
    let work_state = if done {
        "result_available"
    } else if terminal(run_status) {
        "waiting_for_children"
    } else {
        "working"
    };
    let pending: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runs WHERE thread_id=?1 AND status='queued')",
        [&child], |row| row.get(0)).map_err(broken)?;
    let requests = rows(
        &tx,
        "SELECT payload_json FROM orchestration_v2_projection_runtime_requests WHERE thread_id=?1",
        [&child],
    )
    .map_err(broken)?;
    let waiting = |request: &&Value| request["status"] == "pending";
    let question = !done
        && requests
            .iter()
            .filter(waiting)
            .any(|r| r["kind"] == "user_input");
    let approval = requests
        .iter()
        .filter(waiting)
        .find(|r| r["kind"] != "user_input")
        .filter(|_| !done)
        .map(|r| json!({"requestId":r["id"],"kind":r["kind"],"runId":run["id"]}));
    let transfer: Option<String> = tx.query_row(
        "SELECT context_transfer_id FROM orchestration_v2_projection_context_transfers
         WHERE source_thread_id=?1 AND target_thread_id=?2 AND type='subagent_result' ORDER BY updated_at DESC LIMIT 1",
        [&child, parent], |row| row.get(0)).optional().map_err(|error| broken(error))?;
    let environment = fs::read_to_string(dir.join("environment-id")).map_err(broken)?;
    let title = text_of(&record, "title").replace(['[', ']', '\\', '\r', '\n'], " ");
    // Once the task has a result, its model is that of the run the result came from.
    let source = transfer
        .as_deref()
        .filter(|_| !task["result"].is_null())
        .and_then(|id| id.strip_prefix("context-transfer:subagent-result:"));
    let execution = match source {
        Some(id) => run_record(&tx, id).map_err(broken)?,
        None => None,
    };
    let execution = execution.as_ref().unwrap_or(&run);
    let executed = run_models(&tx, text_of(execution, "id")).map_err(broken)?.1;
    let selection = if execution["modelSelection"].is_object() {
        &execution["modelSelection"]
    } else {
        &record["modelSelection"]
    };
    let mut result = json!({"taskId":task_id,"childThreadId":child,
        "link":format!("[{}](t3-thread://v2/{}/{child})", title.split_whitespace().collect::<Vec<_>>().join(" "), environment.trim()),
        "childRunId":run["id"],"childNodeId":task_id,"status":status,"workState":work_state,
        "hasPendingChildRuns":pending,"providerInstanceId":selection["instanceId"],"model":selection["model"],
        "executedModel":executed,"options":selection.get("options").cloned().unwrap_or_else(|| json!([])),
        "summary":task["result"],"resultContextTransferId":transfer,
        "latestTerminalRunId":if terminal(run_status) { run["id"].clone() } else { Value::Null },
        "latestTerminalStatus":if terminal(run_status) { Value::from(run_status) } else { Value::Null },
        "latestTerminalSummary":null,"latestTerminalResultContextTransferId":null,
        "hasPendingQuestion":question,"pendingApproval":approval,"waitTimedOut":timed_out});
    let delivery = task["completionDelivery"]["state"]
        .as_str()
        .map(str::to_owned);
    if !done && delivery.as_deref() != Some("disposed") {
        result["next"] = NEXT.into();
    }
    if acknowledge && done && !matches!(delivery.as_deref(), Some("acknowledged" | "disposed")) {
        withdraw(&tx, &mut task, "acknowledged", &at).map_err(broken)?;
        tx.commit().map_err(broken)?;
        publish_projection(parent);
    }
    Ok(result)
}

/// Settles the task's delivery as `state`, taking it out of a wake that has not been sent yet.
fn withdraw(tx: &Transaction, task: &mut Value, state: &str, at: &str) -> Result<()> {
    delivery_state(tx, task, state, at)?;
    let parent = text_of(task, "threadId").to_owned();
    let Some(mut run) = task["runId"]
        .as_str()
        .map(|run| run_record(tx, run))
        .transpose()?
        .flatten()
    else {
        return Ok(());
    };
    let delivery = run["delegatedCompletion"]["delivery"].clone();
    let Some(sent) = (if delivery.is_object() {
        delivery_run(tx, &delivery)?
    } else {
        None
    }) else {
        return Ok(());
    };
    let ids: Vec<String> = delivery["taskIds"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|id| *id != text_of(task, "id"))
        .map(str::to_owned)
        .collect();
    let listed = delivery["taskIds"]
        .as_array()
        .is_some_and(|all| all.len() != ids.len());
    if !listed || sent["status"] != "queued" || !sent["startedAt"].is_null() {
        return Ok(());
    }
    let rid = text_of(&sent, "id");
    if ids.is_empty() {
        tx.execute(
            "UPDATE native_provider_jobs SET state='cancelled' WHERE run_id=?1 AND state='queued'",
            [rid],
        )?;
        projection::status(tx, rid, "cancelled", at)?;
        run["delegatedCompletion"]["delivery"] = Value::Null;
    } else {
        let body = wake_text(tx, &parent, &ids)?;
        tx.execute("UPDATE orchestration_v2_projection_messages SET payload_json=json_set(payload_json,'$.text',?2,
            '$.delegatedCompletion.taskIds',json(?3)) WHERE message_id=?1",
            params![text_of(&delivery, "messageId"), body, json!(ids).to_string()])?;
        show_wake(tx, &parent, text_of(&delivery, "messageId"), at)?;
        tx.execute(
            "UPDATE native_provider_jobs SET prompt=?2 WHERE run_id=?1",
            params![rid, context::provider_text(&body, &[])],
        )?;
        run["delegatedCompletion"]["delivery"]["taskIds"] = json!(ids);
    }
    save_parent_run(tx, &parent, &run, at)
}

/// Node's `disposeDelegatedCompletionCohort`: an interrupted turn is not woken by its tasks'
/// results. `run` limits it to that turn's tasks; a Stop passes none.
pub(super) fn drop_wakes(
    tx: &Transaction,
    thread: &str,
    run: Option<&str>,
    at: &str,
) -> Result<()> {
    for mut task in rows(
        tx,
        "SELECT payload_json FROM orchestration_v2_projection_subagents
         WHERE thread_id=?1 AND origin='app_owned' AND run_id IS NOT NULL AND (?2 IS NULL OR run_id=?2)
           AND coalesce(completion_delivery_state,'') NOT IN ('acknowledged','delivered','disposed')",
        params![thread, run],
    )? {
        withdraw(tx, &mut task, "disposed", at)?;
    }
    Ok(())
}

/// The first non-empty line, cut as Node's `subagentThreadTitle` cuts it.
pub(super) fn child_title(parent: &str, title: Option<&str>, task: &str, ordinal: i64) -> String {
    let Some(detail) = title
        .or(Some(task))
        .map(str::trim)
        .filter(|detail| !detail.is_empty())
    else {
        return format!("{parent} subagent {ordinal}");
    };
    if detail.encode_utf16().count() <= 72 {
        return detail.to_owned();
    }
    let mut units = 0;
    let head: String = detail
        .chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= 69
        })
        .collect();
    format!("{head}...")
}

pub(crate) fn delegate_task(dir: &Path, principal: &McpPrincipal, args: &Value) -> Outcome<Value> {
    only(
        args,
        &[
            "task",
            "target",
            "title",
            "role",
            "isolation",
            "mode",
            "timeoutMs",
            "clientRequestId",
            "runtimeMode",
            "interactionMode",
        ],
        "the arguments",
    )?;
    let task_text = text(&args["task"], "task", 120_000)?.ok_or_else(|| invalid("Missing task"))?;
    let title = text(&args["title"], "title", 512)?
        .and_then(|title| title.lines().map(str::trim).find(|l| !l.is_empty()));
    let waiting = match args["mode"].as_str() {
        None | Some("async") => false,
        Some("wait") => true,
        Some(_) => return Err(invalid("Invalid mode")),
    };
    let isolated = match args["isolation"].as_str() {
        None | Some("shared") => false,
        Some("worktree") => true,
        Some(_) => return Err(invalid("Invalid isolation")),
    };
    let mode_arg = |key: &str| -> Outcome<Option<&str>> {
        Ok(text(&args[key], key, 64)?.filter(|mode| *mode != "inherit"))
    };
    let Scope { thread } = scope(principal, "delegate_task")?;
    // Some providers send the whole target object as JSON text.
    let target = match args["target"].as_str() {
        Some(raw) => serde_json::from_str(raw).map_err(|_| invalid("Invalid target"))?,
        None => args["target"].clone(),
    };
    let key =
        text(&args["clientRequestId"], "clientRequestId", 256)?.map_or_else(id, str::to_owned);
    let suffix = format!(
        "{}:{}",
        principal.session_id.replace(':', "%3A"),
        key.replace(':', "%3A")
    );
    let task_id = format!("node:delegated-task:{suffix}");
    let mut db = open(dir).map_err(broken)?;
    let new = task_record(&db, thread, &task_id)
        .map_err(broken)?
        .is_none();
    let environment = crate::mcp_server::forward::target(dir, &target).map_err(invalid)?;
    if new && let Some(environment) = &environment {
        // A worktree there would branch from a commit the other side may not have.
        if isolated {
            return Err(invalid(
                "A task in a linked environment runs in that project's checkout; isolation \"worktree\" is not supported there. Omit isolation, or use t3_thread_launch with environmentId and a worktree workspaceStrategy.",
            ));
        }
        let request = remote::Request {
            target: &target,
            task_id: &task_id,
            suffix: &suffix,
            key: &key,
            task: task_text,
            title,
            waiting,
            runtime: mode_arg("runtimeMode")?,
            interaction: mode_arg("interactionMode")?,
        };
        remote::delegate(dir, principal, thread, environment, request)?;
    } else if new {
        let Caller {
            record,
            run,
            run_record,
            ..
        } = caller(&db, &principal.session_id, thread).map_err(|(code, message)| match code {
            "parent_not_active" => (
                code,
                "Delegated tasks require an active run owned by this MCP provider session.".into(),
            ),
            _ => (code, message),
        })?;
        if target["projectId"]
            .as_str()
            .is_some_and(|project| Some(project) != record["projectId"].as_str())
        {
            return Err(invalid(
                "A local task runs in this thread's project. Omit target.projectId, or pass target.environmentId to run it in that environment's project.",
            ));
        }
        let settings = settings(dir).map_err(broken)?;
        let mut providers = create_threads::snapshot(dir);
        let (selection, supported) =
            create_threads::resolve_target(dir, &record, &mut providers, &settings, &target)?;
        let parent_runtime = text_of(&record, "runtimeMode");
        let runtime = create_threads::runtime_mode(
            parent_runtime,
            mode_arg("runtimeMode")?,
            &supported,
            text_of(&selection, "instanceId"),
        )?;
        let parent_interaction = record["interactionMode"].as_str().unwrap_or("default");
        let interaction = mode_arg("interactionMode")?.unwrap_or(parent_interaction);
        if interaction == "default" && parent_interaction == "plan" {
            return Err((
                "interaction_mode_escalation_denied",
                "Child interaction mode default is broader than parent mode plan.".into(),
            ));
        }
        let rank = |mode: &str| super::rank(mode).map_err(|error| invalid(error.to_string()));
        let ceiling = if rank(parent_runtime)? < rank(&principal.runtime_mode_ceiling)? {
            parent_runtime
        } else {
            principal.runtime_mode_ceiling.as_str()
        };
        let strategy = isolated.then(|| child_strategy(&db, &record)).transpose()?;
        let plain = strategy
            .as_ref()
            .is_some_and(|strategy| strategy.get("startFromOrigin").is_none());
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(broken)?;
        let spawn = Spawn {
            thread,
            record: &record,
            run: &run,
            run_record: &run_record,
            suffix: &suffix,
            task: task_text,
            title,
            selection,
            runtime: &runtime,
            interaction,
            waiting,
            strategy,
        };
        let launch = spawn_task(&tx, dir, principal, ceiling, spawn).map_err(|error| {
            if plain {
                invalid(format!(
                    "{error} Use isolation \"shared\" to work in the parent's folder."
                ))
            } else {
                broken(error)
            }
        })?;
        tx.commit().map_err(broken)?;
        launch.keep(dir);
        worker::notify();
        publish_projection(&format!("thread:delegated-task:{suffix}"));
        publish_projection(thread);
    }
    if !waiting {
        return read_task(dir, thread, &task_id, true, false);
    }
    let timeout = args["timeoutMs"]
        .as_f64()
        .map_or(30_000, |ms| ms.clamp(1.0, 45_000.0) as u64);
    let deadline = std::time::Instant::now() + Duration::from_millis(timeout);
    let mut epoch = worker::settled_epoch();
    loop {
        let read = read_task(dir, thread, &task_id, false, false)?;
        let ended = read["workState"] == "result_available"
            || read["hasPendingQuestion"] == true
            || !read["pendingApproval"].is_null();
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if ended || left.is_zero() {
            break;
        }
        worker::wait_settled(&mut epoch, left.min(Duration::from_millis(500)));
    }
    let result = read_task(dir, thread, &task_id, true, false)?;
    if result["workState"] == "result_available" {
        return Ok(result);
    }
    // The wait ended first, so the later result has to wake the parent.
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(broken)?;
    let at = now();
    if let Some(mut task) = task_record(&tx, thread, &task_id).map_err(broken)? {
        task["completionWake"] = "always".into();
        save_task(&tx, &task, &at).map_err(broken)?;
    }
    tx.commit().map_err(broken)?;
    let timed_out = result["hasPendingQuestion"] != true && result["pendingApproval"].is_null();
    read_task(dir, thread, &task_id, true, timed_out)
}

/// Node's workspace strategy for an isolated child: a new checkout from the parent's commit, or
/// in a plain folder, from the repositories the parent works in.
fn child_strategy(db: &Connection, record: &Value) -> Outcome<Value> {
    let (title, root): (String, String) = db
        .query_row(
            "SELECT title,workspace_root FROM projection_projects WHERE project_id=?1",
            [text_of(record, "projectId")],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(broken)?;
    let parent = record["worktreePath"].as_str();
    let branch = record["branch"].as_str();
    if resolve_workspace_strategy(&json!({"type":"worktree"}), &root)["type"] == "root" {
        // A plain folder has no commit of its own: each repository starts from the parent's
        // branch where it has it, and `HEAD` leaves it on its default branch.
        let mut strategy = json!({"type":"worktree","baseRef":branch.unwrap_or("HEAD")});
        let task_folder: Option<String> = match parent {
            Some(path) => db
                .query_row(
                    "SELECT repositories_json FROM task_folders WHERE root=?1",
                    [path],
                    |row| row.get(0),
                )
                .optional()
                .map_err(broken)?,
            None => None,
        };
        if let Some(stored) = task_folder {
            let stored: Vec<Value> = serde_json::from_str(&stored).map_err(broken)?;
            strategy["repositories"] = stored
                .iter()
                .map(|repository| json!({"path":repository["repositoryPath"]}))
                .collect();
        }
        return Ok(strategy);
    }
    let root = Path::new(&root);
    let commit = launch_worktree::revision(parent.map_or(root, Path::new), "HEAD")
        .map_err(|_| invalid("Unable to resolve the parent checkout commit."))?;
    // The child checkout is created from the project root, so a parent checkout in another
    // repository would hand it a commit it cannot find.
    if parent.is_some() && launch_worktree::revision(root, &commit).is_err() {
        return Err(invalid(format!(
            "Isolation \"worktree\" creates the child checkout in project \"{title}\" ({}), which does not contain the parent checkout's commit. Use isolation \"shared\" to work in the parent's checkout.",
            root.display()
        )));
    }
    // Other repositories can only match a branch name, so name the parent's branch when it
    // still points at the parent's commit.
    let named = branch.filter(|branch| {
        launch_worktree::revision(root, &format!("refs/heads/{branch}"))
            .is_ok_and(|tip| tip == commit)
    });
    Ok(json!({"type":"worktree","baseRef":named.unwrap_or(&commit),"startFromOrigin":false}))
}

struct Spawn<'a> {
    thread: &'a str,
    record: &'a Value,
    run: &'a str,
    run_record: &'a Value,
    suffix: &'a str,
    task: &'a str,
    title: Option<&'a str>,
    selection: Value,
    runtime: &'a str,
    interaction: &'a str,
    waiting: bool,
    /// Set for a child in its own checkout.
    strategy: Option<Value>,
}

/// Node's `delegated_task.request`: the task's rows on the parent, and a child thread running it.
fn spawn_task(
    tx: &Transaction,
    dir: &Path,
    principal: &McpPrincipal,
    ceiling: &str,
    spawn: Spawn,
) -> Result<setup_script::Launch> {
    let at = now();
    let task_id = format!("node:delegated-task:{}", spawn.suffix);
    let child_id = format!("thread:delegated-task:{}", spawn.suffix);
    let mid = format!("message:delegated-task:{}", spawn.suffix);
    let item_id = format!("turn-item:delegated-task:{}", spawn.suffix);
    let ordinal: i64 = tx.query_row(
        "SELECT count(*)+1 FROM orchestration_v2_projection_subagents WHERE thread_id=?1",
        [spawn.thread],
        |row| row.get(0),
    )?;
    let parent_title = text_of(spawn.record, "title");
    let title = child_title(parent_title, spawn.title, spawn.task, ordinal);
    let project = text_of(spawn.record, "projectId");
    let launch = json!({"projectId":project,"title":title,"modelSelection":spawn.selection,
        "runtimeMode":spawn.runtime,"interactionMode":spawn.interaction,"message":spawn.task});
    let PreparedSubmission::New(plan) = prepare_submission(
        tx,
        dir,
        "t3_thread_launch",
        &launch,
        &principal.scopes,
        ceiling,
        principal.plan_only,
        None,
        false,
    )?
    else {
        return Err("Unexpected replay".into());
    };
    let selection = plan.selection;
    let mut launch = setup_script::Launch::default();
    let mut setup = None;
    let (mut branch, mut worktree) = (
        spawn.record["branch"].clone(),
        spawn.record["worktreePath"].clone(),
    );
    if let Some(strategy) = &spawn.strategy {
        let root: String = tx.query_row(
            "SELECT workspace_root FROM projection_projects WHERE project_id=?1",
            [project],
            |row| row.get(0),
        )?;
        let asked = launch_worktree::asked(
            tx,
            dir,
            Some(principal),
            None,
            &plan.mode,
            spawn.interaction,
        )?;
        launch.tracked = Some(child_id.clone());
        let checkout = launch_worktree::Checkout::create(
            tx,
            dir,
            &child_id,
            project,
            Path::new(&root),
            strategy,
            false,
            asked,
            &|| true,
        )?;
        let (path, made) = checkout.location();
        // An agent below full access doesn't run the project's own commands, as in Node.
        if ceiling == "full-access" {
            setup = setup_script::plan(tx, dir, project, &child_id, path, true)?;
        }
        branch = made.into();
        worktree = path.to_string_lossy().into();
        launch.checkout = Some(checkout);
    }
    let mut child = json!({"id":child_id,"projectId":project,"title":title,
        "providerInstanceId":selection["instanceId"],"modelSelection":selection,
        "runtimeMode":plan.mode,"interactionMode":spawn.interaction,"createdBy":"agent","creationSource":"mcp",
        "branch":branch,"worktreePath":worktree,"activeProviderThreadId":null,
        "lineage":{"parentThreadId":spawn.thread,"relationshipToParent":"subagent",
            "rootThreadId":spawn.record["lineage"]["rootThreadId"].as_str().unwrap_or(spawn.thread)},
        "forkedFrom":{"type":"node","nodeId":task_id},"createdAt":at,"updatedAt":at,"archivedAt":null,
        "settledOverride":null,"settledAt":null,"lastVisitedAt":null,"deletedAt":null});
    for inherited in ["toolOverrides", "linkOrigin"] {
        if !spawn.record[inherited].is_null() {
            child[inherited] = spawn.record[inherited].clone();
        }
    }
    projection::insert_thread(tx, &child, plan.provider, &at)?;
    let root = &spawn.run_record["rootNodeId"];
    save_node(
        tx,
        &json!({"id":task_id,"threadId":spawn.thread,"runId":spawn.run,"parentNodeId":root,"rootNodeId":root,
        "kind":"subagent","status":"running","countsForRun":false,"providerThreadId":null,"providerTurnId":null,
        "nativeItemRef":null,"runtimeRequestId":null,"checkpointScopeId":null,"startedAt":at,"completedAt":null}),
        &at,
    )?;
    let task = json!({"id":task_id,"threadId":spawn.thread,"runId":spawn.run,"parentNodeId":root,"origin":"app_owned",
        "createdBy":"agent","driver":plan.provider,"providerInstanceId":selection["instanceId"],"providerThreadId":null,
        "childThreadId":child_id,"nativeTaskRef":null,"prompt":spawn.task,"title":spawn.title,"model":selection["model"],
        "modelSelection":selection,"completionWake":if spawn.waiting { "settled_only" } else { "always" },
        "status":"running","result":null,"startedAt":at,"completedAt":null,"updatedAt":at});
    save_task(tx, &task, &at)?;
    let item_ordinal: i64 = tx.query_row(
        "SELECT coalesce(max(ordinal),0)+1 FROM orchestration_v2_projection_turn_items WHERE thread_id=?1",
        [spawn.thread], |row| row.get(0))?;
    save_item(
        tx,
        &json!({"id":item_id,"threadId":spawn.thread,"runId":spawn.run,"nodeId":task_id,
        "providerThreadId":spawn.run_record["providerThreadId"],"providerTurnId":null,"nativeItemRef":null,
        "parentItemId":null,"ordinal":item_ordinal,"status":"running","title":spawn.title.unwrap_or(&title),
        "startedAt":at,"completedAt":null,"updatedAt":at,"type":"subagent","subagentId":task_id,"origin":"app_owned",
        "driver":plan.provider,"providerInstanceId":selection["instanceId"],"childThreadId":child_id,
        "prompt":spawn.task,"result":null}),
        &at,
    )?;
    let rid = id();
    let status = if worker::is_load_gated() {
        "queued"
    } else {
        "preparing"
    };
    tx.execute(
        "INSERT OR IGNORE INTO native_provider_threads(thread_id) VALUES (?1)",
        [&child_id],
    )?;
    projection::create_run(
        tx,
        &child_id,
        &rid,
        &mid,
        &selection,
        plan.provider,
        status,
        false,
        None,
        &at,
    )?;
    projection::message(
        tx,
        &child_id,
        &rid,
        &mid,
        "user",
        "mcp",
        spawn.task,
        &[],
        None,
        None,
        Some(Some(spawn.thread)),
        &at,
    )?;
    tx.execute(
        "INSERT INTO native_provider_jobs(run_id,thread_id,project_id,selection,mode,prompt,state) VALUES (?1,?2,?3,?4,?5,?6,'queued')",
        params![rid, child_id, project, selection.to_string(), plan.mode, context::provider_text(spawn.task, &[])])?;
    let mut transfer = json!({"id":format!("context-transfer:subagent-spawn:{rid}"),"type":"subagent_spawn",
        "sourceThreadId":spawn.thread,"targetThreadId":child_id,
        "sourcePoint":{"threadId":spawn.thread,"runId":spawn.run,"turnItemId":item_id},"basePoint":null,
        "sourceProviderInstanceId":spawn.run_record["providerInstanceId"],"targetProviderInstanceId":selection["instanceId"],
        "targetRunId":rid,"status":"consumed","resolution":null,"createdBy":"agent","error":null,
        "createdAt":at,"updatedAt":at,"consumedAt":at});
    merge_back::save(tx, &mut transfer, &at, "context-transfer.created")?;
    if let Some(setup) = setup.as_mut() {
        setup.hold(tx, &rid)?;
    }
    launch.ready(setup)?;
    Ok(launch)
}

pub(crate) fn task_status(dir: &Path, principal: &McpPrincipal, args: &Value) -> Outcome<Value> {
    only(args, &["taskId"], "the arguments")?;
    let task = text(&args["taskId"], "taskId", 1024)?.ok_or_else(|| invalid("Missing taskId"))?;
    let Scope { thread } = scope(principal, "task_status")?;
    read_task(dir, thread, task, true, false)
}

fn latest_run(db: &Connection, thread: &str) -> Result<Option<String>> {
    Ok(db.query_row(
        "SELECT run_id FROM orchestration_v2_projection_runs WHERE thread_id=?1 ORDER BY ordinal DESC LIMIT 1",
        [thread], |row| row.get(0),
    ).optional()?)
}

/// Stops the child's runs, then its own tasks' children.
pub(super) fn stop_child(
    tx: &Transaction,
    child: &str,
    depth: u8,
    reason: &str,
    at: &str,
    touched: &mut Vec<String>,
) -> Result<()> {
    let runs = tx.prepare(&format!("SELECT run_id,status FROM orchestration_v2_projection_runs WHERE thread_id=?1 AND status IN {LIVE} ORDER BY ordinal DESC"))?
        .query_map([child], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    // A child whose turn has ended still records the Stop, read before its tasks are ended.
    if runs.iter().all(|(_, status)| status == "queued") {
        match control::delegating_run(tx, child)? {
            Some(run) => {
                projection::status(tx, &run, "interrupted", at)?;
                control::request_interrupt(tx, child, &run, Some(reason), at)?;
            }
            None => control::mark_stopped(tx, child, Some(reason), at)?,
        }
    }
    for (run, status) in runs {
        if status == "queued" {
            tx.execute("UPDATE native_provider_jobs SET state='cancelled' WHERE run_id=?1 AND state='queued'", [&run])?;
            projection::status(tx, &run, "cancelled", at)?;
        } else {
            control::interrupt_run(tx, child, &run, at)?;
            control::request_interrupt(tx, child, &run, Some(reason), at)?;
        }
    }
    touched.push(child.to_owned());
    remote::stop_all(tx, child, Some(reason), at)?;
    for mut task in rows(tx, "SELECT payload_json FROM orchestration_v2_projection_subagents WHERE thread_id=?1
        AND origin='app_owned' AND child_thread_id IS NOT NULL AND status IN ('idle','pending','running','waiting')", [child])?
    {
        let grandchild = text_of(&task, "childThreadId").to_owned();
        task["cancelledRunId"] = latest_run(tx, &grandchild)?.into();
        delivery_state(tx, &mut task, "disposed", at)?;
        if depth < 16 {
            stop_child(tx, &grandchild, depth + 1, reason, at, touched)?;
        }
    }
    Ok(())
}

pub(crate) fn task_cancel(dir: &Path, principal: &McpPrincipal, args: &Value) -> Outcome<Value> {
    only(
        args,
        &["taskId", "reason", "clientRequestId"],
        "the arguments",
    )?;
    let task_id =
        text(&args["taskId"], "taskId", 1024)?.ok_or_else(|| invalid("Missing taskId"))?;
    let Scope { thread } = scope(principal, "task_cancel")?;
    sweep(dir).map_err(broken)?;
    let mut db = open(dir).map_err(broken)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(broken)?;
    let at = now();
    let mut task = task_record(&tx, thread, task_id)
        .map_err(broken)?
        .ok_or_else(|| not_found(task_id))?;
    let status = text_of(&task, "status").to_owned();
    if task["childThreadId"].is_null() && task["remoteChild"].is_object() {
        let done = terminal(&status);
        let reason = args["reason"].as_str();
        if !done {
            let result = match reason {
                Some(reason) => format!("Cancelled: {reason}"),
                None => "Cancelled.".to_owned(),
            };
            remote::end_here(&tx, &mut task, "cancelled", &result, &at).map_err(broken)?;
        }
        // Unlike a task here, Node still wakes the parent with how a linked task was cancelled.
        tx.commit().map_err(broken)?;
        publish_projection(thread);
        // One try now; a machine that is down is retried by the task's stopper.
        if let Err(error) = remote::cancel(dir, thread, task_id, reason, done) {
            eprintln!("stopping delegated task {task_id}: {error}");
        }
        sweep(dir).map_err(broken)?;
        return Ok(
            json!({"taskId":task_id,"status":if done { status.as_str() } else { "cancel_requested" }}),
        );
    }
    let child = task["childThreadId"]
        .as_str()
        .ok_or_else(|| not_found(task_id))?
        .to_owned();
    let done = terminal(&status);
    let mut touched = vec![thread.to_owned()];
    if !done {
        task["cancelledRunId"] = latest_run(&tx, &child).map_err(broken)?.into();
        let reason = control::agent_stop_reason(args["reason"].as_str());
        stop_child(&tx, &child, 0, &reason, &at, &mut touched).map_err(broken)?;
        task["cancelReason"] = reason.into();
    }
    if task["completionDelivery"]["state"] != "disposed" {
        withdraw(&tx, &mut task, "disposed", &at).map_err(broken)?;
    }
    tx.commit().map_err(broken)?;
    for thread in &touched {
        publish_projection(thread);
    }
    worker::notify();
    sweep(dir).map_err(broken)?;
    Ok(json!({"taskId":task_id,"status":if done { status.as_str() } else { "cancel_requested" }}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wake_with_its_own_turn_is_delivered_when_that_turn_ends() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        crate::migrations::startup::standalone(&dir.join("statev2.sqlite"), |_| Ok(())).unwrap();
        let _workers = worker::prepare(dir, None).unwrap();
        let mut db = open(dir).unwrap();
        let at = now();
        let tx = db.transaction().unwrap();
        tx.execute("INSERT INTO projection_projects(project_id,title,workspace_root,scripts_json,created_at,updated_at,tracked_folders_json)
            VALUES('project','Project',?1,'[]',?2,?2,'[]')", params![dir.to_str(), at]).unwrap();
        let selection = json!({"instanceId":"codex","model":"gpt-5","options":[]});
        projection::create_thread(
            &tx, "parent", "project", "Thread", &selection, "codex", "approval-required",
            "default", "web", None, None, None, None, &at,
        )
        .unwrap();
        for (run, message, status) in [("spawning", "ask", "completed"), ("woken", "wake", "queued")] {
            projection::create_run(&tx, "parent", run, message, &selection, "codex", status, false, None, &at)
                .unwrap();
        }
        projection::message(&tx, "parent", "woken", "wake", "user", "server", "done", &[], None, None, None, &at)
            .unwrap();
        let claimed = || {
            let mut run = run_record(&tx, "spawning").unwrap().unwrap();
            run["delegatedCompletion"] = json!({"disposition":"open","nextGeneration":2,
                "delivery":{"generation":1,"messageId":"wake","taskIds":[]}});
            run
        };

        projection::status(&tx, "woken", "running", &at).unwrap();
        assert!(!accept(&tx, "parent", claimed(), &at).unwrap());
        projection::status(&tx, "woken", "completed", &at).unwrap();
        assert!(accept(&tx, "parent", claimed(), &at).unwrap());
    }

    #[test]
    fn a_result_says_which_model_ran_only_when_it_differs() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        crate::migrations::startup::standalone(&dir.join("statev2.sqlite"), |_| Ok(())).unwrap();
        let _workers = worker::prepare(dir, None).unwrap();
        let mut db = open(dir).unwrap();
        let at = now();
        let tx = db.transaction().unwrap();
        tx.execute("INSERT INTO projection_projects(project_id,title,workspace_root,scripts_json,created_at,updated_at,tracked_folders_json)
            VALUES('project','Project',?1,'[]',?2,?2,'[]')", params![dir.to_str(), at]).unwrap();
        let selection = json!({"instanceId":"codex","model":"gpt-5","options":[]});
        projection::create_thread(
            &tx, "child", "project", "Thread", &selection, "codex", "approval-required",
            "default", "web", None, None, None, None, &at,
        )
        .unwrap();
        projection::create_run(&tx, "child", "run", "ask", &selection, "codex", "running", false, None, &at)
            .unwrap();
        let native = provider_turn::start(&tx, "run", Provider::Codex, "codex", "session", &at).unwrap();
        let empty = "Child task completed without an assistant result.";
        assert_eq!(result_text(&tx, "run", "completed").unwrap(), empty);
        provider_turn::model(&tx, "run", &native, "gpt-5", &at).unwrap();
        assert_eq!(result_text(&tx, "run", "completed").unwrap(), empty);
        provider_turn::model(&tx, "run", &native, "gpt-5.4-mini", &at).unwrap();
        provider_turn::end(&tx, "run", "completed", &at, None).unwrap();
        assert_eq!(
            result_text(&tx, "run", "completed").unwrap(),
            format!("Requested model gpt-5; the provider reported running gpt-5.4-mini.\n\n{empty}")
        );
    }
}
