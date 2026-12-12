use super::*;

#[derive(serde::Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum SourcePoint {
    LatestStable,
    Run { run_id: String },
    Checkpoint { checkpoint_id: String },
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Fork {
    #[serde(rename = "type")]
    kind: String,
    command_id: String,
    source_thread_id: String,
    target_thread_id: String,
    source_point: SourcePoint,
    created_by: String,
    creation_source: String,
    title: Option<String>,
    #[serde(default)]
    side_chat: bool,
    created_at: Option<String>,
}

pub(super) fn dispatch(dir: &Path, input: &Value, authorized: impl Fn() -> bool) -> Result<Value> {
    let command: Fork = serde_json::from_value(input.clone())?;
    let (source, target) = (&command.source_thread_id, &command.target_thread_id);
    if command.kind != "thread.fork"
        || command.created_by != "user"
        || !matches!(command.creation_source.as_str(), "web" | "mobile")
        || [source, target, &command.command_id]
            .iter()
            .any(|id| !valid_browser_id(id))
        || command
            .title
            .as_ref()
            .is_some_and(|title| !valid_browser_id(title))
    {
        return Err("Invalid fork request".into());
    }
    let mut db = open(dir)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !authorized() {
        return Err("Missing orchestration permission".into());
    }
    let key = serde_json::to_string(&("browser.dispatch", &command.command_id))?;
    if let Some(result) = request_receipt(&tx, &key, input)? {
        return Ok(result);
    }
    if tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_threads WHERE thread_id=?1)",
        [target],
        |row| row.get::<_, bool>(0),
    )? {
        return Err(THREAD_ID_TAKEN.into());
    }
    let (raw, driver): (String, String) = tx.query_row(
        "SELECT t.payload_json,t.default_provider FROM orchestration_v2_projection_threads t
         JOIN projection_projects p ON p.project_id=t.project_id
         WHERE t.thread_id=?1 AND t.deleted_at IS NULL AND p.deleted_at IS NULL AND p.archived_at IS NULL",
        [source], |row| Ok((row.get(0)?,row.get(1)?))).optional()?.ok_or("Fork source thread is unavailable")?;
    let mut thread: Value = serde_json::from_str(&raw)?;
    if command.side_chat {
        if thread["lineage"]["sideChat"] == true {
            return Err("A side chat cannot start another side chat.".into());
        }
        if thread["lineage"]["relationshipToParent"] == "subagent"
            || !thread["delegatedFrom"].is_null()
        {
            return Err("A subagent cannot start a side chat.".into());
        }
        if tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runs r
             WHERE r.thread_id=?1 AND r.status='preparing'
               AND json_extract(r.payload_json,'$.workspacePreparation') IS NOT NULL)",
            [source],
            |row| row.get::<_, bool>(0),
        )? {
            return Err("Start the side chat once the source worktree is set up.".into());
        }
    }
    let (point, point_id) = match &command.source_point {
        SourcePoint::LatestStable => ("latest_stable", None),
        SourcePoint::Run { run_id } => ("run", Some(run_id)),
        SourcePoint::Checkpoint { checkpoint_id } => ("checkpoint", Some(checkpoint_id)),
    };
    if point_id.is_some_and(|id| !valid_browser_id(id)) {
        return Err("Invalid fork source point id".into());
    }
    let run: Option<(String, i64, String, String, String)> = tx.query_row(
        "SELECT r.run_id,r.ordinal,r.status,r.provider_instance_id,r.payload_json
         FROM orchestration_v2_projection_runs r
         WHERE r.thread_id=?1 AND (
           (?2='latest_stable' AND r.status='completed'
             AND (json_extract(r.payload_json,'$.checkpointId') IS NOT NULL
                  OR EXISTS (SELECT 1 FROM native_provider_jobs j WHERE j.run_id=r.run_id AND j.state='completed')))
           OR (?2='run' AND r.run_id=?3)
           OR (?2='checkpoint' AND EXISTS (SELECT 1 FROM orchestration_v2_projection_checkpoints c
               WHERE c.thread_id=?1 AND c.run_id=r.run_id AND c.checkpoint_id=?3)))
         ORDER BY r.ordinal DESC LIMIT 1",
        params![source,point,point_id], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?))).optional()?;
    if run.is_none() && !(command.side_chat && point == "latest_stable") {
        return Err(format!("No stable source run was found for fork source {point}.").into());
    }
    let mut source_point = json!({"threadId":source});
    let mut forked_from = Value::Null;
    let source_provider = if let Some((run_id, _, status, provider, raw_run)) = &run {
        if !matches!(
            status.as_str(),
            "completed" | "waiting" | "failed" | "interrupted" | "cancelled"
        ) {
            return Err(format!("Fork source run {run_id} is {status}; in-progress and rolled-back runs cannot be forked.").into());
        }
        let run: Value = serde_json::from_str(raw_run)?;
        source_point["runId"] = run_id.clone().into();
        for field in ["checkpointId", "providerThreadId"] {
            if let Some(value) = run[field].as_str() {
                source_point[field] = value.into();
            }
        }
        forked_from = json!({"type":"run","threadId":source,"runId":run_id});
        Value::String(provider.clone())
    } else {
        thread["providerInstanceId"].clone()
    };
    let at = command
        .created_at
        .as_deref()
        .map(chrono::DateTime::parse_from_rfc3339)
        .transpose()?
        .map_or_else(now, |date| {
            date.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        });
    let root = thread["lineage"]["rootThreadId"]
        .as_str()
        .unwrap_or(source)
        .to_owned();
    let title = command
        .title
        .unwrap_or_else(|| format!("{} fork", thread["title"].as_str().unwrap_or("Thread")));
    let payload = thread.as_object_mut().ok_or("Invalid source thread")?;
    for field in ["delegatedFrom", "workflowRun", "handoff"] {
        payload.remove(field);
    }
    for field in [
        "activeProviderThreadId",
        "titleRegeneration",
        "archivedAt",
        "settledOverride",
        "settledAt",
        "snoozedUntil",
        "snoozedAt",
        "lastSnoozeWakeAt",
        "pinnedAt",
        "pinOrderKey",
        "activeOrderKey",
        "autoSettleDisabledAt",
        "guestShare",
        "lastVisitedAt",
        "opens",
        "deletedAt",
    ] {
        payload.insert(field.into(), Value::Null);
    }
    if let Some(links) = thread.get_mut("pullRequests").and_then(Value::as_array_mut) {
        for link in links {
            if let Some(link) = link.as_object_mut() {
                link.remove("watch");
            }
        }
    }
    thread["id"] = target.clone().into();
    thread["title"] = title.into();
    thread["createdBy"] = command.created_by.clone().into();
    thread["creationSource"] = command.creation_source.into();
    thread["titleRenamed"] = false.into();
    thread["lineage"] =
        json!({"parentThreadId":source,"relationshipToParent":"fork","rootThreadId":root});
    if command.side_chat {
        thread["lineage"]["sideChat"] = true.into();
    }
    thread["forkedFrom"] = forked_from;
    thread["createdAt"] = at.clone().into();
    thread["updatedAt"] = at.clone().into();
    projection::insert_thread(&tx, &thread, &driver, &at)?;
    if let Some((_, ordinal, _, _, _)) = run {
        tx.execute(
            "UPDATE orchestration_v2_projection_threads SET fork_run_ids_json=(
                SELECT json_group_array(run_id) FROM orchestration_v2_projection_runs
                WHERE thread_id=?1 AND ordinal<=?2 AND status<>'rolled_back') WHERE thread_id=?3",
            params![source, ordinal, target],
        )?;
    }
    let mut transfer = json!({
        "id":id(),"type":"fork","sourceThreadId":source,"targetThreadId":target,"sourcePoint":source_point,
        "basePoint":null,"sourceProviderInstanceId":source_provider,"targetProviderInstanceId":null,
        "targetRunId":null,"status":"pending","resolution":null,"createdBy":command.created_by,
        "error":"Source provider thread does not expose a strong native thread ref.",
        "createdAt":at,"updatedAt":at,"consumedAt":null,
    });
    merge_back::save(&tx, &mut transfer, &at, "context-transfer.created")?;
    let result = command_result(&tx, target)?;
    save_receipt(&tx, &key, input, &result)?;
    tx.commit()?;
    Ok(result)
}

