use super::{Connection, Result, Value, json};
use rusqlite::{OptionalExtension, params};
use std::collections::HashSet;

fn provider_threads(db: &Connection, id: &str) -> Result<Vec<Value>> {
    db.prepare_cached(
            "SELECT payload_json FROM orchestration_v2_projection_provider_threads
         WHERE thread_id=?1
         ORDER BY julianday(json_extract(payload_json,'$.createdAt')),provider_thread_id",
        )?
        .query_map([id], |row| row.get::<_, String>(0))?
        .map(|row| Ok(serde_json::from_str::<Value>(&row?)?))
        .collect()
}

/// A thread's pending background work. `thread` needs `id`, `status`, `activeRunId`,
/// `activeProviderThreadId` and `pullRequests`.
pub(crate) fn pending_work(db: &Connection, thread: &Value) -> Result<Vec<Value>> {
    let id = thread["id"].as_str().ok_or("Missing thread ID")?;
    pending_tasks(db, thread, &provider_threads(db, id)?)
}

pub(super) fn populate(db: &Connection, saved: &Value, thread: &mut Value) -> Result<()> {
    let id = thread["id"].as_str().ok_or("Missing thread ID")?;
    let providers = provider_threads(db, id)?;
    let mut seen = HashSet::new();
    let history = providers
        .iter()
        .filter(|provider| provider["appThreadId"] == id && provider["ownerNodeId"].is_null())
        .filter_map(|provider| provider["providerInstanceId"].as_str())
        .filter(|instance| seen.insert(*instance))
        .collect::<Vec<_>>();
    let goal = providers
        .iter()
        .find(|provider| provider["id"] == thread["activeProviderThreadId"])
        .map(|provider| provider["goal"].clone())
        .unwrap_or(Value::Null);
    let tasks = pending_tasks(db, thread, &providers)?;
    let local: i64 = db.query_row(
        "SELECT coalesce((SELECT item_count FROM orchestration_v2_projection_thread_item_counts
                          WHERE thread_id=?1),0) - coalesce((
            SELECT sum(CASE WHEN r.status='rolled_back' THEN counts.item_count
                ELSE (SELECT count(*) FROM orchestration_v2_projection_turn_items i
                      WHERE i.run_id=r.run_id AND i.type='user_message'
                        AND json_extract(i.payload_json,'$.inputIntent')='queued_turn'
                        AND (r.status='queued' OR json_type(r.payload_json,'$.startedAt') IS NOT 'text'))
                END)
            FROM orchestration_v2_projection_runs r
            JOIN orchestration_v2_projection_turn_item_counts counts
              ON counts.thread_id=r.thread_id AND counts.run_key=r.run_id
            WHERE r.thread_id=?1 AND r.status IN ('rolled_back','queued','cancelled')),0)",
        [id], |row| row.get(0),
    )?;
    let visible = local + inherited_count(db, id, saved.clone())?;
    thread["goal"] = goal;
    thread["providerInstanceHistory"] = json!(history);
    thread["pendingBackgroundTasks"] = json!(tasks);
    thread["itemCount"] = json!(local);
    thread["visibleItemCount"] = json!(visible);
    Ok(())
}

