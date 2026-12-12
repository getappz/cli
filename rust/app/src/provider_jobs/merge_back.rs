use super::*;

pub(super) fn dispatch(dir: &Path, input: &Value, authorized: impl Fn() -> bool) -> Result<Value> {
    let field = |name: &str| {
        input[name]
            .as_str()
            .filter(|value| valid_browser_id(value))
            .ok_or("Invalid merge-back identifier")
    };
    let (source, target, command) = (
        field("sourceThreadId")?,
        field("targetThreadId")?,
        field("commandId")?,
    );
    if source == target
        || !matches!(
            (
                input["createdBy"].as_str(),
                input["creationSource"].as_str()
            ),
            (Some("user"), Some("web" | "mobile")) | (Some("agent"), Some("mcp"))
        )
    {
        return Err("Invalid merge-back request".into());
    }
    let mut db = open(dir)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !authorized() {
        return Err("Missing orchestration permission".into());
    }
    let key = serde_json::to_string(&("browser.dispatch", command))?;
    if let Some(result) = request_receipt(&tx, &key, input)? {
        return Ok(result);
    }
    let target_provider: Option<String> = tx.query_row(
        "SELECT t.provider_instance_id FROM orchestration_v2_projection_threads t
         JOIN orchestration_v2_projection_threads s ON s.thread_id=?1 AND s.project_id=t.project_id
         JOIN projection_projects p ON p.project_id=t.project_id
         WHERE t.thread_id=?2 AND t.archived_at IS NULL AND t.deleted_at IS NULL AND s.deleted_at IS NULL
           AND p.archived_at IS NULL AND p.deleted_at IS NULL
           AND json_extract(s.payload_json,'$.lineage.parentThreadId')=?2
           AND json_extract(s.payload_json,'$.lineage.relationshipToParent')='fork'",
        params![source,target], |row| row.get(0)).optional()?;
    let Some(target_provider) = target_provider else {
        let fork: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_threads WHERE thread_id=?1
               AND json_extract(payload_json,'$.lineage.parentThreadId')=?2
               AND json_extract(payload_json,'$.lineage.relationshipToParent')='fork')",
            params![source, target],
            |row| row.get(0),
        )?;
        return Err(if fork {
            "Source must be a fork of an active target thread in the same project".into()
        } else {
            format!("Thread {source} is not a fork of {target}.").into()
        });
    };
    if tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runs WHERE thread_id=?1
           AND status IN ('queued','preparing','starting','running','waiting'))",
        [target],
        |row| row.get::<_, bool>(0),
    )? {
        return Err("Finish or stop the target thread's active work and clear its queue before merging back.".into());
    }
    let point = &input["sourcePoint"];
    let (run, provider): (String, String) = tx.query_row(
        "SELECT r.run_id,r.provider_instance_id FROM orchestration_v2_projection_runs r
         WHERE r.thread_id=?1 AND (
           (?2='latest_stable' AND r.status='completed'
             AND (json_extract(r.payload_json,'$.checkpointId') IS NOT NULL
                  OR EXISTS (SELECT 1 FROM native_provider_jobs j WHERE j.run_id=r.run_id AND j.state='completed')))
           OR (r.status IN ('completed','waiting') AND ((?2='run' AND r.run_id=?3)
               OR (?2='checkpoint' AND EXISTS (SELECT 1 FROM orchestration_v2_projection_checkpoints c
                 WHERE c.thread_id=?1 AND c.run_id=r.run_id AND c.checkpoint_id=?3)))))
         ORDER BY r.ordinal DESC LIMIT 1",
        params![source,point["type"].as_str(),point["runId"].as_str().or(point["checkpointId"].as_str())],
        |row| Ok((row.get(0)?,row.get(1)?))).optional()?.ok_or_else(|| {
            let kind = point["type"].as_str().unwrap_or_default();
            format!("No stable source run was found for merge-back source {kind}.")
        })?;
    let base: String = tx
        .query_row(
            "SELECT payload_json FROM orchestration_v2_projection_context_transfers
         WHERE source_thread_id=?1 AND target_thread_id=?2 AND type='fork'
         ORDER BY updated_at DESC LIMIT 1",
            params![target, source],
            |row| row.get(0),
        )
        .optional()?
        .ok_or("No fork transfer exists between these threads")?;
    let base: Value = serde_json::from_str(&base)?;
    let at = now();
    let transfer_id = id();
    if let Some(previous) = pending(&tx, target)? {
        if previous["sourceThreadId"] != source {
            return Err(format!("Thread {target} already has pending context from another side chat or fork. Send a message there first.").into());
        }
        let mut previous = previous;
        previous["status"] = "superseded".into();
        previous["error"] = format!("Superseded by merge-back transfer {transfer_id}.").into();
        save(&tx, &mut previous, &at, "context-transfer.updated")?;
    }
    let mut transfer = json!({
        "id":transfer_id,"type":"merge_back","sourceThreadId":source,"targetThreadId":target,
        "sourcePoint":{"threadId":source,"runId":run},"basePoint":base["sourcePoint"],
        "sourceProviderInstanceId":provider,"targetProviderInstanceId":target_provider,
        "targetRunId":null,"status":"pending","resolution":null,"createdBy":input["createdBy"],
        "error":null,"createdAt":at,"updatedAt":at,"consumedAt":null,
    });
    save(&tx, &mut transfer, &at, "context-transfer.created")?;
    let result = command_result(&tx, target)?;
    save_receipt(&tx, &key, input, &result)?;
    tx.commit()?;
    Ok(result)
}

