use super::*;
use serde::Deserialize;

pub(super) fn owns(dir: &Path, input: &Value) -> Result<bool> {
    Ok(open(dir)?.query_row(
        "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runtime_requests
         WHERE runtime_request_id=?1 AND json_extract(payload_json,'$.nativeRequestRef.driver') IN ('codex','opencode'))",
        [input["requestId"].as_str()],
        |row| row.get(0),
    )?)
}

/// `thread.user-input.dismiss`: drops a question whose turn is gone, so it only takes a reply
/// sent as a message.
pub(super) fn dismiss(dir: &Path, input: &Value, authorized: impl Fn() -> bool) -> Result<Value> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Dismiss {
        command_id: String,
        thread_id: String,
        request_id: String,
    }

    let command = Dismiss::deserialize(input)?;
    if [&command.command_id, &command.thread_id, &command.request_id]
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
    let key = browser_request_key(false, &command.command_id)?;
    if let Some(receipt) = request_receipt(&tx, &key, input)? {
        return Ok(receipt);
    }
    let thread_id = command.thread_id.as_str();
    let (rid, raw): (String, String) = tx
        .query_row(
            "SELECT n.run_id,q.payload_json FROM orchestration_v2_projection_runtime_requests q
             JOIN orchestration_v2_projection_nodes n USING(node_id)
             JOIN orchestration_v2_projection_threads t ON t.thread_id=q.thread_id
             WHERE q.runtime_request_id=?1 AND q.thread_id=?2 AND q.status='pending'
               AND t.deleted_at IS NULL",
            params![command.request_id, thread_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .ok_or("This question has already been answered.")?;
    let mut request: Value = serde_json::from_str(&raw)?;
    if request["kind"] != "user_input" || request["responseCapability"]["type"] != "message" {
        return Err("This question needs an answer. Answer it or stop the turn.".into());
    }
    request["decision"] = "cancel".into();
    finish(&tx, thread_id, &rid, &mut request, "resolved", true, &now())?;
    let result = control::commit(tx, thread_id, &key, input)?;
    publish_projection(thread_id);
    Ok(result)
}

/// Shows an OpenCode question as a user-input form on the running turn and waits for the
/// answers. `None` means the request was cancelled or the turn stopped waiting.
pub(crate) fn ask_question(
    scope: Option<&(PathBuf, String)>,
    native_id: &str,
    questions: &[Value],
    active: &impl Fn() -> bool,
) -> Result<Option<serde_json::Map<String, Value>>> {
    let Some((dir, rid)) = scope else {
        return Ok(None);
    };
    if !active() || questions.is_empty() {
        return Ok(None);
    }
    let mut db = open(dir)?;
    let request = id();
    let tid = {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (tid, thread, turn): (String, String, String) = tx.query_row(
            "SELECT r.thread_id,a.provider_thread_id,t.provider_turn_id
             FROM orchestration_v2_projection_runs r
             JOIN orchestration_v2_projection_run_attempts a ON a.attempt_id=json_extract(r.payload_json,'$.activeAttemptId')
             JOIN orchestration_v2_projection_provider_turns t ON t.run_attempt_id=a.attempt_id
             WHERE r.run_id=?1 AND r.status='running' AND t.status='running'",
            [rid], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).optional()?.ok_or("Provider question has no active turn")?;
        let native = provider_turn::Native { thread, turn, driver: Provider::OpenCode.driver() };
        provider_turn::request(&tx, &tid, rid, &native, &request, "user_input",
            &json!({"itemId":native_id,"questions":questions}), &now())?;
        tx.commit()?;
        tid
    };
    publish_projection(&tid);
    let load = |db: &Connection| -> Result<Value> {
        let raw: String = db.query_row(
            "SELECT payload_json FROM orchestration_v2_projection_runtime_requests WHERE runtime_request_id=?1",
            [&request], |row| row.get(0))?;
        Ok(serde_json::from_str(&raw)?)
    };
    while active() {
        let payload = load(&db)?;
        if payload["status"] != "pending" {
            return Ok(payload["answers"].as_object().cloned().filter(|_| payload["decision"].is_null()));
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut payload = load(&tx)?;
    if payload["status"] == "pending" {
        finish(&tx, &tid, rid, &mut payload, "cancelled", true, &now())?;
    }
    tx.commit()?;
    publish_projection(&tid);
    Ok(None)
}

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
        feedback: Option<String>,
        answers: Option<serde_json::Map<String, Value>>,
        attachments_by_question_id: Option<std::collections::BTreeMap<String, Vec<Value>>>,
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
    if !authorized() {
        return Err("Missing orchestration permission".into());
    }
    let key = browser_request_key(false, &response.command_id)?;
    if let Some(receipt) = request_receipt(&db, &key, input)? {
        return Ok(receipt);
    }
    const PENDING: &str = "SELECT n.run_id, q.payload_json, i.payload_json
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
           AND json_extract(q.payload_json,'$.nativeRequestRef.driver') IN ('codex','opencode')";
    let pending = |db: &Connection| -> Result<(String, String, String)> {
        db.query_row(
            PENDING,
            params![response.request_id, response.thread_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?
        .ok_or_else(|| "No pending Codex request in this thread".into())
    };
    let snapshot = pending(&db)?;
    let (rid, raw, item) = &snapshot;
    let mut request: Value = serde_json::from_str(raw)?;
    let decision = response.decision.as_deref();
    if input.get("feedback").is_some()
        && (request["responseCapability"]["supportsFeedback"] != true
            || request["kind"] == "user_input"
            || decision != Some("decline")
            || response
                .feedback
                .as_deref()
                .is_none_or(|text| text.trim().is_empty()))
    {
        return Err(
            "Feedback requires a live approval that supports it and a decline decision.".into(),
        );
    }
    let mut claimed = ClaimedAttachments::default();
    let mut question_answer = None;
    let attachments = response.attachments_by_question_id;
    if request["kind"] == "user_input" {
        match (
            decision,
            response
                .answers
                .or_else(|| attachments.as_ref().map(|_| Default::default())),
        ) {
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
                let mut stored = serde_json::Map::new();
                if let Some(attachments) = attachments {
                    for question in attachments.keys() {
                        if !item["questions"].as_array().is_some_and(|questions| {
                            questions
                                .iter()
                                .any(|candidate| candidate["id"] == question.as_str())
                        }) {
                            return Err("Unknown Codex question identifier".into());
                        }
                    }
                    let uploads: Vec<_> = attachments.values().flatten().cloned().collect();
                    claimed =
                        ClaimedAttachments::stage(dir, &response.thread_id, None, &uploads, &[])?;
                    claimed.publish()?;
                    let mut offset = 0;
                    for (question, uploads) in attachments {
                        if uploads.is_empty() {
                            continue;
                        }
                        let range = offset..offset + uploads.len();
                        offset = range.end;
                        let references = claimed.answer_references(
                            dir,
                            &response.thread_id,
                            range.clone(),
                            &authorized,
                        )?;
                        let files = &claimed.metadata[range];
                        let mut values = normalized
                            .remove(&question)
                            .and_then(|value| value.as_array().cloned())
                            .unwrap_or_default();
                        values.push(references.into());
                        normalized.insert(question.clone(), json!(values));
                        stored.insert(question, json!(files));
                    }
                }
                let question_text: serde_json::Map<_, _> = item["questions"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|question| {
                        Some((
                            question["id"].as_str()?.to_owned(),
                            question["question"].clone(),
                        ))
                    })
                    .collect();
                request["answers"] = Value::Object(normalized);
                question_answer = Some(json!({"requestId":response.request_id,
                    "answers":request["answers"],"attachmentsByQuestionId":stored,"questionTextById":question_text}));
            }
            _ => return Err("Answer the question or cancel the request".into()),
        }
    } else if response.answers.is_some()
        || attachments.is_some()
        || !matches!(
            decision,
            Some("accept" | "acceptForSession" | "acceptAlways" | "decline" | "cancel")
        )
    {
        return Err("An approval requires a valid decision".into());
    }
    if let Some(decision) = decision {
        if request["kind"] == "mcp-elicitation" {
            let item: Value = serde_json::from_str(&item)?;
            if !item["options"]
                .as_array()
                .is_some_and(|options| options.iter().any(|option| option["decision"] == decision))
            {
                return Err("The MCP request does not offer that decision".into());
            }
        }
        request["decision"] = decision.into();
    }
    if let Some(feedback) = &response.feedback {
        request["feedback"] = feedback.as_str().into();
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !authorized() {
        return Err("Missing orchestration permission".into());
    }
    if let Some(receipt) = request_receipt(&tx, &key, input)? {
        return Ok(receipt);
    }
    if pending(&tx)? != snapshot {
        return Err("The Codex request changed while processing the answer".into());
    }
    if let Some(answer) = question_answer {
        tx.execute(
            "UPDATE orchestration_v2_projection_turn_items
            SET payload_json=json_set(payload_json,'$.questionAnswer',json(?2)) WHERE node_id=?1",
            params![request["nodeId"].as_str(), answer.to_string()],
        )?;
    }
    let at = now();
    finish(
        &tx,
        &response.thread_id,
        rid,
        &mut request,
        "resolved",
        matches!(decision, Some("decline" | "cancel")),
        &at,
    )?;
    if let Some(feedback) = response.feedback {
        projection::message_state(
            &tx,
            &response.thread_id,
            rid,
            &format!("approval-feedback:{}", response.request_id),
            "user",
            "server",
            &feedback,
            &[],
            None,
            None,
            &at,
            false,
            Some(&serde_json::from_str(item)?),
            None,
            None,
        )?;
    }
    let result = control::commit(tx, &response.thread_id, &key, input)?;
    claimed.keep();
    publish_projection(&response.thread_id);
    Ok(result)
}

pub(super) fn poll(db: &Connection, rid: &str, id: &str) -> Result<Option<Value>> {
    let raw: Option<String> = db
        .query_row(
            "SELECT q.payload_json FROM orchestration_v2_projection_runtime_requests q
         JOIN orchestration_v2_projection_nodes n USING(node_id)
         JOIN orchestration_v2_projection_runs owner ON owner.run_id=n.run_id
         JOIN orchestration_v2_projection_runs worker ON worker.run_id=?2
         WHERE q.runtime_request_id=?1 AND q.status='resolved'
           AND (n.run_id=?2 OR (owner.thread_id=worker.thread_id
             AND owner.provider_thread_id=worker.provider_thread_id
             AND json_extract(n.payload_json,'$.parentNodeId') IN
               (SELECT subagent_id FROM orchestration_v2_projection_subagents
                WHERE run_id=n.run_id AND origin='provider_native' AND driver='codex')))",
            params![id, rid],
            |row| row.get(0),
        )
        .optional()?;
    raw.map(|raw| serde_json::from_str(&raw).map_err(Into::into))
        .transpose()
}

pub(super) fn expire_native_request(tx: &Transaction, id: &str, at: &str) -> Result<()> {
    let request: Option<(String, String, String)> = tx.query_row(
        "SELECT q.thread_id,n.run_id,q.payload_json FROM orchestration_v2_projection_runtime_requests q
         JOIN orchestration_v2_projection_nodes n USING(node_id)
         WHERE q.runtime_request_id=?1 AND q.status='pending'
           AND json_extract(q.payload_json,'$.nativeRequestRef.driver')='codex'",
        [id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).optional()?;
    if let Some((tid, rid, raw)) = request {
        let mut request: Value = serde_json::from_str(&raw)?;
        request["responseCapability"] = json!({"type":"not_resumable","reason":"Codex app server exited before this request was resolved."});
        finish(tx, &tid, &rid, &mut request, "expired", true, at)?;
    }
    Ok(())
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
    let state = if status == "expired" { "failed" } else if cancelled { "cancelled" } else { "completed" };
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
    // As in Node, a request whose turn item is gone still settles.
    let item: Option<String> = tx
        .query_row(
            "UPDATE orchestration_v2_projection_turn_items SET status=?2,updated_at=?3,
               payload_json=json_set(payload_json,'$.status',?2,'$.completedAt',?3,'$.updatedAt',?3)
             WHERE node_id=?1 RETURNING payload_json",
            params![node_id, state, at],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(item) = item {
        let item = serde_json::from_str(&item)?;
        projection::event(tx, tid, Some(rid), "turn-item.updated", &item, at)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opencode_question_returns_the_browser_answers() {
        let dir = tempfile::tempdir().unwrap();
        let scope = (dir.path().to_path_buf(), "run".to_owned());
        crate::migrations::startup::standalone(&dir.path().join("statev2.sqlite"), |_| Ok(()))
            .unwrap();
        let _workers = worker::prepare(dir.path(), None).unwrap();
        let mut db = open(dir.path()).unwrap();
        let at = now();
        let selection = json!({"instanceId":"opencode","model":"default"});
        let tx = db.transaction().unwrap();
        tx.execute("INSERT INTO projection_projects(project_id,title,workspace_root,scripts_json,created_at,updated_at,tracked_folders_json)
            VALUES('project','Project',?1,'[]',?2,?2,'[]')", params![dir.path().to_str(), at]).unwrap();
        projection::create_thread(&tx, "thread", "project", "Thread", &selection, "opencode",
            "approval-required", "default", "web", None, None, None, None, &at).unwrap();
        projection::create_run(&tx, "thread", "run", "message", &selection, "opencode", "running",
            false, None, &at).unwrap();
        tx.execute("INSERT INTO native_provider_jobs(run_id,thread_id,project_id,selection,mode,prompt,state)
            VALUES('run','thread','project',?1,'default','prompt','running')", [selection.to_string()]).unwrap();
        provider_turn::start(&tx, "run", Provider::OpenCode, "opencode", "fixture-session", &at).unwrap();
        tx.commit().unwrap();
        let questions = [json!({"id":"question-0-scope","header":"Scope","question":"Which files?",
            "multiSelect":true,"options":[{"label":"All","description":"Every file"}]})];

        std::thread::scope(|threads| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let active = move || std::time::Instant::now() < deadline;
            let (scope, questions) = (&scope, &questions);
            let waiter = threads.spawn(move || ask_question(Some(scope), "que_1", questions, &active));
            let request: String = loop {
                if let Some(id) = db.query_row(
                    "SELECT runtime_request_id FROM orchestration_v2_projection_runtime_requests WHERE status='pending'",
                    [], |row| row.get(0),
                ).optional().unwrap() { break id; }
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(15));
            };
            let item: String = db.query_row(
                "SELECT i.payload_json FROM orchestration_v2_projection_turn_items i
                 JOIN orchestration_v2_projection_runtime_requests q USING(node_id) WHERE q.runtime_request_id=?1",
                [&request], |row| row.get(0)).unwrap();
            let item: Value = serde_json::from_str(&item).unwrap();
            assert_eq!(item["type"], "user_input_request");
            assert_eq!(item["questions"][0]["multiSelect"], true);
            let answer = |answers: Value| json!({"type":"runtime-request.respond","commandId":"reply",
                "threadId":"thread","requestId":request,"answers":answers});
            assert!(dispatch_browser_command(dir.path(), &answer(json!({"unknown":"x"})), || true).is_err());
            dispatch_browser_command(dir.path(), &answer(json!({"question-0-scope":["All"]})), || true).unwrap();
            let answers = waiter.join().unwrap().unwrap().unwrap();
            assert_eq!(answers["question-0-scope"], json!(["All"]));
        });
    }
}
