use super::*;

pub(super) fn event(
    tx: &Transaction,
    thread: &str,
    run: Option<&str>,
    kind: &str,
    payload: &Value,
    at: &str,
) -> Result<()> {
    let mut meta = json!({"applicationEventVersion":2});
    if let Some(id) = run {
        meta["runId"] = id.into();
    }
    tx.execute("INSERT INTO orchestration_events(event_id,aggregate_kind,stream_id,stream_version,event_type,occurred_at,actor_kind,payload_json,metadata_json,application_event_version)
        SELECT ?1,'thread',?2,coalesce(max(stream_version)+1,0),?3,?4,'server',?5,?6,2 FROM orchestration_events WHERE aggregate_kind='thread' AND stream_id=?2",params![id(),thread,kind,at,payload.to_string(),meta.to_string()])?;
    tx.execute("UPDATE orchestration_v2_projection_threads SET updated_at=?1,payload_json=json_set(payload_json,'$.updatedAt',?1) WHERE thread_id=?2",params![at,thread])?;
    Ok(())
}
pub(super) fn create_thread(
    tx: &Transaction,
    tid: &str,
    project: &str,
    title: &str,
    selection: &Value,
    driver: &str,
    mode: &str,
    interaction: &str,
    source: &str,
    created_by: Option<&str>,
    path: Option<&Path>,
    branch: Option<&str>,
    workflow_origin: Option<&Value>,
    at: &str,
) -> Result<()> {
    let created_by = created_by.unwrap_or(if source == "mcp" { "agent" } else { "user" });
    let mut thread = json!({"id":tid,"projectId":project,"title":title,"providerInstanceId":selection["instanceId"],"modelSelection":selection,"runtimeMode":mode,"interactionMode":interaction,"createdBy":created_by,"creationSource":source,"branch":branch,"worktreePath":path,"activeProviderThreadId":null,"lineage":{"parentThreadId":null,"relationshipToParent":null,"rootThreadId":tid},"forkedFrom":null,"createdAt":at,"updatedAt":at,"archivedAt":null,"settledOverride":null,"settledAt":null,"lastVisitedAt":null,"deletedAt":null});
    if let Some(origin) = workflow_origin {
        thread["workflowRun"] = origin.clone();
        thread["titleRenamed"] = true.into();
    }
    insert_thread(tx, &thread, driver, at)
}

pub(super) fn insert_thread(
    tx: &Transaction,
    thread: &Value,
    driver: &str,
    at: &str,
) -> Result<()> {
    let tid = thread["id"].as_str().ok_or("Missing thread id")?;
    tx.execute(
        "INSERT INTO orchestration_v2_projection_threads(thread_id,project_id,title,default_provider,provider_instance_id,runtime_mode,interaction_mode,created_at,updated_at,payload_json)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?8,?9)",
        params![tid,thread["projectId"].as_str(),thread["title"].as_str(),driver,thread["providerInstanceId"].as_str(),
                thread["runtimeMode"].as_str(),thread["interactionMode"].as_str(),at,thread.to_string()])?;
    event(tx, tid, None, "thread.created", thread, at)
}

pub(super) fn apply_job_model(tx: &Transaction, rid: &str, at: &str) -> Result<()> {
    let updated: Option<(String, String)> = tx
        .query_row(
            "UPDATE orchestration_v2_projection_threads AS thread
             SET updated_at=?2,payload_json=json_set(thread.payload_json,'$.modelSelection.model',
                 json_extract(job.selection,'$.model'),'$.updatedAt',?2)
             FROM native_provider_jobs AS job
             WHERE job.run_id=?1 AND thread.thread_id=job.thread_id
               AND thread.archived_at IS NULL AND thread.deleted_at IS NULL
               AND thread.provider_instance_id=json_extract(job.selection,'$.instanceId')
               AND json_extract(thread.payload_json,'$.modelSelection.model') IS NOT json_extract(job.selection,'$.model')
             RETURNING thread_id,payload_json",
            params![rid, at],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((tid, payload)) = updated {
        event(
            tx,
            &tid,
            None,
            "thread.model-selection-updated",
            &serde_json::from_str(&payload)?,
            at,
        )?;
    }
    Ok(())
}

/// Titles an untitled thread from its first message, as the Node server does with `titleSeed`.
/// A renamed thread, or a fresh root thread named on purpose, keeps its title.
pub(super) fn seed_title(
    tx: &Transaction,
    tid: &str,
    rid: &str,
    seed: &str,
    at: &str,
) -> Result<()> {
    let (raw, messages): (String, i64) = tx.query_row(
        "SELECT payload_json,(SELECT count(*) FROM orchestration_v2_projection_messages WHERE thread_id=?1)
         FROM orchestration_v2_projection_threads WHERE thread_id=?1",
        [tid], |row| Ok((row.get(0)?, row.get(1)?)))?;
    let mut thread: Value = serde_json::from_str(&raw)?;
    let title = thread["title"].as_str().unwrap_or("").trim();
    let placeholder = title
        .rsplit_once(" thread ")
        .is_some_and(|(_, n)| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()));
    let chosen = thread["titleRenamed"] == true
        || (thread["forkedFrom"].is_null()
            && thread["lineage"]["sideChat"] != true
            && !title.is_empty()
            && title != "New thread"
            && !placeholder
            && title != seed);
    if messages > 0 || chosen {
        return Ok(());
    }
    thread["title"] = seed.into();
    thread["titleRegeneration"] = json!({"requestId":rid,"startedAt":at});
    thread["updatedAt"] = at.into();
    tx.execute("UPDATE orchestration_v2_projection_threads SET title=?2,payload_json=?3,updated_at=?4 WHERE thread_id=?1",
        params![tid, seed, thread.to_string(), at])?;
    event(tx, tid, None, "thread.metadata-updated", &thread, at)
}

pub(super) fn select_model(
    tx: &Transaction,
    tid: &str,
    selection: &Value,
    provider: Provider,
    at: &str,
) -> Result<()> {
    let (old, raw): (String, String) = tx.query_row(
        "SELECT t.provider_instance_id,t.payload_json FROM orchestration_v2_projection_threads t
         JOIN projection_projects p ON p.project_id=t.project_id
         WHERE t.thread_id=?1 AND t.archived_at IS NULL AND t.deleted_at IS NULL
           AND p.archived_at IS NULL AND p.deleted_at IS NULL",
        [tid],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let mut payload: Value = serde_json::from_str(&raw)?;
    if payload["modelSelection"] == *selection {
        return Ok(());
    }
    let instance = selection["instanceId"]
        .as_str()
        .ok_or("Invalid provider instance")?;
    tx.execute(
        "INSERT OR IGNORE INTO native_provider_owner(thread_id,instance)
         SELECT thread_id,?2 FROM native_provider_threads WHERE thread_id=?1 AND native_session IS NOT NULL",
        params![tid,old])?;
    payload["modelSelection"] = selection.clone();
    payload["providerInstanceId"] = instance.into();
    payload["updatedAt"] = at.into();
    let driver = provider.driver();
    tx.execute("UPDATE orchestration_v2_projection_threads SET provider_instance_id=?2,default_provider=?3,
         payload_json=?4,updated_at=?5 WHERE thread_id=?1", params![tid,instance,driver,payload.to_string(),at])?;
    event(
        tx,
        tid,
        None,
        if old == instance {
            "thread.model-selection-updated"
        } else {
            "thread.provider-switched"
        },
        &payload,
        at,
    )
}

pub(super) fn compacted(
    tx: &Transaction,
    tid: &str,
    rid: &str,
    driver: &str,
    at: &str,
) -> Result<()> {
    let ordinal: i64 = tx.query_row(
        "SELECT coalesce(max(ordinal),0)+1 FROM orchestration_v2_projection_turn_items WHERE thread_id=?1",
        [tid],
        |row| row.get(0),
    )?;
    let item = id();
    let node = format!("node:{rid}");
    let payload = json!({
        "id":item,"threadId":tid,"runId":rid,"nodeId":node,
        "providerThreadId":null,"providerTurnId":null,"nativeItemRef":null,"parentItemId":null,
        "ordinal":ordinal,"status":"completed","title":null,"startedAt":at,"completedAt":at,"updatedAt":at,
        "type":"compaction","driver":driver,
        "summary":"Started a fresh session with retained conversation history."
    });
    tx.execute(
        "INSERT INTO orchestration_v2_projection_turn_items
         (turn_item_id,thread_id,run_id,node_id,ordinal,type,status,updated_at,payload_json)
         VALUES (?1,?2,?3,?4,?5,'compaction','completed',?6,?7)",
        params![item, tid, rid, node, ordinal, at, payload.to_string()],
    )?;
    event(tx, tid, Some(rid), "turn-item.updated", &payload, at)
}

pub(super) fn create_run(
    tx: &Transaction,
    tid: &str,
    rid: &str,
    msg: &str,
    selection: &Value,
    driver: &str,
    status: &str,
    fresh: bool,
    output_schema: Option<&Value>,
    at: &str,
) -> Result<()> {
    let ordinal:i64=tx.query_row("SELECT coalesce(max(ordinal),0)+1 FROM orchestration_v2_projection_runs WHERE thread_id=?1",[tid],|r|r.get(0))?;
    let root = format!("node:{rid}");
    let mut run = json!({"id":rid,"threadId":tid,"ordinal":ordinal,"providerInstanceId":selection["instanceId"],"modelSelection":selection,"providerThreadId":null,"userMessageId":msg,"rootNodeId":root,"activeAttemptId":null,"status":status,"requestedAt":at,"startedAt":null,"completedAt":null,"checkpointId":null,"contextHandoffId":null});
    if fresh {
        run["freshContext"] = true.into();
    }
    if let Some(schema) = output_schema {
        run["outputSchema"] = schema.clone();
    }
    if status == "queued"
        && tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runs r
         JOIN native_provider_jobs j USING(run_id)
         WHERE r.thread_id=?1 AND r.status='queued' AND j.state='queued'
           AND json_extract(r.payload_json,'$.queueHeld')=1)",
            [tid],
            |row| row.get::<_, bool>(0),
        )?
    {
        run["queueHeld"] = Value::Bool(true);
    }
    tx.execute("INSERT INTO orchestration_v2_projection_runs(run_id,thread_id,ordinal,provider,provider_instance_id,status,requested_at,payload_json) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",params![rid,tid,ordinal,driver,selection["instanceId"].as_str(),status,at,run.to_string()])?;
    event(tx, tid, Some(rid), "run.created", &run, at)?;
    node(tx, tid, rid, "pending", None, None, at)
}
fn node(
    tx: &Transaction,
    tid: &str,
    rid: &str,
    status: &str,
    started: Option<&str>,
    ended: Option<&str>,
    at: &str,
) -> Result<()> {
    let root = format!("node:{rid}");
    let payload = json!({"id":root,"threadId":tid,"runId":rid,"parentNodeId":null,"rootNodeId":root,"kind":"root_turn","status":status,"countsForRun":true,"providerThreadId":null,"providerTurnId":null,"nativeItemRef":null,"runtimeRequestId":null,"checkpointScopeId":null,"startedAt":started,"completedAt":ended});
    tx.execute("INSERT INTO orchestration_v2_projection_nodes(node_id,thread_id,run_id,root_node_id,kind,status,started_at,completed_at,payload_json)
        VALUES (?1,?2,?3,?1,'root_turn',?4,?5,?6,?7) ON CONFLICT(node_id) DO UPDATE SET status=excluded.status,started_at=excluded.started_at,completed_at=excluded.completed_at,payload_json=excluded.payload_json",params![root,tid,rid,status,started,ended,payload.to_string()])?;
    event(tx, tid, Some(rid), "node.updated", &payload, at)
}
pub(super) fn status(tx: &Transaction, rid: &str, status: &str, at: &str) -> Result<()> {
    let (tid, mut ordinal, raw): (String, i64, String) = tx.query_row(
        "SELECT thread_id,ordinal,payload_json FROM orchestration_v2_projection_runs WHERE run_id=?1",
        [rid],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let mut payload: Value = serde_json::from_str(&raw)?;
    payload["status"] = status.into();
    if status == "running" {
        // A run started out of order already owns its transcript position.
        ordinal = tx.query_row(
            "SELECT CASE WHEN max(ordinal>?2 AND json_type(payload_json,'$.startedAt') IS 'text')
                         THEN max(ordinal)+1 ELSE ?2 END
             FROM orchestration_v2_projection_runs WHERE thread_id=?1 AND ordinal>=?2",
            params![tid, ordinal],
            |row| row.get(0),
        )?;
        payload["ordinal"] = ordinal.into();
        payload["startedAt"] = at.into();
    } else if status == "queued" {
        payload["startedAt"] = Value::Null;
        payload["completedAt"] = Value::Null;
    } else if status != "preparing" {
        payload["completedAt"] = at.into();
    }
    if status == "cancelled" || payload.get("queuePosition").is_some() {
        payload["queuePosition"] = Value::Null;
    }
    let end = payload["completedAt"].as_str();
    tx.execute("UPDATE orchestration_v2_projection_runs SET status=?1,completed_at=?2,payload_json=?3,ordinal=?4 WHERE run_id=?5",params![status,end,payload.to_string(),ordinal,rid])?;
    event(tx, &tid, Some(rid), "run.updated", &payload, at)?;
    // A run another server created keeps its own root node; recovery ends that one.
    if status == "preparing"
        || payload["rootNodeId"]
            .as_str()
            .is_some_and(|root| root != format!("node:{rid}"))
    {
        return Ok(());
    }
    node(
        tx,
        &tid,
        rid,
        if status == "queued" {
            "pending"
        } else {
            status
        },
        payload["startedAt"].as_str(),
        end,
        at,
    )
}

pub(super) fn rollback_run(tx: &Transaction, rid: &str, at: &str) -> Result<()> {
    let (thread, raw): (String, String) = tx.query_row(
        "UPDATE orchestration_v2_projection_runs SET status='rolled_back',
             payload_json=json_set(payload_json,'$.status','rolled_back')
         WHERE run_id=?1 RETURNING thread_id,payload_json",
        [rid],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    event(
        tx,
        &thread,
        Some(rid),
        "run.updated",
        &serde_json::from_str(&raw)?,
        at,
    )
}
/// Ends a run that a previous server left unfinished, as Node's provider runtime recovery does at
/// startup: the run and its unfinished nodes and items are cancelled and a notice explains why.
pub(super) fn cancel_after_restart(tx: &Transaction, rid: &str, at: &str) -> Result<()> {
    let (tid, raw): (String, String) = tx.query_row(
        "SELECT thread_id,payload_json FROM orchestration_v2_projection_runs WHERE run_id=?1",
        [rid],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let run: Value = serde_json::from_str(&raw)?;
    super::provider_turn::end(tx, rid, "cancelled", at, None)?;
    status(tx, rid, "cancelled", at)?;
    let rows = |sql: &str| -> Result<Vec<(String, String)>> {
        Ok(tx
            .prepare(sql)?
            .query_map([rid], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?)
    };
    for (node, raw) in rows(
        "SELECT node_id,payload_json FROM orchestration_v2_projection_nodes
        WHERE run_id=?1 AND status IN ('pending','running','waiting')",
    )? {
        let mut payload: Value = serde_json::from_str(&raw)?;
        payload["status"] = "cancelled".into();
        payload["completedAt"] = at.into();
        tx.execute("UPDATE orchestration_v2_projection_nodes SET status='cancelled',completed_at=?2,payload_json=?3 WHERE node_id=?1",
            params![node, at, payload.to_string()])?;
        event(tx, &tid, Some(rid), "node.updated", &payload, at)?;
    }
    // Requests that wait on the user, and steers the provider never read, outlive the run.
    for (item, raw) in rows("SELECT turn_item_id,payload_json FROM orchestration_v2_projection_turn_items
        WHERE run_id=?1 AND status IN ('pending','running','waiting')
          AND type NOT IN ('link_request','feedback_request','handoff_request')
          AND NOT (type='user_message' AND status='pending'
            AND json_extract(payload_json,'$.inputIntent') IN ('steer','promoted_queued_to_steer'))")? {
        let mut payload: Value = serde_json::from_str(&raw)?;
        if payload["type"] == "secret_request" && payload["secretStatus"] == "pending" {
            payload["secretStatus"] = "cancelled".into();
        } else if payload.get("streaming").is_some() {
            payload["streaming"] = false.into();
        }
        payload["status"] = "cancelled".into();
        payload["completedAt"] = at.into();
        payload["updatedAt"] = at.into();
        tx.execute("UPDATE orchestration_v2_projection_turn_items SET status='cancelled',updated_at=?2,payload_json=?3 WHERE turn_item_id=?1",
            params![item, at, payload.to_string()])?;
        event(tx, &tid, Some(rid), "turn-item.updated", &payload, at)?;
    }
    // Live questions are answered by a message instead; other requests can no longer resolve.
    for (request, raw) in rows("SELECT q.runtime_request_id,q.payload_json FROM orchestration_v2_projection_runtime_requests q
        JOIN orchestration_v2_projection_nodes n ON n.node_id=q.node_id WHERE n.run_id=?1 AND q.status='pending'")? {
        let mut payload: Value = serde_json::from_str(&raw)?;
        if payload["kind"] == "user_input" && payload["responseCapability"]["type"] == "live" {
            payload["responseCapability"] = json!({"type":"message"});
        } else {
            payload["status"] = "expired".into();
            payload["responseCapability"] = json!({"type":"not_resumable",
                "reason":"The server restarted before this runtime request was resolved."});
            payload["resolvedAt"] = at.into();
        }
        tx.execute("UPDATE orchestration_v2_projection_runtime_requests SET status=?2,resolved_at=?3,payload_json=?4 WHERE runtime_request_id=?1",
            params![request, payload["status"].as_str().unwrap_or("pending"), payload["resolvedAt"].as_str(), payload.to_string()])?;
        event(tx, &tid, Some(rid), "runtime-request.updated", &payload, at)?;
    }
    for (mid, raw) in rows(
        "SELECT message_id,payload_json FROM orchestration_v2_projection_messages WHERE run_id=?1 AND streaming=1",
    )? {
        let mut payload: Value = serde_json::from_str(&raw)?;
        payload["streaming"] = false.into();
        payload["updatedAt"] = at.into();
        tx.execute("UPDATE orchestration_v2_projection_messages SET streaming=0,updated_at=?2,payload_json=?3 WHERE message_id=?1",
            params![mid, at, payload.to_string()])?;
        event(tx, &tid, Some(rid), "message.updated", &payload, at)?;
    }
    let ordinal: i64 = tx.query_row(
        "SELECT coalesce(max(ordinal),0)+1 FROM orchestration_v2_projection_turn_items WHERE thread_id=?1", [&tid], |r| r.get(0))?;
    let node = run["rootNodeId"]
        .as_str()
        .map_or_else(|| format!("node:{rid}"), str::to_owned);
    let item = id();
    let payload = json!({"id":item,"threadId":tid,"runId":rid,"nodeId":node,"providerThreadId":run["providerThreadId"],"providerTurnId":null,
        "nativeItemRef":null,"parentItemId":null,"ordinal":ordinal,"status":"completed","title":"Server restarted",
        "startedAt":at,"completedAt":at,"updatedAt":at,"type":"system_notice",
        "message":"Cancelled because the server restarted before the provider work completed."});
    tx.execute("INSERT INTO orchestration_v2_projection_turn_items(turn_item_id,thread_id,run_id,node_id,ordinal,type,status,updated_at,payload_json)
        VALUES (?1,?2,?3,?4,?5,'system_notice','completed',?6,?7)", params![item, tid, rid, node, ordinal, at, payload.to_string()])?;
    event(tx, &tid, Some(rid), "turn-item.updated", &payload, at)
}

pub(super) fn message(
    tx: &Transaction,
    tid: &str,
    rid: &str,
    mid: &str,
    role: &str,
    source: &str,
    text: &str,
    attachments: &[Value],
    context: Option<&Value>,
    scheduled: Option<&ScheduledDispatch>,
    sender: Option<Option<&str>>,
    at: &str,
) -> Result<()> {
    message_state(
        tx,
        tid,
        rid,
        mid,
        role,
        source,
        text,
        attachments,
        context,
        scheduled,
        at,
        false,
        None,
        None,
        sender,
    )
}

pub(super) fn message_state(
    tx: &Transaction,
    tid: &str,
    rid: &str,
    mid: &str,
    role: &str,
    source: &str,
    text: &str,
    attachments: &[Value],
    context: Option<&Value>,
    scheduled: Option<&ScheduledDispatch>,
    at: &str,
    streaming: bool,
    approval: Option<&Value>,
    idle_compaction: Option<&str>,
    // An agent's own send, with the thread it sent from if it has one.
    sender: Option<Option<&str>>,
) -> Result<()> {
    let status = if streaming { "running" } else { "completed" };
    let completed = (!streaming).then_some(at);
    let root = format!("node:{rid}");
    let node = approval
        .and_then(|item| item["nodeId"].as_str())
        .unwrap_or(&root);
    let item = format!("item:{mid}");
    let user = role == "user";
    let created_by = scheduled.map_or(
        if !user || idle_compaction.is_some() || sender.is_some() {
            "agent"
        } else if source == "server" {
            "system"
        } else {
            "user"
        },
        |task| task.created_by,
    );

    let mut message = json!({"id":mid,"threadId":tid,"runId":rid,"nodeId":node,"role":role,"text":text,"attachments":attachments,"streaming":streaming,"createdBy":created_by,"creationSource":source,"createdAt":at,"updatedAt":at});
    if let Some(mode) = idle_compaction {
        message["idleCompaction"] = mode.into();
    }
    if let Some(task) = scheduled {
        message["scheduledTaskId"] = task.task_id.into();
    }
    if let Some(sender) = sender.flatten() {
        message["senderThreadId"] = sender.into();
    }
    if let Some(context) = context {
        message["context"] = context.clone();
    }
    tx.execute("INSERT INTO orchestration_v2_projection_messages(message_id,thread_id,run_id,node_id,role,streaming,created_at,updated_at,payload_json,search_text) VALUES (?1,?2,?3,?4,?5,?9,?6,?6,?7,?8)",params![mid,tid,rid,node,role,at,message.to_string(),text,streaming])?;
    event(tx, tid, Some(rid), "message.updated", &message, at)?;
    let ordinal:i64=tx.query_row("SELECT coalesce(max(ordinal),0)+1 FROM orchestration_v2_projection_turn_items WHERE thread_id=?1",[tid],|r|r.get(0))?;
    let kind = if user {
        "user_message"
    } else {
        "assistant_message"
    };
    let mut v = json!({"id":item,"threadId":tid,"runId":rid,"nodeId":node,
        "providerThreadId":approval.map(|item| &item["providerThreadId"]),
        "providerTurnId":approval.map(|item| &item["providerTurnId"]),
        "nativeItemRef":null,"parentItemId":null,"ordinal":ordinal,"type":kind,"status":status,
        "title":null,"startedAt":at,"completedAt":completed,"updatedAt":at,"messageId":mid,"text":text});
    if user {
        let queued: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runs
             WHERE thread_id=?1 AND run_id=?2 AND status='queued')",
            params![tid, rid],
            |row| row.get(0),
        )?;
        v["inputIntent"] = if approval.is_some() {
            "steer"
        } else if queued {
            "queued_turn"
        } else {
            "turn_start"
        }
        .into();
        v["attachments"] = json!(attachments);
        v["createdBy"] = created_by.into();
        v["creationSource"] = source.into();
        if let Some(mode) = idle_compaction {
            v["idleCompaction"] = mode.into();
        }
        if let Some(context) = context {
            v["context"] = context.clone();
        }
        if let Some(task) = scheduled {
            v["scheduledTaskId"] = task.task_id.into();
        }
        if let Some(sender) = sender.flatten() {
            v["senderThreadId"] = sender.into();
        }
    } else {
        v["streaming"] = streaming.into();
    }
    tx.execute("INSERT INTO orchestration_v2_projection_turn_items(turn_item_id,thread_id,run_id,node_id,ordinal,type,status,updated_at,payload_json) VALUES (?1,?2,?3,?4,?5,?6,?9,?7,?8)",params![item,tid,rid,node,ordinal,kind,at,v.to_string(),status])?;
    event(tx, tid, Some(rid), "turn-item.updated", &v, at)
}

pub(super) fn update_assistant(
    tx: &Transaction,
    tid: &str,
    rid: &str,
    mid: &str,
    text: &str,
    streaming: bool,
    at: &str,
) -> Result<()> {
    let message: String = tx.query_row(
        "UPDATE orchestration_v2_projection_messages SET streaming=?2,updated_at=?3,search_text=?4,
            payload_json=json_set(payload_json,'$.streaming',json(?5),'$.updatedAt',?3,'$.text',?4)
         WHERE message_id=?1 RETURNING payload_json",
        params![
            mid,
            streaming,
            at,
            text,
            if streaming { "true" } else { "false" }
        ],
        |row| row.get(0),
    )?;
    event(
        tx,
        tid,
        Some(rid),
        "message.updated",
        &serde_json::from_str(&message)?,
        at,
    )?;
    let item: String = tx.query_row(
        "UPDATE orchestration_v2_projection_turn_items SET status=?2,updated_at=?3,
            payload_json=json_set(payload_json,'$.status',?2,'$.updatedAt',?3,'$.text',?4,
                '$.streaming',json(?5),'$.completedAt',?6)
         WHERE turn_item_id=?1 RETURNING payload_json",
        params![
            format!("item:{mid}"),
            if streaming { "running" } else { "completed" },
            at,
            text,
            if streaming { "true" } else { "false" },
            (!streaming).then_some(at)
        ],
        |row| row.get(0),
    )?;
    event(
        tx,
        tid,
        Some(rid),
        "turn-item.updated",
        &serde_json::from_str(&item)?,
        at,
    )
}