fn inherited_count(db: &Connection, id: &str, mut child: Value) -> Result<i64> {
    let mut visited = HashSet::from([id.to_owned()]);
    let mut count = 0;
    while child["forkedFrom"]["type"] == "run" && child["lineage"]["sideChat"] != true {
        let fork = &child["forkedFrom"];
        let (Some(source), Some(run), Some(child_id)) = (
            fork["threadId"].as_str(),
            fork["runId"].as_str(),
            child["id"].as_str(),
        ) else {
            break;
        };
        let Some(raw): Option<String> = db
            .query_row(
                "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?1",
                [source],
                |row| row.get(0),
            )
            .optional()?
        else {
            break;
        };
        // Each fork contributes eligible source items up to its anchor, plus the fork marker.
        count += 1 + db.query_row(
            "SELECT coalesce(sum(counts.item_count - CASE WHEN
                    (r.status IN ('queued','cancelled') OR (r.status='rolled_back' AND EXISTS(
                        SELECT 1 FROM orchestration_v2_projection_run_attempts a
                        WHERE a.run_id=r.run_id AND a.status='cancelled')))
                    AND (r.status='queued' OR json_type(r.payload_json,'$.startedAt') IS NOT 'text')
                THEN (SELECT count(*) FROM orchestration_v2_projection_turn_items i
                      WHERE i.run_id=r.run_id AND i.type='user_message'
                        AND json_extract(i.payload_json,'$.inputIntent')='queued_turn')
                ELSE 0 END),0)
                + CASE WHEN json_extract(source.payload_json,'$.historyOrigin')='v1_import' THEN
                    coalesce((SELECT item_count FROM orchestration_v2_projection_turn_item_counts
                       WHERE thread_id=?1 AND run_key=''),0) ELSE 0 END
             FROM orchestration_v2_projection_threads source
             JOIN orchestration_v2_projection_threads child ON child.thread_id=?3
             JOIN orchestration_v2_projection_runs anchor ON anchor.thread_id=?1 AND anchor.run_id=?2
             LEFT JOIN orchestration_v2_projection_runs r ON r.thread_id=?1 AND r.ordinal<=anchor.ordinal
                AND CASE WHEN child.fork_run_ids_json IS NOT NULL THEN r.run_id IN
                    (SELECT value FROM json_each(child.fork_run_ids_json))
                ELSE r.status<>'rolled_back' OR r.completed_at IS NULL
                    OR julianday(r.completed_at)>=julianday(child.created_at) END
             LEFT JOIN orchestration_v2_projection_turn_item_counts counts
               ON counts.thread_id=r.thread_id AND counts.run_key=r.run_id
             WHERE source.thread_id=?1 GROUP BY source.thread_id",
            params![source, run, child_id], |row| row.get::<_, i64>(0),
        ).optional()?.unwrap_or(0);
        if !visited.insert(source.to_owned()) {
            break;
        }
        child = serde_json::from_str(&raw)?;
    }
    Ok(count)
}

