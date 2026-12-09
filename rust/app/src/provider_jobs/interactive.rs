use super::*;
use serde::Deserialize;

pub(super) fn respond(dir: &Path, input: &Value, authorized: impl Fn() -> bool) -> Result<Value> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields, rename_all = "camelCase")]
    struct Response {
        #[serde(rename = "type")]
        _kind: String,
        command_id: String,
        thread_id: String,
        request_id: String,
        decision: Option<String>,
        answers: Option<serde_json::Map<String, Value>>,
    }

    let response = Response::deserialize(input)?;
    if [
        &response.command_id,
        &response.thread_id,
        &response.request_id,
    ]
    .iter()
    .any(|id| !valid_browser_id(id))
    {
        return Err("Invalid runtime request identifier".into());
    }
    let mut db = open(dir)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !authorized() {
        return Err("Missing orchestration permission".into());
    }
    let key = browser_request_key(false, &response.command_id)?;
    if let Some(receipt) = request_receipt(&tx, &key, input)? {
        return Ok(receipt);
    }
    let (rid, raw, item): (String, String, String) = tx
        .query_row(
            "SELECT n.run_id, q.payload_json, i.payload_json
         FROM orchestration_v2_projection_runtime_requests q
         JOIN orchestration_v2_projection_nodes n USING(node_id)
         JOIN orchestration_v2_projection_runs r ON r.run_id=n.run_id
         JOIN orchestration_v2_projection_turn_items i ON i.node_id=n.node_id
         JOIN native_provider_jobs j ON j.run_id=r.run_id
         JOIN orchestration_v2_projection_threads t ON t.thread_id=q.thread_id
         JOIN projection_projects p ON p.project_id=t.project_id
         WHERE q.runtime_request_id=?1 AND q.thread_id=?2 AND q.status='pending'
           AND r.status='running' AND j.state='running' AND n.status='waiting'
           AND NOT EXISTS(SELECT 1 FROM native_provider_restarts restart WHERE restart.run_id=r.run_id)
           AND t.archived_at IS NULL AND t.deleted_at IS NULL
           AND p.archived_at IS NULL AND p.deleted_at IS NULL
           AND json_extract(q.payload_json,'$.responseCapability.type')='live'
           AND json_extract(q.payload_json,'$.nativeRequestRef.driver')='codex'",
            params![response.request_id, response.thread_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?
        .ok_or("No pending Codex request in this thread")?;

    let mut request: Value = serde_json::from_str(&raw)?;
    let decision = response.decision.as_deref();
    if request["kind"] == "user_input" {
        match (decision, response.answers) {
            (Some("cancel"), None) => {}
            (None, Some(answers)) => {
                let item: Value = serde_json::from_str(&item)?;
                let mut normalized = serde_json::Map::new();
                for (id, value) in answers {
                    if !item["questions"].as_array().is_some_and(|questions| {
                        questions.iter().any(|question| question["id"] == id)
                    }) {
                        return Err("Unknown Codex question identifier".into());
                    }
                    let value = value.get("answers").unwrap_or(&value);
                    let strings = if let Some(text) = value.as_str() {
                        vec![text.to_owned()]
                    } else {
                        value
                            .as_array()
                            .ok_or("Expected a string or list of strings")?
                            .iter()
                            .map(|text| {
                                text.as_str()
                                    .map(str::to_owned)
                                    .ok_or("Expected a string answer")
                            })
                            .collect::<std::result::Result<Vec<_>, _>>()?
                    };
                    normalized.insert(id, json!(strings));
                }
                request["answers"] = Value::Object(normalized);
            }
            _ => return Err("Answer the question or cancel the request".into()),
        }
    } else if response.answers.is_some()
        || !matches!(
            decision,
            Some("accept" | "acceptForSession" | "acceptAlways" | "decline" | "cancel")
        )
    {
        return Err("An approval requires a valid decision".into());
    }
    if let Some(decision) = decision {
        request["decision"] = decision.into();
    }
    finish(
        &tx,
        &response.thread_id,
        &rid,
        &mut request,
        "resolved",
        matches!(decision, Some("decline" | "cancel")),
        &now(),
    )?;
    let result = control::commit(tx, &response.thread_id, &key, input)?;
    publish_projection(&response.thread_id);
    Ok(result)
}

pub(super) fn poll(db: &Connection, rid: &str, id: &str) -> Result<Option<Value>> {
    let raw: Option<String> = db
        .query_row(
            "SELECT q.payload_json FROM orchestration_v2_projection_runtime_requests q
         JOIN orchestration_v2_projection_nodes n USING(node_id)
         WHERE q.runtime_request_id=?1 AND n.run_id=?2 AND q.status='resolved'",
            params![id, rid],
            |row| row.get(0),
        )
        .optional()?;
    raw.map(|raw| serde_json::from_str(&raw).map_err(Into::into))
        .transpose()
}

pub(super) fn cancel(tx: &Transaction, tid: &str, rid: &str, at: &str) -> Result<()> {
    let rows = tx
        .prepare(
            "SELECT q.payload_json FROM orchestration_v2_projection_runtime_requests q
         JOIN orchestration_v2_projection_nodes n USING(node_id)
         WHERE n.run_id=?1 AND q.status='pending'
           AND json_extract(q.payload_json,'$.responseCapability.type')='live'",
        )?
        .query_map([rid], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for raw in rows {
        finish(
            tx,
            tid,
            rid,
            &mut serde_json::from_str(&raw)?,
            "cancelled",
            true,
            at,
        )?;
    }
    Ok(())
}

fn finish(
    tx: &Transaction,
    tid: &str,
    rid: &str,
    request: &mut Value,
    status: &str,
    cancelled: bool,
    at: &str,
) -> Result<()> {
    let request_id = request["id"]
        .as_str()
        .ok_or("Missing runtime request id")?
        .to_owned();
    let node_id = request["nodeId"]
        .as_str()
        .ok_or("Missing runtime request node")?
        .to_owned();
    request["status"] = status.into();
    request["resolvedAt"] = at.into();
    tx.execute(
        "UPDATE orchestration_v2_projection_runtime_requests SET status=?2,resolved_at=?3,payload_json=?4
         WHERE runtime_request_id=?1",
        params![request_id, status, at, request.to_string()],
    )?;
    projection::event(tx, tid, Some(rid), "runtime-request.updated", request, at)?;
    let state = if cancelled { "cancelled" } else { "completed" };
    let node: String = tx.query_row(
        "UPDATE orchestration_v2_projection_nodes SET status=?2,completed_at=?3,
           payload_json=json_set(payload_json,'$.status',?2,'$.completedAt',?3)
         WHERE node_id=?1 RETURNING payload_json",
        params![node_id, state, at],
        |row| row.get(0),
    )?;
    projection::event(
        tx,
        tid,
        Some(rid),
        "node.updated",
        &serde_json::from_str(&node)?,
        at,
    )?;
    let item: String = tx.query_row(
        "UPDATE orchestration_v2_projection_turn_items SET status=?2,updated_at=?3,
           payload_json=json_set(payload_json,'$.status',?2,'$.completedAt',?3,'$.updatedAt',?3)
         WHERE node_id=?1 RETURNING payload_json",
        params![node_id, state, at],
        |row| row.get(0),
    )?;
    projection::event(
        tx,
        tid,
        Some(rid),
        "turn-item.updated",
        &serde_json::from_str(&item)?,
        at,
    )?;
    Ok(())
}
