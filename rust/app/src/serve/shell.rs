use super::{Arc, Connection, Duration, Path, Value, json};
use rusqlite::OpenFlags;

mod family;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub(super) fn open(dir: &Path) -> Result<Connection> {
    let db =
        Connection::open_with_flags(dir.join("statev2.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::from_secs(5))?;
    db.execute_batch(
        "PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -16000;",
    )?;
    Ok(db)
}

pub(super) fn snapshot(dir: &Path, archived: bool) -> Result<Value> {
    let db = open(dir)?;
    let tx = db.unchecked_transaction()?;
    let snapshot = read_snapshot(&tx, archived, false)?;
    tx.commit()?;
    Ok(snapshot)
}

pub(super) fn family(dir: &Path, thread_id: &str) -> Result<Value> {
    let db = open(dir)?;
    let tx = db.unchecked_transaction()?;
    let sequence = snapshot_sequence(&tx)?;
    let threads = read_threads(&tx, false, Some(thread_id), false)?;
    tx.commit()?;
    Ok(json!({"snapshotSequence": sequence, "threads": threads}))
}

#[derive(Default)]
pub(super) struct Feed {
    db: Option<Connection>,
    snapshot: Option<(i64, Arc<Value>)>,
}

impl Feed {
    pub(super) fn read(&mut self, dir: &Path) -> Result<Arc<Value>> {
        self.read_with_activity(dir, false)
    }

    pub(super) fn read_with_activity(
        &mut self,
        dir: &Path,
        for_activity: bool,
    ) -> Result<Arc<Value>> {
        if self.db.is_none() {
            self.db = Some(open(dir)?);
        }
        let tx = self.db.as_ref().unwrap().unchecked_transaction()?;
        let version = tx.query_row("PRAGMA data_version", [], |row| row.get(0))?;
        if let Some((seen, snapshot)) = &self.snapshot
            && *seen == version
        {
            tx.commit()?;
            return Ok(snapshot.clone());
        }
        let next = read_snapshot(&tx, false, for_activity)?;
        tx.commit()?;
        let snapshot = match self.snapshot.take() {
            Some((_, previous)) if *previous == next => previous,
            _ => Arc::new(next),
        };
        self.snapshot = Some((version, snapshot.clone()));
        Ok(snapshot)
    }
}

fn read_snapshot(db: &Connection, archived: bool, for_activity: bool) -> Result<Value> {
    let sequence = snapshot_sequence(db)?;
    let projects = crate::project_cli::shell_projects(db)?;
    let threads = read_threads(db, archived, None, for_activity)?;
    let mut snapshot = json!({"schemaVersion":2,"snapshotSequence":sequence,"projects":projects,
        "threads":threads});
    if !archived {
        snapshot["archivedThreads"] = json!([]);
    }
    Ok(snapshot)
}

fn snapshot_sequence(db: &Connection) -> rusqlite::Result<i64> {
    db.query_row(
        "SELECT coalesce(max(sequence),0)
         FROM orchestration_events INDEXED BY idx_orchestration_events_application_high_water
         WHERE aggregate_kind = 'project' OR (application_event_version = 2 AND aggregate_kind = 'thread')",
        [],
        |row| row.get(0),
    )
}

fn read_threads(
    db: &Connection,
    archived: bool,
    family_of: Option<&str>,
    for_activity: bool,
) -> Result<Vec<Value>> {
    let visibility = crate::thread_history::LOCAL_VISIBILITY;
    let mut query = db.prepare_cached(&format!(
        "SELECT t.*, latest.run_id AS latest_run, latest.status AS run_status,
                latest.requested_at AS run_requested_at, latest.completed_at AS run_completed_at,
                json_extract(latest.payload_json, '$.startedAt') AS run_started_at,
                activity.status AS activity_status,
                json_extract(activity.payload_json, '$.startedAt') AS activity_started_at,
                (SELECT run_id FROM orchestration_v2_projection_runs
                 WHERE thread_id=t.thread_id AND status IN ('preparing', 'starting', 'running')
                 ORDER BY ordinal DESC LIMIT 1) AS active_run,
                (SELECT max(m.updated_at) FROM orchestration_v2_projection_messages m
                 WHERE m.thread_id=t.thread_id AND m.role='user' AND {published_message}) AS latest_user_at,
                (SELECT max(m.updated_at) FROM orchestration_v2_projection_messages m
                 WHERE m.thread_id=t.thread_id AND m.role='user' AND {published_message}
                   AND COALESCE(json_extract(m.payload_json, '$.createdBy'), 'user')='user') AS latest_authored_at,
                (SELECT count(*) FROM orchestration_v2_projection_turn_items i
                 LEFT JOIN orchestration_v2_projection_runs r ON r.run_id=i.run_id
                 WHERE i.thread_id=t.thread_id AND r.status IS NOT 'rolled_back' AND {visibility}
                   AND (i.turn_item_id NOT GLOB 'migration:v1:turn-item:*' OR {published_item})) AS item_count,
                EXISTS(SELECT 1 FROM orchestration_v2_projection_plans p
                  WHERE p.thread_id=t.thread_id AND p.kind='proposed_plan' AND p.status='active') AS proposed_plan,
                (SELECT json_object('id', q.runtime_request_id, 'kind', q.kind,
                    'createdAt', q.created_at, 'blocking', json(CASE json_extract(q.payload_json, '$.responseCapability.type')
                      WHEN 'message' THEN 'false' ELSE 'true' END))
                 FROM orchestration_v2_projection_runtime_requests q
                 WHERE q.thread_id=t.thread_id AND q.status='pending'
                 ORDER BY (q.kind='user_input'), q.created_at DESC, q.runtime_request_id DESC
                 LIMIT 1) AS pending_request,
                (SELECT json_object('id', card.turn_item_id, 'kind', 'user_input',
                    'createdAt', coalesce(json_extract(card.payload_json, '$.startedAt'), card.updated_at),
                    'blocking', json('true'), 'userOnly', json('true'))
                 FROM orchestration_v2_projection_turn_items card
                 WHERE card.thread_id=t.thread_id AND card.node_id IS NOT NULL AND card.status='waiting'
                   AND ((card.type='secret_request' AND EXISTS (
                     SELECT 1 FROM orchestration_v2_projection_runs r
                     WHERE r.run_id=card.run_id AND r.status IN ('preparing','starting','running','waiting')
                   )) OR (card.type='link_request' AND NOT EXISTS (
                     SELECT 1 FROM orchestration_v2_projection_runs r
                     WHERE r.thread_id=t.thread_id AND r.status='completed'
                       AND r.requested_at > coalesce(json_extract(card.payload_json, '$.startedAt'), card.updated_at)
                   ) AND NOT EXISTS (
                     SELECT 1 FROM orchestration_v2_projection_messages m
                     WHERE m.thread_id=t.thread_id AND m.role='user'
                       AND json_extract(m.payload_json, '$.createdBy')='user'
                       AND m.updated_at > coalesce(json_extract(card.payload_json, '$.startedAt'), card.updated_at)
                   )))
                 ORDER BY card.updated_at DESC, card.turn_item_id DESC LIMIT 1) AS waiting_card,
                CASE WHEN ?3 AND latest.status='completed' AND activity.run_id IS NULL THEN
                  (SELECT json_group_array(json(task.value))
                   FROM orchestration_v2_projection_provider_threads p,
                        json_each(p.payload_json, '$.pendingBackgroundTasks') task
                   WHERE p.thread_id=t.thread_id AND
                     (t.active_provider_thread_id IS NULL OR p.provider_thread_id=t.active_provider_thread_id)
                     AND json_extract(task.value,'$.taskId') <> '')
                END AS pending_background_tasks
         FROM orchestration_v2_projection_threads t
         LEFT JOIN orchestration_v2_projection_runs latest ON latest.run_id = (
             SELECT run_id FROM orchestration_v2_projection_runs WHERE thread_id=t.thread_id
             ORDER BY ordinal DESC LIMIT 1
         )
         LEFT JOIN orchestration_v2_projection_runs activity ON activity.run_id = (
             SELECT run_id FROM orchestration_v2_projection_runs WHERE thread_id=t.thread_id
             AND status IN ('preparing', 'starting', 'running', 'waiting') ORDER BY ordinal DESC LIMIT 1
         )
         WHERE (t.archived_at IS NOT NULL) = ?1 AND t.deleted_at IS NULL
           AND (?2 IS NULL OR CASE WHEN json_valid(t.payload_json)
                 THEN json_extract(t.payload_json, '$.lineage.rootThreadId') END = (
                 SELECT CASE WHEN json_valid(member.payload_json)
                     THEN json_extract(member.payload_json, '$.lineage.rootThreadId') END
                 FROM orchestration_v2_projection_threads member WHERE member.thread_id=?2))
         ORDER BY CASE WHEN ?2 IS NOT NULL THEN t.updated_at END ASC,
                  t.updated_at DESC, t.thread_id ASC",
        published_message = crate::legacy_history::published_message(),
        published_item = crate::legacy_history::published_event("i.thread_id", "i.turn_item_id"),
    ))?;
    let mut rows = query.query(rusqlite::params![archived, family_of, for_activity])?;
    let mut threads = Vec::new();
    while let Some(row) = rows.next()? {
        let mut value = thread(row)?;
        if value["forkedFrom"]["type"] == "run" {
            let id: String = row.get("thread_id")?;
            value["visibleItemCount"] = json!(crate::thread_history::visible(db, &id)?.len());
        }
        if family_of.is_some() {
            let saved: Value = serde_json::from_str(&row.get::<_, String>("payload_json")?)?;
            value["latestUserAuthoredMessageAt"] =
                row.get::<_, Option<String>>("latest_authored_at")?.into();
            value["pullRequests"] = saved
                .get("pullRequests")
                .cloned()
                .unwrap_or_else(|| json!([]));
            value["pendingGuestMessageCount"] = json!(0);
            for field in [
                "latestRunBackgroundWake",
                "latestRunStopRequested",
                "blockedOnThreadWait",
            ] {
                value[field] = json!(false);
            }
            for field in [
                "autoSettleDisabledAt",
                "lastError",
                "lastErrorClass",
                "lastErrorCode",
                "lastTitleRegeneration",
                "lastVisitedAt",
                "limitRecovery",
                "opens",
                "pinOrderKey",
                "pinnedAt",
                "snoozedAt",
                "snoozedUntil",
                "titleRegeneration",
                "unsettledAt",
                "usageLimitResetAt",
            ] {
                value[field] = saved[field].clone();
            }
            family::populate(db, &saved, &mut value)?;
        }
        threads.push(value);
    }
    Ok(threads)
}

fn thread(row: &rusqlite::Row<'_>) -> Result<Value> {
    let text = |key| row.get::<_, Option<String>>(key);
    let saved: Value = serde_json::from_str(&row.get::<_, String>("payload_json")?)?;
    let mut selection = saved["modelSelection"].clone();
    if selection.get("instanceId").is_none() && selection.is_object() {
        selection["instanceId"] = text("provider_instance_id")?.into();
    }
    let mut pending = text("pending_request")?
        .as_deref()
        .map(serde_json::from_str::<Value>)
        .transpose()?;
    if pending
        .as_ref()
        .is_none_or(|request| request["kind"] == "user_input")
        && let Some(card) = text("waiting_card")?
    {
        let card: Value = serde_json::from_str(&card)?;
        if pending
            .as_ref()
            .is_none_or(|request| card["createdAt"].as_str() >= request["createdAt"].as_str())
        {
            pending = Some(card);
        }
    }
    let activity_status = text("activity_status")?;
    let item_count = row.get::<_, i64>("item_count")?;
    // shortcut: the shell counts local items until attempt visibility and inherited history are ported.
    let mut thread = json!({
        "id":text("thread_id")?, "projectId":text("project_id")?, "title":text("title")?,
        "createdBy":saved["createdBy"].as_str().unwrap_or("user"),
        "creationSource":saved["creationSource"].as_str().unwrap_or("web"),
        "providerInstanceId":selection["instanceId"], "modelSelection":selection,
        "runtimeMode":text("runtime_mode")?, "interactionMode":text("interaction_mode")?,
        "lineage":saved["lineage"], "branch":saved["branch"], "worktreePath":saved["worktreePath"],
        "forkedFrom":saved["forkedFrom"], "activeProviderThreadId":text("active_provider_thread_id")?,
        "latestRunId":text("latest_run")?, "status":text("run_status")?.as_deref().unwrap_or("idle"),
        "latestRunRequestedAt":text("run_requested_at")?, "latestRunStartedAt":text("run_started_at")?,
        "latestRunCompletedAt":text("run_completed_at")?, "activeRunId":text("active_run")?,
        "activityRunStatus":activity_status, "activityRunStartedAt":text("activity_started_at")?,
        "pendingRuntimeRequest":pending, "latestVisibleMessage":null,
        "latestUserMessageAt":text("latest_user_at")?,
        "hasActionableProposedPlan":row.get::<_, bool>("proposed_plan")?,
        "itemCount":item_count, "visibleItemCount":item_count,
        "createdAt":text("created_at")?, "updatedAt":text("updated_at")?,
        "archivedAt":text("archived_at")?, "deletedAt":text("deleted_at")?,
        "settledOverride":saved["settledOverride"], "settledAt":saved["settledAt"],
    });
    if let Some(tasks) = text("pending_background_tasks")? {
        thread["pendingBackgroundTasks"] = serde_json::from_str(&tasks)?;
    }
    for field in [
        "pullRequests",
        "linkedPullRequest",
        "branchPullRequest",
        "issues",
        "historyOrigin",
        "linkOrigin",
        "delegatedFrom",
        "workflowRun",
        "handoff",
        "snoozedUntil",
        "snoozedAt",
        "unsettledAt",
        "pinnedAt",
        "autoSettleDisabledAt",
        "pinOrderKey",
        "activeOrderKey",
        "tags",
        "toolOverrides",
        "lastVisitedAt",
        "opens",
        "titleRegeneration",
        "lastTitleRegeneration",
        "limitRecovery",
    ] {
        if let Some(value) = saved.get(field) {
            thread[field] = value.clone();
        }
    }
    Ok(thread)
}