fn pending_tasks(db: &Connection, thread: &Value, providers: &[Value]) -> Result<Vec<Value>> {
    if !thread["activeRunId"].is_null() {
        return Ok(Vec::new());
    }
    let status = thread["status"].as_str().unwrap_or("idle");
    let settled = matches!(
        status,
        "cancelled" | "completed" | "failed" | "interrupted" | "waiting"
    );
    if !settled && !matches!(status, "idle" | "rolled_back") {
        return Ok(Vec::new());
    }
    let mut tasks = Vec::new();
    let mut ids = HashSet::new();
    let mut add = |task: Value| {
        if let Some(id) = task["taskId"].as_str().filter(|id| !id.is_empty()) {
            if ids.insert(id.to_owned()) {
                tasks.push(task);
            }
        }
    };
    if settled {
        let active = &thread["activeProviderThreadId"];
        for provider in providers
            .iter()
            .filter(|p| active.is_null() || p["id"] == *active)
        {
            for mut task in provider["pendingBackgroundTasks"]
                .as_array()
                .into_iter()
                .flatten()
                .cloned()
            {
                let Some(fields) = task.as_object_mut() else {
                    continue;
                };
                let description = fields.remove("description");
                if let Some(text) = description
                    .as_ref()
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    fields.insert("description".into(), text.into());
                }
                if fields.get("kind").and_then(Value::as_str) == Some("subagent")
                    && !provider["providerInstanceId"].is_null()
                {
                    fields.insert(
                        "providerInstanceId".into(),
                        provider["providerInstanceId"].clone(),
                    );
                }
                add(task);
            }
        }
        // Live items, then finished app-owned delegates whose result is still to be delivered,
        // which have no owning provider instance.
        let mut query = db.prepare_cached(
            "SELECT turn_item_id,type,payload_json,provider_instance_id FROM (
             SELECT i.turn_item_id,i.type,i.payload_json,p.provider_instance_id,0 AS owed,i.ordinal
             FROM orchestration_v2_projection_turn_items i
             LEFT JOIN orchestration_v2_projection_runs r ON r.run_id=i.run_id
             LEFT JOIN orchestration_v2_projection_provider_threads p ON p.provider_thread_id=i.provider_thread_id
             WHERE i.thread_id=?1 AND i.type IN ('command_execution','dynamic_tool','subagent')
               AND i.status IN ('pending','running','waiting')
               AND (i.run_id IS NULL OR r.status<>'rolled_back')
               AND NOT (i.type='dynamic_tool' AND json_type(i.payload_json,'$.input.persistent') IS 'true')
             UNION ALL
             SELECT i.turn_item_id,i.type,i.payload_json,NULL,1,i.ordinal
             FROM orchestration_v2_projection_subagents task
             JOIN orchestration_v2_projection_runs r ON r.run_id=task.run_id
             JOIN orchestration_v2_projection_turn_items i
               ON i.node_id=task.subagent_id AND i.thread_id=task.thread_id AND i.type='subagent'
             WHERE task.thread_id=?1
               AND task.status IN ('completed','interrupted','failed','cancelled')
               AND r.status<>'rolled_back'
               AND task.completion_delivery_state IN ('claimed','pending')
               AND task.origin='app_owned'
               AND i.status IN ('completed','interrupted','failed','cancelled')
               AND json_extract(r.payload_json,'$.delegatedCompletion.disposition')='open'
               AND json_extract(r.payload_json,'$.delegatedCompletion.delivery.messageId') IS NOT NULL
             ) ORDER BY owed,ordinal",
        )?;
        let mut rows = query.query([thread["id"].as_str()])?;
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let kind: String = row.get(1)?;
            let item: Value = serde_json::from_str(&row.get::<_, String>(2)?)?;
            let id = item["nativeItemRef"]["nativeId"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or(&id);
            let (task_kind, fallback) = match kind.as_str() {
                "subagent" => ("subagent", &item["prompt"]),
                "command_execution" if item["monitor"] == true => ("monitor", &item["input"]),
                "command_execution" => ("command", &item["input"]),
                _ => ("background_task", &item["toolName"]),
            };
            let mut task = json!({"taskId":id,"kind":task_kind});
            if let Some(description) = [&item["title"], fallback]
                .into_iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .find(|s| !s.is_empty())
            {
                task["description"] = description.into();
            }
            if task_kind == "subagent" {
                if let Some(owner) = row.get::<_, Option<String>>(3)? {
                    task["providerInstanceId"] = owner.into();
                }
                if !item["childThreadId"].is_null() {
                    task["childThreadId"] = item["childThreadId"].clone();
                }
            }
            add(task);
        }
    }
    for link in thread["pullRequests"].as_array().into_iter().flatten() {
        if link["watch"].is_null() || link["source"] == "stack-dismissed" {
            continue;
        }
        let (Some(host), Some(repository), Some(number)) = (
            link["host"].as_str(),
            link["repository"].as_str(),
            link["number"].as_u64(),
        ) else {
            continue;
        };
        let id = format!(
            "pull-request-watch:{}/{}#{number}",
            host.to_lowercase(),
            repository.to_lowercase()
        );
        let mut task = json!({"taskId":id,"kind":"monitor","description":format!("Watching pull request #{number}")});
        if link["watch"]["checksPending"] != false
            || link["watch"]["until"] == "merged"
            || link["snapshot"]["state"] == "merged"
        {
            task["awaited"] = true.into();
        }
        if let Some(existing) = tasks.iter_mut().find(|existing| existing["taskId"] == id) {
            *existing = task;
        } else {
            tasks.push(task);
        }
    }
    let mut children = HashSet::new();
    tasks.retain(|task| {
        task["kind"] != "subagent"
            || task["childThreadId"]
                .as_str()
                .is_none_or(|id| children.insert(id.to_owned()))
    });
    Ok(tasks)
}
