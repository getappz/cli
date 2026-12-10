//! Approval requests use the same thread projection and command receipts as browser turns.
use super::*;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Response<'a> {
    #[serde(rename = "type")]
    _kind: &'a str,
    command_id: &'a str,
    thread_id: &'a str,
    request_id: &'a str,
    decision: &'a str,
}

pub(super) fn dispatch(dir: &Path, input: &Value, authorized: impl Fn() -> bool) -> Result<Value> {
    let response = Response::deserialize(input)?;
    if ![response.command_id, response.thread_id, response.request_id]
        .into_iter()
        .all(valid_browser_id)
    {
        return Err("Invalid approval response identifiers".into());
    }
    let mut db = open(dir)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !authorized() {
        return Err("Missing orchestration permission".into());
    }
    let key = browser_request_key(false, response.command_id)?;
    if let Some(receipt) = request_receipt(&tx, &key, input)? {
        return Ok(receipt);
    }
    let (rid, raw, item): (String, String, String) = tx
        .query_row(
            "SELECT r.run_id,q.payload_json,i.payload_json
         FROM orchestration_v2_projection_runtime_requests q
         JOIN orchestration_v2_projection_nodes n USING(node_id)
         JOIN orchestration_v2_projection_turn_items i USING(node_id)
         JOIN orchestration_v2_projection_runs r ON r.run_id=n.run_id AND r.thread_id=q.thread_id
         JOIN orchestration_v2_projection_threads t ON t.thread_id=q.thread_id
         JOIN projection_projects p ON p.project_id=t.project_id
         WHERE q.runtime_request_id=?1 AND q.thread_id=?2 AND q.kind='permission'
           AND q.status='pending' AND r.status='running'
           AND t.archived_at IS NULL AND t.deleted_at IS NULL
           AND p.archived_at IS NULL AND p.deleted_at IS NULL",
            params![response.request_id, response.thread_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?
        .ok_or("This approval is no longer pending")?;
    let item: Value = serde_json::from_str(&item)?;
    if !item["options"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|option| option["decision"] == response.decision)
    {
        return Err("The provider did not offer this approval decision".into());
    }
    let request = serde_json::from_str(&raw)?;
    finish(
        &tx,
        response.thread_id,
        &rid,
        request,
        Some(response.decision),
    )?;
    let result = control::commit(tx, response.thread_id, &key, input)?;
    publish_projection(response.thread_id);
    Ok(result)
}

pub(crate) fn ask(
    scope: Option<&(PathBuf, String)>,
    provider: Provider,
    prompt: &str,
    options: &[Value],
    active: &impl Fn() -> bool,
) -> Result<Option<String>> {
    let Some((dir, rid)) = scope else {
        return Ok(None);
    };
    if !active() || options.is_empty() {
        return Ok(None);
    }
    let mut db = open(dir)?;
    let (tid, request) = {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (tid, thread, turn): (String, String, String) = tx.query_row(
            "SELECT r.thread_id,a.provider_thread_id,t.provider_turn_id
             FROM orchestration_v2_projection_runs r
             JOIN orchestration_v2_projection_run_attempts a ON a.attempt_id=json_extract(r.payload_json,'$.activeAttemptId')
             JOIN orchestration_v2_projection_provider_turns t ON t.run_attempt_id=a.attempt_id
             WHERE r.run_id=?1 AND r.status='running' AND t.status='running'",
            [rid], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).optional()?.ok_or("Provider approval has no active turn")?;
        let native = provider_turn::Native {
            thread,
            turn,
            driver: provider.driver(),
        };
        let request = id();
        let at = now();
        let node = provider_turn::approval_item(
            &tx, rid, &native, &request, prompt, options, "waiting", &at,
        )?;
        let payload = json!({
            "id":request,"nodeId":node,"providerTurnId":native.turn,"nativeRequestRef":null,
            "kind":"permission","status":"pending","createdAt":at,"resolvedAt":null,
            "responseCapability":{"type":"live","providerSessionId":native.thread},
        });
        tx.execute("INSERT INTO orchestration_v2_projection_runtime_requests
            (runtime_request_id,thread_id,node_id,provider_turn_id,kind,status,created_at,payload_json)
            VALUES (?1,?2,?3,?4,'permission','pending',?5,?6)",
            params![request, tid, node, native.turn, at, payload.to_string()])?;
        projection::event(
            &tx,
            &tid,
            Some(rid),
            "runtime-request.updated",
            &payload,
            &at,
        )?;
        tx.commit()?;
        (tid, request)
    };
    publish_projection(&tid);
    let deadline = std::time::Instant::now() + Duration::from_secs(5 * 60);
    while active() && std::time::Instant::now() < deadline {
        let payload = load(&db, &request)?;
        if payload["status"] != "pending" {
            return Ok(payload["decision"].as_str().map(str::to_owned));
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let payload = load(&tx, &request)?;
    let decision = if payload["status"] == "pending" {
        finish(&tx, &tid, rid, payload, None)?;
        None
    } else if active() {
        payload["decision"].as_str().map(str::to_owned)
    } else {
        None
    };
    tx.commit()?;
    publish_projection(&tid);
    Ok(decision)
}

fn load(db: &Connection, request: &str) -> Result<Value> {
    let raw: String = db.query_row(
        "SELECT payload_json FROM orchestration_v2_projection_runtime_requests WHERE runtime_request_id=?1",
        [request], |row| row.get(0),
    )?;
    Ok(serde_json::from_str(&raw)?)
}

fn finish(
    tx: &Transaction,
    tid: &str,
    rid: &str,
    mut payload: Value,
    decision: Option<&str>,
) -> Result<()> {
    let at = now();
    let status = if decision.is_some() {
        "resolved"
    } else {
        "cancelled"
    };
    let item_status = if decision.is_some() {
        "completed"
    } else {
        "cancelled"
    };
    payload["status"] = status.into();
    payload["resolvedAt"] = at.clone().into();
    if let Some(decision) = decision {
        payload["decision"] = decision.into();
    } else {
        payload["responseCapability"] =
            json!({"type":"not_resumable","reason":"The provider stopped waiting for approval."});
    }
    let node = payload["nodeId"].as_str();
    tx.execute("UPDATE orchestration_v2_projection_runtime_requests SET status=?2,resolved_at=?3,payload_json=?4 WHERE runtime_request_id=?1",
        params![payload["id"].as_str(), status, at, payload.to_string()])?;
    let (node_raw, item_raw): (String, String) = tx.query_row(
        "SELECT n.payload_json,i.payload_json FROM orchestration_v2_projection_nodes n
         JOIN orchestration_v2_projection_turn_items i USING(node_id) WHERE n.node_id=?1",
        [node],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let mut node_payload: Value = serde_json::from_str(&node_raw)?;
    let mut item_payload: Value = serde_json::from_str(&item_raw)?;
    for row in [&mut node_payload, &mut item_payload] {
        row["status"] = item_status.into();
        row["completedAt"] = at.clone().into();
    }
    item_payload["updatedAt"] = at.clone().into();
    tx.execute("UPDATE orchestration_v2_projection_nodes SET status=?2,completed_at=?3,payload_json=?4 WHERE node_id=?1",
        params![node, item_status, at, node_payload.to_string()])?;
    tx.execute("UPDATE orchestration_v2_projection_turn_items SET status=?2,updated_at=?3,payload_json=?4 WHERE node_id=?1",
        params![node, item_status, at, item_payload.to_string()])?;
    projection::event(tx, tid, Some(rid), "node.updated", &node_payload, &at)?;
    projection::event(tx, tid, Some(rid), "turn-item.updated", &item_payload, &at)?;
    projection::event(tx, tid, Some(rid), "runtime-request.updated", &payload, &at)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_can_only_resolve_an_offered_decision_on_its_thread() {
        let dir = tempfile::tempdir().unwrap();
        let scope = (dir.path().to_path_buf(), "run".to_owned());
        crate::migrations::startup::standalone(&dir.path().join("statev2.sqlite"), |_| Ok(()))
            .unwrap();
        let _workers = worker::prepare(dir.path(), None).unwrap();
        let mut db = open(dir.path()).unwrap();
        let at = now();
        let selection = json!({"instanceId":"pi","model":"default"});
        let tx = db.transaction().unwrap();
        tx.execute("INSERT INTO projection_projects(project_id,title,workspace_root,scripts_json,created_at,updated_at,tracked_folders_json)
            VALUES('project','Project',?1,'[]',?2,?2,'[]')",params![dir.path().to_str(),at]).unwrap();
        projection::create_thread(
            &tx,
            "thread",
            "project",
            "Thread",
            &selection,
            "pi",
            "approval-required",
            "default",
            "web",
            None,
            (None, None),
            None,
            None,
            &at,
        )
        .unwrap();
        projection::create_run(
            &tx, "thread", "run", "message", &selection, "pi", "running", None, &at,
        )
        .unwrap();
        provider_turn::start(&tx, "run", Provider::Pi, "pi", "fixture-session", &at).unwrap();
        tx.commit().unwrap();

        std::thread::scope(|threads| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let waiter = threads.spawn(move || {
                ask(
                    Some(&scope),
                    Provider::Pi,
                    "Allow a fixture action?",
                    &[json!({"decision":"accept","label":"Allow once"})],
                    &|| std::time::Instant::now() < deadline,
                )
            });
            let request: String = loop {
                if let Some(id) = db.query_row(
                    "SELECT runtime_request_id FROM orchestration_v2_projection_runtime_requests WHERE status='pending'",
                    [], |row| row.get(0),
                ).optional().unwrap() { break id; }
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(15));
            };
            let response = |thread, decision| {
                json!({"type":"runtime-request.respond","commandId":"reply",
                "threadId":thread,"requestId":request,"decision":decision})
            };
            assert!(
                dispatch_browser_command(dir.path(), &response("thread", "accept"), || false)
                    .is_err()
            );
            assert!(
                dispatch_browser_command(dir.path(), &response("other", "accept"), || true)
                    .is_err()
            );
            assert!(
                dispatch_browser_command(dir.path(), &response("thread", "acceptAlways"), || true)
                    .is_err()
            );
            let valid = response("thread", "accept");
            let result = dispatch_browser_command(dir.path(), &valid, || true).unwrap();
            assert_eq!(
                dispatch_browser_command(dir.path(), &valid, || true).unwrap(),
                result
            );
            assert_eq!(waiter.join().unwrap().unwrap().as_deref(), Some("accept"));
            assert_eq!(load(&db, &request).unwrap()["status"], "resolved");
        });
    }
}