pub(super) fn pending(db: &Connection, target: &str) -> Result<Option<Value>> {
    let raw: Option<String> = db.query_row(
        "SELECT payload_json FROM orchestration_v2_projection_context_transfers
         WHERE target_thread_id=?1 AND type='fork' AND status='pending' ORDER BY updated_at DESC LIMIT 1",
        [target], |row| row.get(0)).optional()?;
    Ok(raw.map(|raw| serde_json::from_str(&raw)).transpose()?)
}

pub(super) struct NativeSource {
    pub session: String,
    pub cursor: Option<String>,
}

pub(super) fn native_source(
    db: &Connection,
    transfer: &Value,
    target: &str,
    instance: &str,
) -> Result<Option<NativeSource>> {
    let source = db.query_row(
        "SELECT CASE WHEN owner.instance=?3 AND NOT EXISTS (
             SELECT 1 FROM orchestration_v2_projection_runs later
             WHERE later.thread_id=r.thread_id AND later.ordinal>r.ordinal
               AND json_extract(later.payload_json,'$.startedAt') IS NOT NULL
           ) THEN n.native_session END, boundary.session, boundary.cursor
         FROM orchestration_v2_projection_runs r
         LEFT JOIN native_provider_threads n ON n.thread_id=r.thread_id
         LEFT JOIN native_provider_owner owner ON owner.thread_id=r.thread_id
         LEFT JOIN native_provider_boundaries boundary ON boundary.run_id=r.run_id
         JOIN orchestration_v2_projection_threads target ON target.thread_id=?4
         JOIN orchestration_v2_projection_threads source ON source.thread_id=r.thread_id
         WHERE r.thread_id=?1 AND r.run_id=?2 AND r.status='completed'
           AND r.provider_instance_id=?3 AND source.project_id=target.project_id
           AND json_extract(source.payload_json,'$.worktreePath') IS json_extract(target.payload_json,'$.worktreePath')
           AND coalesce(json_extract(target.payload_json,'$.lineage.sideChat'),0)=0",
        params![transfer["sourceThreadId"].as_str(),transfer["sourcePoint"]["runId"].as_str(),instance,target],
        |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?))).optional()?;
    let Some((head, session, cursor)) = source else {
        return Ok(None);
    };
    // A recorded cursor remains exact if the source starts another turn after this read.
    Ok(session
        .zip(cursor)
        .map(|(session, cursor)| NativeSource {
            session,
            cursor: Some(cursor),
        })
        .or_else(|| {
            head.map(|session| NativeSource {
                session,
                cursor: None,
            })
        }))
}

pub(super) fn consume_native(
    tx: &Transaction,
    mut transfer: Value,
    run: &str,
    session: &str,
    instance: &str,
    driver: &str,
    at: &str,
) -> Result<()> {
    transfer["targetProviderInstanceId"] = instance.into();
    transfer["targetRunId"] = run.into();
    transfer["status"] = "consumed".into();
    transfer["resolution"] = json!({"strategy":"native_fork","providerThreadRef":{"driver":driver,"nativeId":session,"strength":"strong"}});
    transfer["error"] = Value::Null;
    transfer["consumedAt"] = at.into();
    merge_back::save(tx, &mut transfer, at, "context-transfer.updated")
}
