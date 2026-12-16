//! A Codex native subagent as Node's `CodexAdapterV2` projects it: a `provider_native` task and
//! timeline item on the parent, and a child thread that holds its prompt and replies.
use super::*;

fn active(status: &Value) -> bool {
    matches!(status.as_str(), Some("pending" | "running" | "waiting"))
}

fn record(tx: &Transaction, sql: &str, key: &str) -> Result<Option<Value>> {
    let raw: Option<String> = tx.query_row(sql, [key], |row| row.get(0)).optional()?;
    Ok(raw.map(|raw| serde_json::from_str(&raw)).transpose()?)
}

fn save_task(tx: &Transaction, task: &Value, at: &str) -> Result<()> {
    tx.execute(
        "INSERT INTO orchestration_v2_projection_subagents
         (subagent_id,thread_id,run_id,parent_node_id,provider,driver,provider_instance_id,provider_thread_id,
          child_thread_id,origin,status,started_at,completed_at,updated_at,completion_delivery_state,payload_json)
         VALUES (?1,?2,?3,?4,?5,?6,?5,?7,?8,'provider_native',?9,?10,?11,?12,NULL,?13)
         ON CONFLICT(subagent_id) DO UPDATE SET run_id=excluded.run_id,parent_node_id=excluded.parent_node_id,
           status=excluded.status,completed_at=excluded.completed_at,updated_at=excluded.updated_at,
           payload_json=excluded.payload_json",
        params![
            task["id"].as_str(), task["threadId"].as_str(), task["runId"].as_str(), task["parentNodeId"].as_str(),
            task["providerInstanceId"].as_str(), task["driver"].as_str(), task["providerThreadId"].as_str(),
            task["childThreadId"].as_str(), task["status"].as_str(), task["startedAt"].as_str(),
            task["completedAt"].as_str(), at, task.to_string()
        ],
    )?;
    projection::event(
        tx,
        task["threadId"].as_str().unwrap_or_default(),
        task["runId"].as_str(),
        "subagent.updated",
        task,
        at,
    )
}

fn save_node(tx: &Transaction, node: &Value, at: &str) -> Result<()> {
    tx.execute(
        "INSERT INTO orchestration_v2_projection_nodes(node_id,thread_id,run_id,root_node_id,kind,status,started_at,completed_at,payload_json)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9) ON CONFLICT(node_id) DO UPDATE SET status=excluded.status,started_at=excluded.started_at,
           completed_at=excluded.completed_at,payload_json=excluded.payload_json",
        params![node["id"].as_str(), node["threadId"].as_str(), node["runId"].as_str(), node["rootNodeId"].as_str(),
            node["kind"].as_str(), node["status"].as_str(), node["startedAt"].as_str(), node["completedAt"].as_str(),
            node.to_string()],
    )?;
    projection::event(
        tx,
        node["threadId"].as_str().unwrap_or_default(),
        node["runId"].as_str(),
        "node.updated",
        node,
        at,
    )
}

fn save_item(tx: &Transaction, item: &Value, at: &str) -> Result<()> {
    tx.execute(
        "INSERT INTO orchestration_v2_projection_turn_items(turn_item_id,thread_id,run_id,node_id,ordinal,type,status,updated_at,payload_json)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9) ON CONFLICT(turn_item_id) DO UPDATE SET status=excluded.status,
           run_id=excluded.run_id,updated_at=excluded.updated_at,payload_json=excluded.payload_json",
        params![item["id"].as_str(), item["threadId"].as_str(), item["runId"].as_str(), item["nodeId"].as_str(),
            item["ordinal"].as_i64(), item["type"].as_str(), item["status"].as_str(), at, item.to_string()],
    )?;
    projection::event(
        tx,
        item["threadId"].as_str().unwrap_or_default(),
        item["runId"].as_str(),
        "turn-item.updated",
        item,
        at,
    )
}

fn next_ordinal(tx: &Transaction, thread: &str) -> Result<i64> {
    Ok(tx.query_row(
        "SELECT coalesce(max(ordinal),0)+1 FROM orchestration_v2_projection_turn_items WHERE thread_id=?1",
        [thread], |row| row.get(0))?)
}