pub(super) fn pending(db: &Connection, thread: &str) -> Result<Option<Value>> {
    let mut query = db.prepare(
        "SELECT payload_json FROM orchestration_v2_projection_context_transfers
         WHERE target_thread_id=?1 AND type='merge_back' AND status='pending' ORDER BY updated_at DESC LIMIT 2",
    )?;
    let mut rows = query.query([thread])?;
    let Some(first) = rows.next()? else {
        return Ok(None);
    };
    let result: Value = serde_json::from_str(first.get_ref(0)?.as_str()?)?;
    if let Some(second) = rows.next()? {
        let other: Value = serde_json::from_str(second.get_ref(0)?.as_str()?)?;
        if other["sourceThreadId"] != result["sourceThreadId"] {
            return Err("The thread has pending merge-back context from multiple forks.".into());
        }
    }
    Ok(Some(result))
}

pub(super) fn save(tx: &Transaction, transfer: &mut Value, at: &str, kind: &str) -> Result<()> {
    transfer["updatedAt"] = at.into();
    let target = transfer["targetThreadId"]
        .as_str()
        .ok_or("Missing transfer target")?;
    let run = transfer["targetRunId"].as_str();
    tx.execute(
        "INSERT INTO orchestration_v2_projection_context_transfers
         (context_transfer_id,source_thread_id,target_thread_id,target_run_id,type,status,source_provider,target_provider,updated_at,payload_json)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
         ON CONFLICT(context_transfer_id) DO UPDATE SET target_run_id=excluded.target_run_id,
           status=excluded.status,target_provider=excluded.target_provider,
           updated_at=excluded.updated_at,payload_json=excluded.payload_json",
        params![transfer["id"].as_str(),transfer["sourceThreadId"].as_str(),target,run,transfer["type"].as_str(),
                transfer["status"].as_str(),transfer["sourceProviderInstanceId"].as_str(),
                transfer["targetProviderInstanceId"].as_str(),at,transfer.to_string()],
    )?;
    projection::event(tx, target, run, kind, transfer, at)
}

pub(super) fn prepare(db: &Connection, transfer: &Value, target: &str, rid: &str) -> Result<Value> {
    let source = transfer["sourceThreadId"]
        .as_str()
        .ok_or("Missing merge-back source")?;
    let run = transfer["sourcePoint"]["runId"]
        .as_str()
        .ok_or("Missing merge-back source run")?;
    let through: i64 = db.query_row(
        "SELECT r.ordinal FROM orchestration_v2_projection_runs r
         JOIN orchestration_v2_projection_threads s ON s.thread_id=r.thread_id
         JOIN orchestration_v2_projection_threads t ON t.thread_id=?3 AND t.project_id=s.project_id
         WHERE r.thread_id=?1 AND r.run_id=?2 AND s.deleted_at IS NULL AND r.status IN ('completed','waiting')
           AND json_extract(s.payload_json,'$.lineage.parentThreadId')=?3
           AND json_extract(s.payload_json,'$.lineage.relationshipToParent')='fork'",
        params![source,run,target], |row| row.get(0)).optional()?.ok_or("Merge-back source is no longer available")?;
    let mut seen = std::collections::BTreeSet::from([target.to_owned()]);
    let (items, from, _) = handoff::read_lineage(db, source, through, None, &mut seen)?;
    Ok(handoff::prepare_handoff(
        handoff::Strategy::ForkDelta,
        handoff::Source {
            thread: source,
            from,
            through,
            items: &items,
        },
        handoff::Target {
            thread: target,
            run: rid,
            transfer: transfer["id"].as_str(),
            from_provider_threads: &[],
            provider_thread: target,
            now: &now(),
        },
    ))
}

pub(super) fn consume(
    tx: &Transaction,
    mut transfer: Value,
    mut handoff: Value,
    session: &str,
    instance: &str,
    at: &str,
) -> Result<()> {
    let thread = transfer["targetThreadId"]
        .as_str()
        .ok_or("Missing transfer target")?
        .to_owned();
    let run = handoff["targetRunId"]
        .as_str()
        .ok_or("Missing handoff run")?
        .to_owned();
    let handoff_id = handoff["id"]
        .as_str()
        .ok_or("Missing handoff id")?
        .to_owned();
    let provider_thread = format!("native:{instance}:{session}");
    handoff["toProviderThreadId"] = provider_thread.clone().into();
    handoff["delivery"] = json!({"nativeThreadId":session,"status":"inline","itemIds":[]});
    tx.execute(
        "INSERT INTO orchestration_v2_projection_context_handoffs
         (context_handoff_id,thread_id,target_run_id,to_provider_thread_id,strategy,status,updated_at,payload_json)
         VALUES (?1,?2,?3,?4,?5,'ready',?6,?7)",
        params![handoff_id,thread,run,provider_thread,handoff["strategy"].as_str(),at,handoff.to_string()])?;
    tx.execute(
        "UPDATE orchestration_v2_projection_runs
         SET payload_json=json_set(payload_json,'$.contextHandoffId',?2) WHERE run_id=?1",
        params![run, handoff_id],
    )?;
    projection::event(
        tx,
        &thread,
        Some(&run),
        "context-handoff.updated",
        &handoff,
        at,
    )?;
    transfer["targetProviderInstanceId"] = instance.into();
    transfer["targetRunId"] = run.into();
    transfer["status"] = "consumed".into();
    let strategy = if transfer["type"] == "fork" {
        "portable_context"
    } else {
        "fork_delta_context"
    };
    transfer["resolution"] = json!({"strategy":strategy,"contextHandoffId":handoff_id});
    transfer["error"] = Value::Null;
    transfer["consumedAt"] = at.into();
    save(tx, &mut transfer, at, "context-transfer.updated")
}