pub(super) fn context(tx: &Transaction, task: &Value) -> Result<(String, Option<String>)> {
    let current: Option<(String, String)> = tx.query_row(
        "SELECT node_id,provider_turn_id FROM orchestration_v2_projection_provider_turns WHERE provider_thread_id=?1 ORDER BY ordinal DESC LIMIT 1",
        [task["providerThreadId"].as_str()], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    Ok(match current {
        Some((root, turn)) => (root, Some(turn)),
        None => (format!("{}:thread-root", task["id"].as_str().unwrap_or_default()), None),
    })
}

fn start_turn(tx: &Transaction, task: &Value, native: &str, at: &str) -> Result<bool> {
    let thread = task["providerThreadId"].as_str().unwrap_or_default();
    let child = task["childThreadId"].as_str().unwrap_or_default();
    let turn = format!("{thread}:native-turn:{native}");
    if record(tx, "SELECT payload_json FROM orchestration_v2_projection_provider_turns WHERE provider_turn_id=?1", &turn)?.is_some() {
        return Ok(false);
    }
    let ordinal: i64 = tx.query_row("SELECT coalesce(max(ordinal),0)+1 FROM orchestration_v2_projection_provider_turns WHERE provider_thread_id=?1", [thread], |r| r.get(0))?;
    let root = if ordinal == 1 { format!("{}:thread-root", task["id"].as_str().unwrap_or_default()) } else { format!("node:{turn}") };
    let payload = json!({"id":turn,"providerThreadId":thread,"nodeId":root,"runAttemptId":null,
        "nativeTurnRef":{"driver":"codex","nativeId":native,"strength":"strong"},"ordinal":ordinal,
        "status":"running","startedAt":at,"completedAt":null});
    tx.execute("INSERT INTO orchestration_v2_projection_provider_turns(provider_turn_id,thread_id,provider_thread_id,node_id,run_attempt_id,ordinal,status,started_at,completed_at,payload_json) VALUES (?1,?2,?3,?4,NULL,?5,'running',?6,NULL,?7)",
        params![turn, child, thread, root, ordinal, at, payload.to_string()])?;
    projection::event(tx, child, None, "provider-turn.updated", &payload, at)?;
    save_node(tx, &json!({"id":root,"threadId":child,"runId":null,"parentNodeId":null,"rootNodeId":root,
        "kind":"root_turn","status":"running","countsForRun":false,"providerThreadId":thread,"providerTurnId":turn,
        "nativeItemRef":null,"runtimeRequestId":null,"checkpointScopeId":null,"startedAt":at,"completedAt":null}), at)?;
    Ok(true)
}

/// A message in the child thread, which has no run of its own.
fn message(
    tx: &Transaction,
    task: &Value,
    native_item: &str,
    role: &str,
    text: &str,
    streaming: bool,
    at: &str,
) -> Result<()> {
    let child = task["childThreadId"].as_str().unwrap_or_default();
    let (node, turn) = context(tx, task)?;
    let task_id = turn.as_deref().unwrap_or_else(|| task["id"].as_str().unwrap_or_default());
    let mid = format!("message:{task_id}:native-item:{native_item}");
    let item_id = format!("turn-item:{task_id}:native-item:{native_item}");
    let user = role == "user";
    let previous = record(tx, "SELECT payload_json FROM orchestration_v2_projection_messages WHERE message_id=?1", &mid)?;
    if streaming && previous.as_ref().is_some_and(|message| message["streaming"] == false) {
        return Ok(());
    }
    let text = if streaming {
        format!("{}{text}", previous.as_ref().and_then(|message| message["text"].as_str()).unwrap_or_default())
    } else if text.is_empty() {
        previous.as_ref().and_then(|message| message["text"].as_str()).unwrap_or_default().to_owned()
    } else {
        text.to_owned()
    };
    let started = previous.as_ref().and_then(|message| message["createdAt"].as_str()).unwrap_or(at);
    let mut message = json!({"id":mid,"threadId":child,"runId":null,"nodeId":node,"role":role,"text":text,
        "attachments":[],"streaming":streaming,"createdBy":"agent","creationSource":"provider",
        "createdAt":started,"updatedAt":at});
    if user {
        message["senderThreadId"] = task["threadId"].clone();
    }
    tx.execute("INSERT INTO orchestration_v2_projection_messages(message_id,thread_id,run_id,node_id,role,streaming,created_at,updated_at,payload_json,search_text)
        VALUES (?1,?2,NULL,?3,?4,?8,?9,?5,?6,?7) ON CONFLICT(message_id) DO UPDATE SET updated_at=excluded.updated_at,
        streaming=excluded.streaming,payload_json=excluded.payload_json,search_text=excluded.search_text",
        params![mid, child, node, role, at, message.to_string(), text, streaming, started])?;
    projection::event(tx, child, None, "message.updated", &message, at)?;
    let previous: Option<i64> = tx
        .query_row(
            "SELECT ordinal FROM orchestration_v2_projection_turn_items WHERE turn_item_id=?1",
            [&item_id],
            |row| row.get(0),
        )
        .optional()?;
    let ordinal = match previous {
        Some(ordinal) => ordinal,
        None => next_ordinal(tx, child)?,
    };
    let mut item = json!({"id":item_id,"threadId":child,"runId":null,"nodeId":node,
        "providerThreadId":task["providerThreadId"],"providerTurnId":turn,"nativeItemRef":
        {"driver":"codex","nativeId":native_item,"strength":"strong"},"parentItemId":null,"ordinal":ordinal,
        "type":if user { "user_message" } else { "assistant_message" },"status":if streaming { "running" } else { "completed" },"title":null,
        "startedAt":started,"completedAt":if streaming { Value::Null } else { json!(at) },"updatedAt":at,"messageId":mid,"text":text});
    if user {
        item["inputIntent"] = "turn_start".into();
        item["attachments"] = json!([]);
        item["createdBy"] = "agent".into();
        item["creationSource"] = "provider".into();
        item["senderThreadId"] = task["threadId"].clone();
    } else {
        item["streaming"] = streaming.into();
    }
    save_item(tx, &item, at)
}

/// Writes the task's status to its timeline item, parent node, child root and provider thread.
fn save_state(tx: &Transaction, task: &Value, at: &str) -> Result<()> {
    let (child_root, turn) = context(tx, task)?;
    if !active(&task["status"]) {
        let open: Vec<String> = tx.prepare(
            "SELECT json_extract(payload_json,'$.nativeItemRef.nativeId') FROM orchestration_v2_projection_turn_items
             WHERE thread_id=?1 AND node_id=?2 AND type='assistant_message' AND status='running'")?
            .query_map(params![task["childThreadId"].as_str(), child_root], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for native_item in open {
            message(tx, task, &native_item, "assistant", "", false, at)?;
        }
    }
    if let Some(turn) = turn {
        if !active(&task["status"]) {
            let open: Vec<String> = tx.prepare("SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE thread_id=?1 AND json_extract(payload_json,'$.providerTurnId')=?2 AND status IN ('pending','running','waiting')")?
                .query_map(params![task["childThreadId"].as_str(), turn], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
            for raw in open {
                let mut item: Value = serde_json::from_str(&raw)?;
                item["status"] = task["status"].clone();
                item["completedAt"] = task["completedAt"].clone();
                item["updatedAt"] = at.into();
                if item.get("streaming").is_some() { item["streaming"] = false.into(); }
                if let Some(mut node) = record(tx, "SELECT payload_json FROM orchestration_v2_projection_nodes WHERE node_id=?1", item["nodeId"].as_str().unwrap_or_default())? {
                    node["status"] = task["status"].clone();
                    node["completedAt"] = task["completedAt"].clone();
                    save_node(tx, &node, at)?;
                }
                save_item(tx, &item, at)?;
            }
        }
        let mut payload = record(tx, "SELECT payload_json FROM orchestration_v2_projection_provider_turns WHERE provider_turn_id=?1", &turn)?.unwrap();
        payload["status"] = task["status"].clone();
        payload["completedAt"] = task["completedAt"].clone();
        tx.execute("UPDATE orchestration_v2_projection_provider_turns SET status=?2,completed_at=?3,payload_json=?4 WHERE provider_turn_id=?1",
            params![turn, task["status"].as_str(), task["completedAt"].as_str(), payload.to_string()])?;
        projection::event(tx, task["childThreadId"].as_str().unwrap_or_default(), None, "provider-turn.updated", &payload, at)?;
    }
    save_task(tx, task, at)?;
    let id = task["id"].as_str().unwrap_or_default();
    let node_status = if task["status"] == "pending" {
        json!("running")
    } else {
        task["status"].clone()
    };
    for node_id in [id.to_owned(), child_root] {
        if let Some(mut node) = record(
            tx,
            "SELECT payload_json FROM orchestration_v2_projection_nodes WHERE node_id=?1",
            &node_id,
        )? {
            node["status"] = node_status.clone();
            node["completedAt"] = task["completedAt"].clone();
            save_node(tx, &node, at)?;
        }
    }
    let item_id = id.replacen("node:", "turn-item:", 1);
    if let Some(mut item) = record(
        tx,
        "SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE turn_item_id=?1",
        &item_id,
    )? {
        for field in ["status", "result", "completedAt", "updatedAt", "runId"] {
            item[field] = task[field].clone();
        }
        save_item(tx, &item, at)?;
    }
    let thread = task["providerThreadId"].as_str().unwrap_or_default();
    if let Some(mut payload) = record(
        tx,
        "SELECT payload_json FROM orchestration_v2_projection_provider_threads WHERE provider_thread_id=?1",
        thread,
    )? {
        let status = if task["status"] == "running" {
            "active"
        } else {
            "idle"
        };
        payload["status"] = status.into();
        payload["updatedAt"] = at.into();
        tx.execute("UPDATE orchestration_v2_projection_provider_threads SET status=?2,updated_at=?3,payload_json=?4 WHERE provider_thread_id=?1",
            params![thread, status, at, payload.to_string()])?;
        projection::event(
            tx,
            task["childThreadId"].as_str().unwrap_or_default(),
            None,
            "provider-thread.updated",
            &payload,
            at,
        )?;
    }
    Ok(())
}

fn selection(instance: &Value, model: &str, effort: &Value, tier: &Value) -> Value {
    let options: Vec<Value> = [("reasoningEffort", effort), ("serviceTier", tier)]
        .into_iter()
        .filter_map(|(id, value)| {
            Some(json!({"id":id,"value":value.as_str().map(str::trim).filter(|v| !v.is_empty())?}))
        })
        .collect();
    let mut selection = json!({"instanceId":instance,"model":model});
    if !options.is_empty() {
        selection["options"] = options.into();
    }
    selection
}

fn owner_thread(root: &str, change: &Value) -> String {
    change["owners"].as_array().into_iter().flatten().filter_map(Value::as_str)
        .fold(root.to_owned(), |parent, child| format!("thread:subagent:{parent}:{child}"))
}

fn spawn(
    tx: &Transaction,
    rid: &str,
    native: &provider_turn::Native,
    child: &str,
    change: &Value,
    at: &str,
) -> Result<()> {
    let Some(item) = change["item"].as_str() else {
        return Ok(());
    };
    let (tid, run): (String, String) = tx.query_row(
        "SELECT thread_id,payload_json FROM orchestration_v2_projection_runs WHERE run_id=?1",
        [rid],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let mut run: Value = serde_json::from_str(&run)?;
    let owner = owner_thread(&tid, change);
    if owner != tid {
        let root: String = tx.query_row(
            "SELECT node_id FROM orchestration_v2_projection_nodes WHERE thread_id=?1 AND kind='root_turn' ORDER BY rowid DESC LIMIT 1",
            [&owner], |row| row.get(0))?;
        run["rootNodeId"] = root.into();
    }
    let projection_run = if owner == tid { json!(rid) } else { Value::Null };
    let tid = owner;
    let Some(parent) = record(
        tx,
        "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?1",
        &tid,
    )?
    else {
        return Ok(());
    };
    if change["owners"].as_array().is_some_and(|owners| !owners.is_empty()) {
        run["modelSelection"] = parent["modelSelection"].clone();
    }
    let ordinal: i64 = tx.query_row(
        "SELECT count(*)+1 FROM orchestration_v2_projection_subagents WHERE thread_id=?1 AND run_id=?2",
        params![tid, rid], |row| row.get(0))?;
    let child_thread = format!("thread:subagent:{tid}:{child}");
    let task_id = format!("node:provider:codex:{tid}:native-item:{item}");
    let provider_thread = format!("provider-thread:provider:codex:{tid}:native-thread:{child}");
    let prompt = change["prompt"].as_str().unwrap_or("");
    let title = change["title"].as_str();
    let thread_title = delegation::child_title(
        parent["title"].as_str().unwrap_or(""),
        title,
        prompt,
        ordinal,
    );
    let instance = run["providerInstanceId"].clone();
    let reported = change["model"]
        .as_str()
        .map(|model| selection(&instance, model, &change["effort"], &change["tier"]));
    // A child's effort can differ from the parent's. Until Codex reports it, show none.
    let model_selection = reported.clone().unwrap_or_else(|| {
        let mut inherited = run["modelSelection"].clone();
        if let Some(options) = inherited["options"].as_array_mut() {
            options.retain(|option| option["id"] != "reasoningEffort");
        }
        inherited
    });
    let mut thread = parent.clone();
    for (key, value) in [
        ("id", json!(child_thread)),
        ("title", json!(thread_title)),
        ("createdBy", json!("agent")),
        ("creationSource", json!("provider")),
        ("providerInstanceId", instance.clone()),
        ("modelSelection", model_selection),
        ("activeProviderThreadId", json!(provider_thread)),
        (
            "lineage",
            json!({"parentThreadId":tid,"relationshipToParent":"subagent",
            "rootThreadId":parent["lineage"]["rootThreadId"].as_str().unwrap_or(&tid)}),
        ),
        ("forkedFrom", json!({"type":"node","nodeId":task_id})),
        ("createdAt", json!(at)),
        ("updatedAt", json!(at)),
    ] {
        thread[key] = value;
    }
    for key in [
        "archivedAt",
        "settledOverride",
        "settledAt",
        "snoozedUntil",
        "snoozedAt",
        "pinnedAt",
        "pinOrderKey",
        "autoSettleDisabledAt",
        "guestShare",
        "lastVisitedAt",
        "deletedAt",
        "linkedPullRequest",
    ] {
        thread[key] = Value::Null;
    }
    thread["pullRequests"] = json!([]);
    if let Some(fields) = thread.as_object_mut() {
        for key in [
            "delegatedFrom",
            "historyOrigin",
            "titleRegeneration",
            "titleRenamed",
            "limitRecovery",
            "handoff",
        ] {
            fields.remove(key);
        }
    }
    projection::insert_thread(tx, &thread, "codex", at)?;

    let item_ref = |id: &Value| json!({"driver":"codex","nativeId":id,"strength":"strong"});
    let root = &run["rootNodeId"];
    save_node(
        tx,
        &json!({"id":task_id,"threadId":tid,"runId":projection_run,"parentNodeId":root,"rootNodeId":root,
        "kind":"subagent","status":"running","countsForRun":false,"providerThreadId":provider_thread,
        "providerTurnId":native.turn,"nativeItemRef":item_ref(&change["toolCall"]),"runtimeRequestId":null,
        "checkpointScopeId":null,"startedAt":at,"completedAt":null}),
        at,
    )?;
    let child_root = format!("{task_id}:thread-root");
    save_node(
        tx,
        &json!({"id":child_root,"threadId":child_thread,"runId":null,"parentNodeId":null,
        "rootNodeId":child_root,"kind":"root_turn","status":"running","countsForRun":false,
        "providerThreadId":provider_thread,"providerTurnId":null,"nativeItemRef":item_ref(&json!(item)),
        "runtimeRequestId":null,"checkpointScopeId":null,"startedAt":at,"completedAt":null}),
        at,
    )?;
    let native_thread = json!({"id":provider_thread,"driver":"codex","providerInstanceId":instance,
        "providerSessionId":null,"appThreadId":child_thread,"ownerNodeId":null,
        "nativeThreadRef":item_ref(&json!(child)),"nativeConversationHeadRef":null,"status":"active",
        "firstRunOrdinal":null,"lastRunOrdinal":null,"handoffIds":[],
        "forkedFrom":{"providerThreadId":native.thread,"providerTurnId":native.turn},
        "createdAt":at,"updatedAt":at});
    tx.execute("INSERT OR IGNORE INTO orchestration_v2_projection_provider_threads(provider_thread_id,thread_id,owner_node_id,provider,
            provider_session_id,status,first_run_ordinal,last_run_ordinal,updated_at,payload_json)
        VALUES (?1,?2,NULL,'codex',NULL,'active',NULL,NULL,?3,?4)",
        params![provider_thread, child_thread, at, native_thread.to_string()])?;
    projection::event(
        tx,
        &child_thread,
        None,
        "provider-thread.updated",
        &native_thread,
        at,
    )?;

    let mut task = json!({"id":task_id,"threadId":tid,"runId":projection_run,"parentNodeId":root,"origin":"provider_native",
        "createdBy":"agent","driver":"codex","providerInstanceId":instance,"providerThreadId":provider_thread,
        "childThreadId":child_thread,"nativeTaskRef":item_ref(&json!(item)),"prompt":prompt,"title":title,
        "model":change["model"],"status":"running","result":null,"startedAt":at,"completedAt":null,"updatedAt":at});
    if let Some(reported) = reported {
        task["modelSelection"] = reported;
    }
    save_task(tx, &task, at)?;
    let timeline = json!({"id":task_id.replacen("node:", "turn-item:", 1),"threadId":tid,"runId":projection_run,
        "nodeId":task_id,"providerThreadId":provider_thread,"providerTurnId":native.turn,
        "nativeItemRef":item_ref(&json!(item)),"parentItemId":null,"ordinal":next_ordinal(tx, &tid)?,
        "status":"running","title":title,"startedAt":at,"completedAt":null,"updatedAt":at,"type":"subagent",
        "subagentId":task_id,"origin":"provider_native","driver":"codex","providerInstanceId":instance,
        "childThreadId":child_thread,"prompt":prompt,"result":null});
    save_item(tx, &timeline, at)?;
    // Multi-agent v2 never says what it asked the child to do.
    if !prompt.is_empty() {
        message(tx, &task, &format!("{item}:prompt"), "user", prompt, false, at)?;
    }
    Ok(())
}

/// Applies one `Event::Subagent` of the parent run.
pub(super) fn apply(
    tx: &Transaction,
    rid: &str,
    native: &provider_turn::Native,
    change: &Value,
    at: &str,
) -> Result<()> {
    let Some(child) = change["thread"].as_str() else {
        return Ok(());
    };
    let tid: String = tx.query_row(
        "SELECT thread_id FROM orchestration_v2_projection_runs WHERE run_id=?1",
        [rid],
        |row| row.get(0),
    )?;
    let tid = owner_thread(&tid, change);
    let existing: Option<String> = tx
        .query_row(
            "SELECT payload_json FROM orchestration_v2_projection_subagents
         WHERE thread_id=?1 AND child_thread_id=?2 AND origin='provider_native'",
            params![tid, format!("thread:subagent:{tid}:{child}")],
            |row| row.get(0),
        )
        .optional()?;
    let Some(raw) = existing else {
        return if change["type"] == "spawn" {
            spawn(tx, rid, native, child, change, at)
        } else {
            Ok(())
        };
    };
    let mut task: Value = serde_json::from_str(&raw)?;
    match change["type"].as_str() {
        Some("model") => {
            let Some(model) = change["model"].as_str() else {
                return Ok(());
            };
            let mut next = selection(
                &task["providerInstanceId"],
                model,
                &change["effort"],
                &change["tier"],
            );
            if change["preserveOptions"] == true && task["modelSelection"]["options"].is_array() {
                next["options"] = task["modelSelection"]["options"].clone();
            }
            if task["modelSelection"] == next {
                return Ok(());
            }
            task["model"] = model.into();
            task["modelSelection"] = next;
            task["updatedAt"] = at.into();
            save_task(tx, &task, at)
        }
        Some("turn") => {
            if let Some(turn) = change["turn"].as_str().filter(|t| !t.is_empty()) {
                if !start_turn(tx, &task, turn, at)? { return Ok(()); }
            }
            task["status"] = "running".into();
            task["result"] = Value::Null;
            task["completedAt"] = Value::Null;
            task["updatedAt"] = at.into();
            task["runId"] = if change["owners"].as_array().is_some_and(|owners| !owners.is_empty()) { Value::Null } else { json!(rid) };
            if !task["runId"].is_null() {
                let root: String = tx.query_row(
                    "SELECT json_extract(payload_json,'$.rootNodeId') FROM orchestration_v2_projection_runs WHERE run_id=?1",
                    [rid], |row| row.get(0))?;
                task["parentNodeId"] = root.into();
            }
            save_state(tx, &task, at)
        }
        Some("status") => {
            if let Some(native) = change["turn"].as_str() {
                let expected = format!("{}:native-turn:{native}", task["providerThreadId"].as_str().unwrap_or_default());
                if context(tx, &task)?.1.as_deref() != Some(expected.as_str()) { return Ok(()); }
            }
            let settled = !active(&task["status"]);
            let next = &change["status"];
            if settled && active(next) {
                return Ok(());
            }
            let result = change["result"].as_str();
            if (settled || task["status"] == *next)
                && result.is_none_or(|result| task["result"] == result)
            {
                return Ok(());
            }
            if !settled {
                task["status"] = next.clone();
                if !active(next) {
                    task["completedAt"] = at.into();
                }
            }
            if let Some(result) = result {
                task["result"] = result.into();
            }
            task["updatedAt"] = at.into();
            save_state(tx, &task, at)
        }
        Some("work") => provider_turn::child_item(tx, &task, &change["work"], at),
        Some("reasoning") => {
            let Some(native_item) = change["item"].as_str() else { return Ok(()) };
            let streaming = change["streaming"] == true;
            let status = if streaming { "running" } else { "completed" };
            let completed = if streaming { Value::Null } else { json!(at) };
            let child = task["childThreadId"].as_str().unwrap_or_default();
            let (root, turn) = context(tx, &task)?;
            if !streaming {
                let pending = tx.prepare(
                    "SELECT payload_json FROM orchestration_v2_projection_turn_items
                     WHERE thread_id=?1 AND type='reasoning' AND json_extract(payload_json,'$.nativeItemRef.nativeId')=?2
                     AND json_extract(payload_json,'$.providerTurnId') IS ?3 AND json_extract(payload_json,'$.streaming')=1")?
                    .query_map(params![child, native_item, turn], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                for raw in pending {
                    let mut item: Value = serde_json::from_str(&raw)?;
                    if let Some(mut node) = record(tx,
                        "SELECT payload_json FROM orchestration_v2_projection_nodes WHERE node_id=?1",
                        item["nodeId"].as_str().unwrap_or_default())? {
                        node["status"] = "completed".into();
                        node["completedAt"] = at.into();
                        save_node(tx, &node, at)?;
                    }
                    item["status"] = "completed".into();
                    item["completedAt"] = at.into();
                    item["streaming"] = false.into();
                    item["updatedAt"] = at.into();
                    save_item(tx, &item, at)?;
                }
            }
            for stream in ["summary", "content"] {
                for (index, part) in change[stream].as_array().into_iter().flatten().enumerate() {
                    let Some(text) = part.as_str().filter(|text| !text.is_empty()) else { continue };
                    let index = change["index"].as_u64().unwrap_or(index as u64);
                    let id = format!("{}:reasoning:{native_item}:{stream}:{index}", turn.as_deref().unwrap_or_else(|| task["id"].as_str().unwrap_or_default()));
                    let item_id = format!("turn-item:{id}");
                    let previous = record(tx,
                        "SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE turn_item_id=?1", &item_id)?;
                    if streaming && previous.as_ref().is_some_and(|item| item["streaming"] == false) {
                        continue;
                    }
                    let text = if streaming {
                        format!("{}{text}", previous.as_ref().and_then(|item| item["text"].as_str()).unwrap_or_default())
                    } else {
                        text.to_owned()
                    };
                    let ordinal = match &previous {
                        Some(item) => item["ordinal"].as_i64().unwrap_or_default(),
                        None => next_ordinal(tx, child)?,
                    };
                    let started = previous.as_ref().and_then(|item| item["startedAt"].as_str()).unwrap_or(at);
                    let native_ref = json!({"driver":"codex","nativeId":native_item,"strength":"strong"});
                    save_node(tx, &json!({"id":id,"threadId":child,"runId":null,"parentNodeId":root,
                        "rootNodeId":root,"kind":"reasoning","status":status,"countsForRun":false,
                        "providerThreadId":task["providerThreadId"],"providerTurnId":turn,"nativeItemRef":native_ref,
                        "runtimeRequestId":null,"checkpointScopeId":null,"startedAt":started,"completedAt":completed}), at)?;
                    save_item(tx, &json!({"id":item_id,"threadId":child,"runId":null,"nodeId":id,
                        "providerThreadId":task["providerThreadId"],"providerTurnId":turn,"nativeItemRef":native_ref,
                        "parentItemId":null,"ordinal":ordinal,"type":"reasoning","status":status,"title":null,
                        "startedAt":started,"completedAt":completed,"updatedAt":at,"text":text,"streaming":streaming}), at)?;
                }
            }
            Ok(())
        }
        Some("message") => {
            let (Some(item), Some(text)) = (change["item"].as_str(), change["text"].as_str())
            else {
                return Ok(());
            };
            let native_item = format!("{child}:{item}");
            message(tx, &task, &native_item, "assistant", text, change["streaming"] == true, at)?;
            if change["final"] == false || change["streaming"] == true {
                return Ok(());
            }
            let (_, turn) = context(tx, &task)?;
            let mid = format!("message:{}:native-item:{native_item}", turn.as_deref().unwrap_or_else(|| task["id"].as_str().unwrap_or_default()));
            if let Some(message) = record(tx, "SELECT payload_json FROM orchestration_v2_projection_messages WHERE message_id=?1", &mid)? {
                task["result"] = message["text"].clone();
            }
            task["updatedAt"] = at.into();
            save_state(tx, &task, at)
        }
        _ => Ok(()),
    }
}

/// The run stops listening when it ends, so a child still working ends with it.
pub(super) fn end(tx: &Transaction, rid: &str, outcome: &str, at: &str) -> Result<()> {
    let open: Vec<String> = tx.prepare(
        "WITH RECURSIVE owned(payload_json,child_thread_id) AS (
           SELECT payload_json,child_thread_id FROM orchestration_v2_projection_subagents
           WHERE run_id=?1 AND origin='provider_native' AND driver='codex'
           UNION
           SELECT child.payload_json,child.child_thread_id FROM orchestration_v2_projection_subagents child
           JOIN owned parent ON child.thread_id=parent.child_thread_id
           WHERE child.origin='provider_native' AND child.driver='codex'
         ) SELECT payload_json FROM owned
         WHERE json_extract(payload_json,'$.status') IN ('pending','running','waiting')")?
        .query_map([rid], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?;
    for raw in open {
        let mut task: Value = serde_json::from_str(&raw)?;
        task["status"] = if outcome == "completed" {
            "interrupted"
        } else {
            outcome
        }
        .into();
        task["completedAt"] = at.into();
        task["updatedAt"] = at.into();
        save_state(tx, &task, at)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consecutive_child_turns_keep_projection_ownership() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        crate::migrations::startup::standalone(&dir.join("statev2.sqlite"), |_| Ok(())).unwrap();
        let _workers = prepare(dir, None).unwrap();
        let mut db = open(dir).unwrap();
        let tx = db.transaction().unwrap();
        let selected = json!({"instanceId":"codex","model":"gpt-5","options":[{"id":"reasoningEffort","value":"high"}]});
        let at = now();
        projection::create_thread(
            &tx,
            "thread",
            "project",
            "Thread",
            &selected,
            "codex",
            "approval-required",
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
            &tx, "thread", "run", "message", &selected, "codex", "running", false, None, &at,
        )
        .unwrap();
        let native =
            provider_turn::start(&tx, "run", Provider::Codex, "codex", "parent", &at).unwrap();
        let apply = |change: Value| apply(&tx, "run", &native, &change, &at).unwrap();
        for child in ["one", "two"] {
            apply(json!({"type":"spawn","thread":child,"item":child,"toolCall":child}));
        }
        let snapshot = |table: &str, thread: &str| -> Vec<String> {
            tx.prepare(&format!("SELECT payload_json FROM orchestration_v2_projection_{table} WHERE thread_id=?1 ORDER BY payload_json"))
                .unwrap().query_map([thread], |r| r.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap()
        };
        let parent = snapshot("provider_turns", "thread");
        let sibling = snapshot("nodes", "thread:subagent:thread:two");
        let child = "thread:subagent:thread:one";
        let mut roots = Vec::new();
        let mut first_items = Vec::new();
        for (index, turn) in ["first", "second"].into_iter().enumerate() {
            apply(json!({"type":"turn","thread":"one","turn":turn}));
            if index == 1 {
                let running = snapshot("provider_turns", child);
                apply(json!({"type":"status","thread":"one","turn":"first","status":"failed"}));
                assert_eq!(snapshot("provider_turns", child), running);
            }
            apply(json!({"type":"work","thread":"one","work":{"id":"reused","type":"command_execution","command":"echo ok","status":"in_progress"}}));
            apply(json!({"type":"reasoning","thread":"one","item":"reused","summary":["thinking"],"streaming":true}));
            apply(json!({"type":"message","thread":"one","item":"reused","text":turn,"streaming":true}));
            apply(json!({"type":"status","thread":"one","status":"completed"}));
            let turns = snapshot("provider_turns", child);
            assert_eq!(turns.len(), index + 1);
            let projected: Value = turns.iter().map(|s| serde_json::from_str::<Value>(s).unwrap())
                .find(|v| v["nativeTurnRef"]["nativeId"] == turn).unwrap();
            assert!(projected["runAttemptId"].is_null());
            assert_eq!(projected["status"], "completed");
            assert_eq!(projected["ordinal"], index + 1);
            let root = projected["nodeId"].as_str().unwrap().to_owned();
            assert!(!roots.contains(&root));
            roots.push(root.clone());
            let node = record(&tx, "SELECT payload_json FROM orchestration_v2_projection_nodes WHERE node_id=?1", &root).unwrap().unwrap();
            assert_eq!(node["status"], "completed");
            assert_eq!(node["providerTurnId"], projected["id"]);
            let items: Vec<Value> = snapshot("turn_items", child).iter().map(|s| serde_json::from_str(s).unwrap()).filter(|v: &Value| v["providerTurnId"] == projected["id"]).collect();
            assert_eq!(items.len(), 3);
            assert!(items.iter().all(|v| v["status"] == "completed" && v["runId"].is_null()));
            let reply = items.iter().find(|v| v["type"] == "assistant_message").unwrap();
            assert_eq!(reply["text"], turn);
            assert_eq!(reply["nodeId"], root);
            assert_eq!(reply["streaming"], false);
            for item in &items {
                let node = record(&tx, "SELECT payload_json FROM orchestration_v2_projection_nodes WHERE node_id=?1", item["nodeId"].as_str().unwrap()).unwrap().unwrap();
                assert_eq!(node["rootNodeId"], root);
                assert_eq!(node["providerTurnId"], projected["id"]);
            }
            if index == 0 {
                first_items = items.clone();
            } else {
                let all: Vec<Value> = snapshot("turn_items", child).iter().map(|s| serde_json::from_str(s).unwrap()).collect();
                assert!(first_items.iter().all(|item| all.contains(item)));
            }
            let finished = snapshot("provider_turns", child);
            apply(json!({"type":"turn","thread":"one","turn":turn}));
            assert_eq!(snapshot("provider_turns", child), finished);
        }
        assert_eq!(snapshot("provider_turns", "thread"), parent);
        assert_eq!(snapshot("nodes", "thread:subagent:thread:two"), sibling);
    }

    #[test]
    fn continuing_child_approval_cannot_use_the_new_root_run() {
        continuing_child_approval(false);
    }

    #[test]
    fn continuing_child_response_reaches_the_new_root_worker() {
        continuing_child_approval(true);
    }

    fn continuing_child_approval(response_only: bool) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        crate::migrations::startup::standalone(&dir.join("statev2.sqlite"), |_| Ok(())).unwrap();
        let _workers = prepare(dir, None).unwrap();
        let mut db = open(dir).unwrap();
        let tx = db.transaction().unwrap();
        let selected = json!({"instanceId":"codex","model":"gpt-5"});
        let at = now();
        projection::create_thread(
            &tx,
            "thread",
            "project",
            "Thread",
            &selected,
            "codex",
            "approval-required",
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
            &tx, "thread", "original", "message", &selected, "codex", "running", false, None, &at,
        )
        .unwrap();
        let original =
            provider_turn::start(&tx, "original", Provider::Codex, "codex", "parent", &at).unwrap();
        apply(
            &tx,
            "original",
            &original,
            &json!({"type":"spawn","thread":"child","item":"spawn:child","toolCall":"spawn"}),
            &at,
        )
        .unwrap();
        let params = json!({"itemId":"command","approvalOwnerThreadId":"child"});
        provider_turn::request(
            &tx, "thread", "original", &original, "control", "command", &params, &at,
        )
        .unwrap();
        tx.execute("UPDATE orchestration_v2_projection_runs SET status='completed' WHERE run_id='original'", []).unwrap();
        projection::create_run(
            &tx,
            "thread",
            "current",
            "next-message",
            &selected,
            "codex",
            "running",
            false,
            None,
            &at,
        )
        .unwrap();
        let current =
            provider_turn::start(&tx, "current", Provider::Codex, "codex", "parent", &at).unwrap();
        apply(&tx, "current", &current, &json!({"type":"spawn","thread":"sibling","item":"spawn:sibling","toolCall":"spawn:sibling"}), &at).unwrap();
        provider_turn::request(&tx, "thread", "current", &current, "unrelated-sibling", "command", &json!({"itemId":"sibling-command","approvalOwnerThreadId":"sibling"}), &at).unwrap();
        provider_turn::request(&tx, "thread", "current", &current, "unrelated-root", "command", &json!({"itemId":"root-command"}), &at).unwrap();
        interactive::expire_native_request(&tx, "control", &at).unwrap();
        interactive::expire_native_request(&tx, "control", &at).unwrap();
        let status = |id: &str| tx.query_row("SELECT status FROM orchestration_v2_projection_runtime_requests WHERE runtime_request_id=?1", [id], |row| row.get::<_, String>(0)).unwrap();
        assert_eq!(status("control"), "expired");
        assert_eq!(status("unrelated-root"), "pending");
        assert_eq!(status("unrelated-sibling"), "pending");
        for table in ["nodes", "turn_items"] {
            let status: String = tx.query_row(&format!("SELECT status FROM orchestration_v2_projection_{table} WHERE node_id='node:runtime-request:control'"), [], |row| row.get(0)).unwrap();
            assert_eq!(status, "failed");
        }
        if response_only {
            // A response stored under the original run must reach the reused session's worker.
            provider_turn::request(
                &tx,
                "thread",
                "original",
                &original,
                "continuing",
                "command",
                &params,
                &at,
            )
            .unwrap();
            tx.execute("UPDATE orchestration_v2_projection_runtime_requests SET status='resolved',payload_json=json_set(payload_json,'$.decision','accept') WHERE runtime_request_id='continuing'", []).unwrap();
            let answer = interactive::poll(&tx, "original", "continuing")
                .unwrap()
                .unwrap();
            assert_eq!(answer["decision"], "accept");
            assert_eq!(
                interactive::poll(&tx, "current", "continuing").unwrap(),
                Some(answer),
                "the current worker must receive the continuing child's original-run response"
            );
            tx.execute("UPDATE orchestration_v2_projection_runs SET provider_thread_id='other-session' WHERE run_id='current'", []).unwrap();
            assert!(interactive::poll(&tx, "current", "continuing").unwrap().is_none());
            tx.execute("UPDATE orchestration_v2_projection_runs SET provider_thread_id=?1,thread_id='other-thread' WHERE run_id='current'", [&original.thread]).unwrap();
            assert!(interactive::poll(&tx, "current", "continuing").unwrap().is_none());
            return;
        }
        // Resolve the adapter's child ID within the worker's app thread and native session.
        let result = provider_turn::request(
            &tx,
            "thread",
            "current",
            &current,
            "continuing",
            "command",
            &params,
            &at,
        );
        assert!(
            result.is_ok(),
            "continuing child needs its original persistence context: {result:?}"
        );
        let run: String = tx.query_row(
            "SELECT run_id FROM orchestration_v2_projection_nodes WHERE node_id='node:runtime-request:continuing'",
            [], |row| row.get(0),
        ).unwrap();
        assert_eq!(run, "original");
        let turn: String = tx.query_row(
            "SELECT provider_turn_id FROM orchestration_v2_projection_runtime_requests WHERE runtime_request_id='continuing'",
            [], |row| row.get(0),
        ).unwrap();
        assert_eq!(turn, original.turn);
    }

    #[test]
    fn a_native_subagent_gets_a_task_a_child_thread_and_its_model() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        crate::migrations::startup::standalone(&dir.join("statev2.sqlite"), |_| Ok(())).unwrap();
        let _workers = prepare(dir, None).unwrap();
        let mut db = open(dir).unwrap();
        let tx = db.transaction().unwrap();
        let selected = json!({"instanceId":"codex","model":"gpt-5","options":[{"id":"reasoningEffort","value":"high"}]});
        let at = now();
        projection::create_thread(
            &tx,
            "thread",
            "project",
            "Thread",
            &selected,
            "codex",
            "approval-required",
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
            &tx, "thread", "run", "message", &selected, "codex", "running", false, None, &at,
        )
        .unwrap();
        let native =
            provider_turn::start(&tx, "run", Provider::Codex, "codex", "parent", &at).unwrap();
        let apply = |change: Value| apply(&tx, "run", &native, &change, &at).unwrap();
        let task = |child: &str| -> Value {
            let raw: String = tx.query_row(
                "SELECT payload_json FROM orchestration_v2_projection_subagents WHERE child_thread_id=?1",
                [format!("thread:subagent:thread:{child}")], |row| row.get(0)).unwrap();
            serde_json::from_str(&raw).unwrap()
        };

        // Multi-agent v1 names the model and the prompt when the spawn completes.
        apply(
            json!({"type":"spawn","thread":"one","item":"call:one","toolCall":"call","prompt":"Read package.json",
            "title":null,"model":"gpt-5-mini","effort":"medium","tier":"fast"}),
        );
        apply(json!({"type":"spawn","thread":"nested","owners":["one"],"item":"nested-call:nested","toolCall":"nested-call","model":"test"}));
        apply(json!({"type":"message","thread":"nested","owners":["one"],"item":"nested-reply","text":"nested output","final":true}));
        let nested_thread = "thread:subagent:thread:subagent:thread:one:nested";
        let nested = record(&tx, "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?1", nested_thread).unwrap().unwrap();
        assert_eq!(nested["lineage"]["parentThreadId"], "thread:subagent:thread:one");
        let nested_task: String = tx.query_row("SELECT payload_json FROM orchestration_v2_projection_subagents WHERE child_thread_id=?1", [nested_thread], |row| row.get(0)).unwrap();
        let nested_task: Value = serde_json::from_str(&nested_task).unwrap();
        assert_eq!(nested_task["threadId"], "thread:subagent:thread:one");
        assert!(nested_task["runId"].is_null());
        provider_turn::request(
            &tx,
            "thread",
            "run",
            &native,
            "nested-approval",
            "command",
            &json!({"itemId":"command","approvalOwnerThreadId":"one"}),
            &at,
        )
        .unwrap();
        let approval: String = tx.query_row("SELECT payload_json FROM orchestration_v2_projection_nodes WHERE node_id='node:runtime-request:nested-approval'", [], |row| row.get(0)).unwrap();
        let approval: Value = serde_json::from_str(&approval).unwrap();
        assert_eq!(approval["parentNodeId"], task("one")["id"]);
        assert_eq!(approval["providerTurnId"], native.turn);
        assert_eq!(approval["threadId"], "thread");
        tx.execute("UPDATE orchestration_v2_projection_runtime_requests SET status='resolved',payload_json=json_set(payload_json,'$.decision','accept') WHERE runtime_request_id='nested-approval'", []).unwrap();
        assert_eq!(interactive::poll(&tx, "run", "nested-approval").unwrap().unwrap()["decision"], "accept");
        assert!(interactive::poll(&tx, "other-run", "nested-approval").unwrap().is_none());
        let nested_run: Option<String> = tx.query_row(
            "SELECT run_id FROM orchestration_v2_projection_subagents WHERE child_thread_id=?1",
            [nested_thread], |row| row.get(0)).unwrap();
        assert!(nested_run.is_none());
        for table in ["nodes", "turn_items"] {
            let runs: Vec<Option<String>> = tx.prepare(&format!(
                "SELECT run_id FROM orchestration_v2_projection_{table} WHERE thread_id='thread:subagent:thread:one' AND {}=?1",
                if table == "nodes" { "kind" } else { "type" })).unwrap()
                .query_map(["subagent"], |row| row.get(0)).unwrap()
                .collect::<rusqlite::Result<_>>().unwrap();
            assert_eq!(runs, vec![None]);
        }

        assert_eq!(nested_task["result"], "nested output");
        apply(json!({"type":"status","thread":"nested","owners":["one"],"status":"completed"}));
        apply(json!({"type":"turn","thread":"nested","owners":["one"]}));
        let reopened = record(&tx, "SELECT payload_json FROM orchestration_v2_projection_subagents WHERE child_thread_id=?1", nested_thread).unwrap().unwrap();
        assert!(reopened["runId"].is_null());
        assert_eq!(reopened["status"], "running");
        assert_eq!(
            task("one")["modelSelection"],
            json!({"instanceId":"codex","model":"gpt-5-mini","options":[{"id":"reasoningEffort","value":"medium"},{"id":"serviceTier","value":"fast"}]})
        );
        for text in ["It is ", "private."] {
            apply(json!({"type":"message","thread":"one","item":"reply","text":text,"streaming":true}));
        }
        let streamed: Value = tx.query_row(
            "SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE thread_id='thread:subagent:thread:one' AND type='assistant_message'",
            [], |row| row.get::<_, String>(0)).map(|raw| serde_json::from_str(&raw).unwrap()).unwrap();
        assert_eq!(streamed["text"], "It is private.");
        assert_eq!(streamed["streaming"], true);
        assert_eq!(streamed["status"], "running");
        assert!(task("one")["result"].is_null());
        apply(json!({"type":"message","thread":"one","item":"reply","text":"It is private."}));
        apply(json!({"type":"message","thread":"one","item":"reply","text":"late","streaming":true}));
        let completed: Value = tx.query_row(
            "SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE thread_id='thread:subagent:thread:one' AND type='assistant_message'",
            [], |row| row.get::<_, String>(0)).map(|raw| serde_json::from_str(&raw).unwrap()).unwrap();
        assert_eq!(completed["text"], "It is private.");
        assert_eq!(completed["streaming"], false);
        assert_eq!(completed["ordinal"], streamed["ordinal"]);
        apply(json!({"type":"message","thread":"one","item":"reply","text":""}));
        assert_eq!(task("one")["result"], "It is private.");
        let persisted: (String, bool) = tx.query_row(
            "SELECT search_text,streaming FROM orchestration_v2_projection_messages WHERE message_id=?1",
            [completed["messageId"].as_str().unwrap()], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
        assert_eq!(persisted, ("It is private.".into(), false));
        apply(
            json!({"type":"message","thread":"one","item":"comment","text":"Finishing up.","final":false}),
        );
        assert_eq!(task("one")["result"], "It is private.");
        for status in ["in_progress", "completed"] {
            apply(json!({"type":"work","thread":"one","work":{"id":"cmd","type":"command_execution",
                "status":status,"command":"pwd","aggregated_output":"workspace","exit_code":0}}));
        }
        let command: Value = record(&tx,
            "SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE thread_id=?1 AND type='command_execution'",
            "thread:subagent:thread:one").unwrap().unwrap();
        assert_eq!(command["output"], "workspace");
        assert_eq!(command["status"], "completed");
        assert!(command["runId"].is_null());
        assert!(command["providerTurnId"].is_null());
        assert_eq!(command["providerThreadId"], task("one")["providerThreadId"]);
        assert_eq!(task("one")["result"], "It is private.");
        let reasoning = json!({"type":"reasoning","thread":"one","item":"thought",
            "summary":["Checking.",""],"content":["Detailed reasoning."]});
        for text in ["Check", "ing."] {
            apply(json!({"type":"reasoning","thread":"one","item":"thought",
                "summary":[text],"streaming":true}));
        }
        let streamed: Value = record(&tx,
            "SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE thread_id=?1 AND type='reasoning'",
            "thread:subagent:thread:one").unwrap().unwrap();
        assert_eq!(streamed["text"], "Checking.");
        assert_eq!(streamed["streaming"], true);
        assert_eq!(streamed["status"], "running");
        apply(json!({"type":"reasoning","thread":"one","item":"thought"}));
        let settled: Value = record(&tx,
            "SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE thread_id=?1 AND type='reasoning'",
            "thread:subagent:thread:one").unwrap().unwrap();
        assert_eq!(settled["text"], "Checking.");
        assert_eq!(settled["streaming"], false);
        assert_eq!(settled["status"], "completed");
        apply(reasoning.clone());
        apply(reasoning);
        apply(json!({"type":"reasoning","thread":"one","item":"thought",
            "summary":["late"],"streaming":true}));
        let thoughts: Vec<String> = tx.prepare(
            "SELECT json_extract(payload_json,'$.text') FROM orchestration_v2_projection_turn_items
             WHERE thread_id='thread:subagent:thread:one' AND type='reasoning' ORDER BY ordinal").unwrap()
            .query_map([], |row| row.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap();
        assert_eq!(thoughts, ["Checking.", "Detailed reasoning."]);
        assert_eq!(task("one")["result"], "It is private.");
        apply(json!({"type":"status","thread":"one","status":"completed"}));
        assert_eq!(
            (&task("one")["status"], &task("one")["result"]),
            (&json!("completed"), &json!("It is private."))
        );
        // A late snapshot does not reopen a finished child.
        apply(json!({"type":"status","thread":"one","status":"running"}));
        assert_eq!(task("one")["status"], "completed");

        projection::create_run(
            &tx, "thread", "next-run", "next-message", &selected, "codex", "running", false, None, &at,
        ).unwrap();
        let next_native = provider_turn::start(&tx, "next-run", Provider::Codex, "codex", "parent", &at).unwrap();
        super::apply(&tx, "next-run", &next_native, &json!({"type":"turn","thread":"one"}), &at).unwrap();
        let next_run = record(&tx, "SELECT payload_json FROM orchestration_v2_projection_runs WHERE run_id=?1", "next-run").unwrap().unwrap();
        assert_eq!(task("one")["runId"], "next-run");
        assert_eq!(task("one")["parentNodeId"], next_run["rootNodeId"]);
        let indexed_run: String = tx.query_row(
            "SELECT run_id FROM orchestration_v2_projection_turn_items WHERE node_id=?1 AND type='subagent'",
            [task("one")["id"].as_str().unwrap()], |row| row.get(0)).unwrap();
        assert_eq!(indexed_run, "next-run");
        let parent_node: String = tx.query_row(
            "SELECT parent_node_id FROM orchestration_v2_projection_subagents WHERE child_thread_id=?1",
            ["thread:subagent:thread:one"], |row| row.get(0)).unwrap();
        assert_eq!(parent_node, next_run["rootNodeId"].as_str().unwrap());
        apply(json!({"type":"status","thread":"one","status":"completed"}));

        // Multi-agent v2 reports the model only when asked.
        apply(
            json!({"type":"spawn","thread":"two","item":"act:two","toolCall":"act","prompt":"",
            "title":"/root/say_hello","model":null,"effort":null}),
        );
        assert_eq!(task("two")["model"], Value::Null);
        // Its thread inherits the parent's model but not its effort.
        let inherited: String = tx.query_row(
            "SELECT json_extract(payload_json,'$.modelSelection') FROM orchestration_v2_projection_threads
             WHERE thread_id='thread:subagent:thread:two'", [], |row| row.get(0)).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&inherited).unwrap(),
            json!({"instanceId":"codex","model":"gpt-5","options":[]})
        );
        apply(json!({"type":"model","thread":"two","model":"gpt-6","effort":"low","tier":null}));
        assert_eq!(task("two")["model"], "gpt-6");

        apply(json!({"type":"model","thread":"two","model":"gpt-6-fast","preserveOptions":true}));
        assert_eq!(task("two")["modelSelection"]["options"][0]["value"], "low");
        assert_eq!(task("two")["model"], "gpt-6-fast");

        for child in ["one", "two"] {
            apply(json!({"type":"turn","thread":child}));
            apply(json!({"type":"message","thread":child,"item":"partial","text":"Partial reply","streaming":true}));
        }
        apply(json!({"type":"status","thread":"one","status":"interrupted"}));
        let assert_closed = |child: &str| {
            let thread = format!("thread:subagent:thread:{child}");
            let message: Value = record(&tx,
                "SELECT payload_json FROM orchestration_v2_projection_messages WHERE thread_id=?1 AND search_text='Partial reply'",
                &thread).unwrap().unwrap();
            assert_eq!(message["streaming"], false);
            assert_eq!(message["text"], "Partial reply");
            assert!(message["runId"].is_null());
            let item: Value = record(&tx,
                "SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE thread_id=?1 AND json_extract(payload_json,'$.text')='Partial reply'",
                &thread).unwrap().unwrap();
            assert_eq!(item["status"], "completed");
            assert_eq!(item["streaming"], false);
            assert_eq!(item["completedAt"], at);
            assert!(task(child)["result"].is_null());
        };
        assert_closed("one");
        provider_turn::end(&tx, "run", "completed", &at, None).unwrap();
        assert_closed("two");
        assert_eq!(task("two")["status"], "interrupted");
        let nested_after = record(&tx, "SELECT payload_json FROM orchestration_v2_projection_subagents WHERE child_thread_id=?1", nested_thread).unwrap().unwrap();
        assert_eq!(nested_after["status"], "interrupted");
        let messages: Vec<String> = tx.prepare(
            "SELECT json_extract(payload_json,'$.text') FROM orchestration_v2_projection_messages
             WHERE thread_id='thread:subagent:thread:one' ORDER BY rowid").unwrap()
            .query_map([], |row| row.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap();
        assert_eq!(
            messages,
            ["Read package.json", "It is private.", "Finishing up.", "Partial reply"]
        );
        let items: Vec<(String, String)> = tx.prepare(
            "SELECT status,json_extract(payload_json,'$.childThreadId') FROM orchestration_v2_projection_turn_items
             WHERE thread_id='thread' AND type='subagent' ORDER BY ordinal").unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?))).unwrap().collect::<rusqlite::Result<_>>().unwrap();
        assert_eq!(
            items,
            [
                (
                    "interrupted".to_owned(),
                    "thread:subagent:thread:one".to_owned()
                ),
                (
                    "interrupted".to_owned(),
                    "thread:subagent:thread:two".to_owned()
                ),
            ]
        );
        let lineage: String = tx
            .query_row(
                "SELECT json_extract(payload_json,'$.lineage.relationshipToParent')
             FROM orchestration_v2_projection_threads WHERE thread_id='thread:subagent:thread:one'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(lineage, "subagent");
    }
}
