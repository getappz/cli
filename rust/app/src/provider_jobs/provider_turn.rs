//! The provider side of a run, as the Node orchestrator projects it: a provider thread for the
//! native session, a run attempt, a provider turn on that attempt, and one node and turn item per
//! native work item. The web client shows "Starting <provider>" until the run's active attempt
//! has a running provider turn.
use super::*;

#[derive(Clone)]
pub(super) struct Native {
    pub(super) thread: String,
    pub(super) turn: String,
    pub(super) driver: &'static str,
}

fn root(rid: &str) -> String {
    format!("node:{rid}")
}

fn native_ref(driver: &str, id: Option<&str>, strength: &str) -> Value {
    json!({"driver":driver,"nativeId":id,"strength":strength})
}

/// Opens the attempt and provider turn once the provider names its session.
pub(super) fn start(tx: &Transaction, rid: &str, provider: Provider, instance: &str, session: &str, at: &str) -> Result<Native> {
    let driver = provider.driver();
    let (tid, ordinal, raw): (String, i64, String) = tx.query_row(
        "SELECT thread_id,ordinal,payload_json FROM orchestration_v2_projection_runs WHERE run_id=?1",
        [rid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    let thread = format!("provider-thread:provider:{driver}:native-thread:{session}");
    let existing: Option<String> = tx.query_row(
        "SELECT payload_json FROM orchestration_v2_projection_provider_threads WHERE provider_thread_id=?1",
        [&thread], |r| r.get(0)).optional()?;
    let mut provider_thread = match existing {
        Some(raw) => serde_json::from_str(&raw)?,
        None => json!({"id":thread,"driver":driver,"providerInstanceId":instance,"providerSessionId":null,
            "appThreadId":tid,"ownerNodeId":null,"nativeThreadRef":native_ref(driver, Some(session), "strong"),
            "nativeConversationHeadRef":null,"firstRunOrdinal":ordinal,"handoffIds":[],"forkedFrom":null,
            "pendingBackgroundTasks":[],"contextUsage":null,"createdAt":at}),
    };
    provider_thread["status"] = "active".into();
    provider_thread["lastRunOrdinal"] = ordinal.into();
    provider_thread["updatedAt"] = at.into();
    tx.execute("INSERT INTO orchestration_v2_projection_provider_threads(provider_thread_id,thread_id,owner_node_id,provider,
            provider_session_id,status,first_run_ordinal,last_run_ordinal,updated_at,payload_json)
        VALUES (?1,?2,NULL,?3,NULL,'active',?4,?4,?5,?6)
        ON CONFLICT(provider_thread_id) DO UPDATE SET status='active',last_run_ordinal=?4,updated_at=?5,payload_json=?6",
        params![thread, tid, driver, ordinal, at, provider_thread.to_string()])?;
    tx.execute(
        "UPDATE orchestration_v2_projection_threads
         SET active_provider_thread_id=?2,
             payload_json=json_set(payload_json,'$.activeProviderThreadId',?2)
         WHERE thread_id=?1",
        params![tid, thread],
    )?;
    projection::event(tx, &tid, Some(rid), "provider-thread.updated", &provider_thread, at)?;

    let attempt_ordinal: i64 = tx.query_row(
        "SELECT count(*)+1 FROM orchestration_v2_projection_run_attempts WHERE run_id=?1", [rid], |r| r.get(0))?;
    let attempt = format!("run-attempt:run:{rid}:attempt:{attempt_ordinal}");
    let (runtime_mode, interaction_mode): (String, String) = tx.query_row(
        "SELECT runtime_mode,interaction_mode FROM orchestration_v2_projection_threads WHERE thread_id=?1",
        [&tid], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let attempt_payload = json!({"id":attempt,"nativeThreadId":session,"runId":rid,"attemptOrdinal":attempt_ordinal,
        "rootNodeId":root(rid),"providerInstanceId":instance,"providerThreadId":thread,"providerTurnId":null,
        "reason":if attempt_ordinal > 1 { "steering_restart" } else { "initial" },"status":"running","startedAt":at,"completedAt":null,
        "startedModes":{"runtimeMode":runtime_mode,"interactionMode":interaction_mode}});
    tx.execute("INSERT INTO orchestration_v2_projection_run_attempts(attempt_id,thread_id,run_id,attempt_ordinal,root_node_id,
            provider,provider_thread_id,provider_turn_id,status,payload_json) VALUES (?1,?2,?3,?4,?5,?6,?7,NULL,'running',?8)",
        params![attempt, tid, rid, attempt_ordinal, root(rid), driver, thread, attempt_payload.to_string()])?;
    projection::event(tx, &tid, Some(rid), "run-attempt.updated", &attempt_payload, at)?;

    let mut run: Value = serde_json::from_str(&raw)?;
    run["activeAttemptId"] = attempt.clone().into();
    run["providerThreadId"] = thread.clone().into();
    tx.execute("UPDATE orchestration_v2_projection_runs SET payload_json=?2,provider_thread_id=?3 WHERE run_id=?1",
        params![rid, run.to_string(), thread])?;
    projection::event(tx, &tid, Some(rid), "run.updated", &run, at)?;

    // `codex exec` and Claude's print mode do not name their turns.
    let turn = format!("provider-turn:provider:{driver}:native-turn:{rid}:attempt:{attempt_ordinal}");
    let turn_ordinal: i64 = tx.query_row(
        "SELECT coalesce(max(ordinal),0)+1 FROM orchestration_v2_projection_provider_turns WHERE provider_thread_id=?1",
        [&thread], |r| r.get(0))?;
    let turn_payload = json!({"id":turn,"providerThreadId":thread,"nodeId":root(rid),"runAttemptId":attempt,
        "nativeTurnRef":native_ref(driver, None, "none"),"ordinal":turn_ordinal,"status":"running","startedAt":at,"completedAt":null});
    tx.execute("INSERT INTO orchestration_v2_projection_provider_turns(provider_turn_id,thread_id,provider_thread_id,node_id,
            run_attempt_id,ordinal,status,started_at,completed_at,payload_json) VALUES (?1,?2,?3,?4,?5,?6,'running',?7,NULL,?8)",
        params![turn, tid, thread, root(rid), attempt, turn_ordinal, at, turn_payload.to_string()])?;
    projection::event(tx, &tid, Some(rid), "provider-turn.updated", &turn_payload, at)?;
    Ok(Native { thread, turn, driver })
}

/// Keeps the model the provider reported on the running turn, where `executedModel` is read from.
pub(super) fn model(
    tx: &Transaction, rid: &str, native: &Native, model: &str, at: &str,
) -> Result<()> {
    let Some((tid, raw)): Option<(String, String)> = tx.query_row(
        "UPDATE orchestration_v2_projection_provider_turns SET payload_json=json_set(payload_json,'$.model',?2)
         WHERE provider_turn_id=?1 AND json_extract(payload_json,'$.model') IS NOT ?2
         RETURNING thread_id,payload_json",
        params![native.turn, model], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()? else { return Ok(()) };
    projection::event(tx, &tid, Some(rid), "provider-turn.updated", &serde_json::from_str(&raw)?, at)
}

pub(super) fn request(
    tx: &Transaction, tid: &str, rid: &str, native: &Native, request: &str,
    kind: &str, params: &Value, at: &str,
) -> Result<()> {
    let owner: Option<(String, String)> = match params["approvalOwnerThreadId"].as_str() {
        Some(child) => Some(tx.query_row(
            "SELECT s.run_id,json_extract(n.payload_json,'$.providerTurnId')
             FROM orchestration_v2_projection_subagents s
             JOIN orchestration_v2_projection_provider_threads p USING(provider_thread_id)
             JOIN orchestration_v2_projection_nodes n ON n.node_id=s.subagent_id
             JOIN orchestration_v2_projection_runs r ON r.run_id=s.run_id
             WHERE s.thread_id=?1 AND s.origin='provider_native' AND s.driver=?2
               AND r.provider_thread_id=?3
               AND json_extract(p.payload_json,'$.nativeThreadRef.nativeId')=?4",
            params![tid, native.driver, native.thread, child],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?),
        None => None,
    };
    let rid = owner.as_ref().map_or(rid, |(run, _)| run.as_str());
    let native = &Native {
        thread: native.thread.clone(),
        turn: owner.as_ref().map_or_else(|| native.turn.clone(), |(_, turn)| turn.clone()),
        driver: native.driver,
    };
    let node_id = format!("node:runtime-request:{request}");
    let item_id = format!("item:runtime-request:{request}");
    let item_type = if kind == "user_input" { "user_input_request" } else { "approval_request" };
    let native_item = native_ref(native.driver, params["itemId"].as_str(), "strong");
    let native_request = native_ref(native.driver,
        params["approvalId"].as_str().or_else(|| params["itemId"].as_str()), "strong");
    let parent = match params["approvalOwnerThreadId"].as_str() {
        Some(child) => tx.query_row(
            "SELECT s.subagent_id FROM orchestration_v2_projection_subagents s
             JOIN orchestration_v2_projection_provider_threads p USING(provider_thread_id)
             WHERE s.thread_id=?1 AND s.run_id=?2 AND s.origin='provider_native'
               AND json_extract(p.payload_json,'$.nativeThreadRef.nativeId')=?3",
            params![tid, rid, child],
            |row| row.get::<_, String>(0),
        )?,
        None => root(rid),
    };
    let node = json!({"id":node_id,"threadId":tid,"runId":rid,"parentNodeId":parent,
        "rootNodeId":root(rid),"kind":item_type,"status":"waiting","countsForRun":false,
        "providerThreadId":native.thread,"providerTurnId":native.turn,"nativeItemRef":native_item,
        "runtimeRequestId":request,"checkpointScopeId":null,"startedAt":at,"completedAt":null});
    let mut payload = json!({"id":request,"nodeId":node_id,"providerTurnId":native.turn,
        "kind":kind,"nativeRequestRef":native_request,"status":"pending",
        "responseCapability":{"type":"live","providerSessionId":native.thread},
        "createdAt":at,"resolvedAt":null});
    if native.driver == "codex" && matches!(kind, "command" | "file-change") {
        payload["responseCapability"]["supportsFeedback"] = true.into();
    }
    let ordinal: i64 = tx.query_row(
        "SELECT coalesce(max(ordinal),0)+1 FROM orchestration_v2_projection_turn_items WHERE thread_id=?1",
        [tid], |row| row.get(0),
    )?;
    let mut item = json!({"id":item_id,"threadId":tid,"runId":rid,"nodeId":node_id,
        "providerThreadId":native.thread,"providerTurnId":native.turn,"nativeItemRef":native_item,
        "parentItemId":null,"ordinal":ordinal,"status":"waiting","title":null,"startedAt":at,
        "completedAt":null,"updatedAt":at,"type":item_type,"requestId":request});
    if kind == "user_input" {
        let questions = params["questions"].as_array().ok_or("Missing Codex questions")?;
        let questions: Vec<_> = questions.iter().map(|question| {
            let mut entry = json!({
                "id":question["id"],"header":question["header"],"question":question["question"],
                "options":question["options"].as_array().map_or(&[][..], Vec::as_slice),
            });
            for field in ["multiSelect", "allowCustomAnswer"] {
                if let Some(flag) = question.get(field).filter(|flag| flag.is_boolean()) {
                    entry[field] = flag.clone();
                }
            }
            entry
        }).collect();
        item["questions"] = json!(questions);
    } else {
        item["requestKind"] = kind.into();
        for field in ["appName", "options"] {
            if let Some(value) = params.get(field) {
                item[field] = value.clone();
            }
        }
        if kind == "mcp-elicitation" {
            item["prompt"] = params["message"].clone();
        }
        if params["permissions"].is_object() {
            item["prompt"] = format!("Requested permissions: {}", params["permissions"]).into();
        }
        for (source, dest) in [("reason", "reason"), ("command", "prompt")] {
            if let Some(text) = params[source].as_str().filter(|text| !text.trim().is_empty()) {
                item[dest] = text.trim().into();
            }
        }
    }
    tx.execute("INSERT INTO orchestration_v2_projection_nodes(node_id,thread_id,run_id,root_node_id,kind,status,started_at,payload_json)
        VALUES (?1,?2,?3,?4,?5,'waiting',?6,?7)",
        params![node_id, tid, rid, root(rid), item_type, at, node.to_string()])?;
    tx.execute("INSERT INTO orchestration_v2_projection_turn_items(turn_item_id,thread_id,run_id,node_id,ordinal,type,status,updated_at,payload_json)
        VALUES (?1,?2,?3,?4,?5,?6,'waiting',?7,?8)",
        params![item_id, tid, rid, node_id, ordinal, item_type, at, item.to_string()])?;
    tx.execute("INSERT INTO orchestration_v2_projection_runtime_requests(runtime_request_id,thread_id,node_id,provider_turn_id,kind,status,created_at,payload_json)
        VALUES (?1,?2,?3,?4,?5,'pending',?6,?7)",
        params![request, tid, node_id, native.turn, kind, at, payload.to_string()])?;
    projection::event(tx, tid, Some(rid), "node.updated", &node, at)?;
    projection::event(tx, tid, Some(rid), "turn-item.updated", &item, at)?;
    projection::event(tx, tid, Some(rid), "runtime-request.updated", &payload, at)?;
    Ok(())
}

/// Marks an assistant item as written on the provider turn, as Node's items are.
pub(super) fn claim(tx: &Transaction, native: &Native, mid: &str, at: &str) -> Result<()> {
    let claimed: Option<(String, Option<String>, String)> = tx.query_row(
        "UPDATE orchestration_v2_projection_turn_items SET payload_json=json_set(payload_json,
            '$.providerThreadId',?2,'$.providerTurnId',?3) WHERE turn_item_id=?1 RETURNING thread_id,run_id,payload_json",
        params![format!("item:{mid}"), native.thread, native.turn], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?;
    if let Some((tid, rid, payload)) = claimed {
        projection::event(tx, &tid, rid.as_deref(), "turn-item.updated", &serde_json::from_str(&payload)?, at)?;
    }
    Ok(())
}

/// Projects one Codex `exec --json` item in the shape Node gives the same item from the app server.
pub(super) fn item(tx: &Transaction, rid: &str, native: &Native, item: &Value, at: &str) -> Result<()> {
    project_item(tx, rid, native, item, None, at)
}

pub(super) fn child_item(tx: &Transaction, task: &Value, item: &Value, at: &str) -> Result<()> {
    let native = Native { thread: task["providerThreadId"].as_str().unwrap_or_default().into(), turn: super::native_subagent::context(tx, task)?.1.unwrap_or_default(), driver: "codex" };
    project_item(tx, task["id"].as_str().unwrap_or_default(), &native, item, Some(task), at)
}

fn project_item(tx: &Transaction, rid: &str, native: &Native, item: &Value, child: Option<&Value>, at: &str) -> Result<()> {
    let Some(native_id) = item["id"].as_str() else { return Ok(()) };
    if item["type"] == "run_boundary" {
        tx.execute("INSERT OR REPLACE INTO native_provider_boundaries(run_id,session,cursor) VALUES (?1,?2,?3)",
            params![rid, item["session"].as_str(), native_id])?;
        return Ok(());
    }
    let status = match item["status"].as_str() {
        Some("in_progress") | None => "running",
        Some("completed") => "completed",
        Some("waiting") if item["type"] == "approval_request" => "waiting",
        Some(status @ ("pending" | "interrupted" | "cancelled")) if item["type"] == "tool" => status,
        Some(_) => "failed",
    };
    let mut entries: Vec<(String, &str, &str, Value)> = Vec::new();
    match item["type"].as_str() {
        Some("approval_request") => {
            entries.push((native_id.into(), "approval_request", "approval_request",
                json!({"requestId":native_id,"requestKind":"permission","prompt":item["prompt"],"options":item["options"]})));
        }
        Some("command_execution") => {
            let mut fields = json!({"input":item["command"].as_str().unwrap_or("")});
            if let Some(output) = item["aggregated_output"].as_str().filter(|o| !o.is_empty()) {
                fields["output"] = output.into();
            }
            if let Some(code) = item["exit_code"].as_i64() {
                fields["exitCode"] = code.into();
            }
            entries.push((native_id.into(), "command_execution", "tool_call", fields));
        }
        Some("reasoning") => {
            let text = item["text"].as_str().unwrap_or("");
            entries.push((native_id.into(), "reasoning", "reasoning", json!({"text":text,"streaming":status == "running"})));
        }
        Some("file_change") => {
            for (index, change) in item["changes"].as_array().into_iter().flatten().enumerate() {
                let Some(path) = change["path"].as_str() else { continue };
                let operation = change["kind"].as_str().unwrap_or("update");
                let id = if index == 0 { native_id.to_owned() } else { format!("{native_id}:{index}") };
                entries.push((id, "file_change", "tool_call",
                    json!({"fileName":path,"changes":[{"operation":operation,"path":path}]})));
            }
        }
        Some("tool") => {
            entries.push((native_id.into(), item["item_type"].as_str().unwrap_or("dynamic_tool"), "tool_call",
                item["fields"].clone()));
        }
        Some("mcp_tool_call") => {
            let (server, tool) = (item["server"].as_str().unwrap_or("").trim(), item["tool"].as_str().unwrap_or("").trim());
            let mut fields = json!({"toolName":format!("{server}.{tool}"),"title":tool.replace('_', " "),
                "input":item["arguments"].clone()});
            // The contract needs a non-empty source name.
            if !server.is_empty() {
                fields["toolSource"] = json!({"key":format!("mcp:{server}"),"name":server.replace(['-', '_'], " "),"kind":"integration"});
            }
            let output = if item["error"].is_null() { &item["result"] } else { &item["error"] };
            if !output.is_null() {
                fields["output"] = output.clone();
            }
            entries.push((native_id.into(), "dynamic_tool", "tool_call", fields));
        }
        Some("web_search") => {
            let patterns: Vec<&str> = item["query"].as_str().into_iter().collect();
            entries.push((native_id.into(), "web_search", "tool_call", json!({"patterns":patterns})));
        }
        Some("todo_list") => {
            let steps: Vec<Value> = item["items"].as_array().into_iter().flatten().enumerate()
                .filter_map(|(index, step)| Some(json!({"id":format!("step-{}", index + 1),"text":step["text"].as_str().map(str::trim).filter(|t| !t.is_empty())?,
                    "status":if step["completed"] == true { "completed" } else { "pending" }})))
                .collect();
            entries.push((native_id.into(), "todo_list", "todo_list",
                json!({"planId":format!("plan:{rid}:{native_id}"),"steps":steps})));
        }
        Some("proposed_plan") => {
            entries.push((native_id.into(), "proposed_plan", "plan",
                json!({"planId":format!("plan:{rid}:{native_id}"),"markdown":item["text"],"streaming":status == "running"})));
        }
        _ => return Ok(()),
    }
    let tid: String = match child {
        Some(task) => task["childThreadId"].as_str().unwrap_or_default().into(),
        None => tx.query_row("SELECT thread_id FROM orchestration_v2_projection_runs WHERE run_id=?1", [rid], |r| r.get(0))?,
    };
    let root = match child { Some(task) => super::native_subagent::context(tx, task)?.0, None => root(rid) };
    let run = child.is_none().then_some(rid);
    let turn = (!native.turn.is_empty()).then_some(native.turn.as_str());
    let ended = (!matches!(status, "pending" | "running" | "waiting")).then_some(at);
    // A node has no pending state of its own.
    let node_status = if status == "pending" { "running" } else { status };
    for (native_item, kind, node_kind, fields) in entries {
        let owner = if child.is_some() && !native.turn.is_empty() { native.turn.as_str() } else { rid };
        let key = format!("{owner}:{native_item}");
        let node = format!("node:provider:{}:native-item:{key}", native.driver);
        let item_id = format!("turn-item:provider:{}:native-item:{key}", native.driver);
        let item_ref = native_ref(native.driver, Some(&native_item), "strong");
        let previous: Option<(i64, String)> = tx.query_row(
            "SELECT ordinal,payload_json FROM orchestration_v2_projection_turn_items WHERE turn_item_id=?1",
            [&item_id], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
        let (ordinal, started) = match &previous {
            Some((ordinal, raw)) => (*ordinal, serde_json::from_str::<Value>(raw)?["startedAt"].clone()),
            None => (tx.query_row("SELECT coalesce(max(ordinal),0)+1 FROM orchestration_v2_projection_turn_items WHERE thread_id=?1",
                [&tid], |r| r.get(0))?, at.into()),
        };
        let node_payload = json!({"id":node,"threadId":tid,"runId":run,"parentNodeId":root.clone(),"rootNodeId":root.clone(),
            "kind":node_kind,"status":node_status,"countsForRun":item["counts_for_run"] == true,"providerThreadId":native.thread,"providerTurnId":turn,
            "nativeItemRef":item_ref,"runtimeRequestId":fields["requestId"],"checkpointScopeId":null,"startedAt":started,"completedAt":ended});
        tx.execute("INSERT INTO orchestration_v2_projection_nodes(node_id,thread_id,run_id,root_node_id,kind,status,started_at,completed_at,payload_json)
            VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9) ON CONFLICT(node_id) DO UPDATE SET status=excluded.status,
            completed_at=excluded.completed_at,payload_json=excluded.payload_json",
            params![node, tid, run, root.clone(), node_kind, node_status, started.as_str(), ended, node_payload.to_string()])?;
        projection::event(tx, &tid, run, "node.updated", &node_payload, at)?;
        if kind == "proposed_plan" {
            // `active` is what offers "Implement plan"; a draft is still being written.
            let state = if status == "running" { "draft" } else { "active" };
            let plan = json!({"id":fields["planId"],"threadId":tid,"runId":run,"nodeId":node,"kind":kind,
                "status":state,"markdown":fields["markdown"]});
            tx.execute("INSERT INTO orchestration_v2_projection_plans(plan_id,thread_id,run_id,node_id,kind,status,payload_json)
                VALUES (?1,?2,?3,?4,?5,?6,?7) ON CONFLICT(plan_id) DO UPDATE SET status=excluded.status,
                payload_json=excluded.payload_json",
                params![fields["planId"].as_str(), tid, run, node, kind, state, plan.to_string()])?;
            projection::event(tx, &tid, run, "plan.updated", &plan, at)?;
        }
        let mut payload = json!({"id":item_id,"threadId":tid,"runId":run,"nodeId":node,"providerThreadId":native.thread,
            "providerTurnId":turn,"nativeItemRef":item_ref,"parentItemId":null,"ordinal":ordinal,"status":status,
            "title":item["title"],"startedAt":started,"completedAt":ended,"updatedAt":at,"type":kind});
        for (key, value) in fields.as_object().into_iter().flatten() {
            payload[key] = value.clone();
        }
        tx.execute("INSERT INTO orchestration_v2_projection_turn_items(turn_item_id,thread_id,run_id,node_id,ordinal,type,status,updated_at,payload_json)
            VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9) ON CONFLICT(turn_item_id) DO UPDATE SET type=excluded.type,status=excluded.status,
            updated_at=excluded.updated_at,payload_json=excluded.payload_json",
            params![item_id, tid, run, node, ordinal, kind, status, at, payload.to_string()])?;
        projection::event(tx, &tid, run, "turn-item.updated", &payload, at)?;
    }
    Ok(())
}

pub(super) fn approval_item(tx: &Transaction, rid: &str, native: &Native, request: &str, prompt: &str, options: &[Value], status: &str, at: &str) -> Result<String> {
    item(tx, rid, native, &json!({
        "id":request, "type":"approval_request", "status":status, "prompt":prompt, "options":options
    }), at)?;
    Ok(format!("node:provider:{}:native-item:{rid}:{request}", native.driver))
}

/// Ends the run's active attempt and its provider turn with the run, and idles the provider thread.
pub(super) fn end(
    tx: &Transaction, rid: &str, outcome: &str, at: &str, cache_usage: Option<&Value>,
) -> Result<()> {
    let status = if outcome == "superseded" { "interrupted" } else { outcome };
    super::native_subagent::end(tx, rid, status, at)?;
    // Work the provider never finished (a stop, a crash) ends with the run instead of spinning.
    let open: Vec<(String, String, String)> = tx.prepare(
        "SELECT 'node',node_id,payload_json FROM orchestration_v2_projection_nodes
           WHERE run_id=?1 AND node_id LIKE 'node:provider:%:native-item:%' AND status IN ('pending','running','waiting')
         UNION ALL SELECT 'item',turn_item_id,payload_json FROM orchestration_v2_projection_turn_items
           WHERE run_id=?1 AND turn_item_id LIKE 'turn-item:provider:%:native-item:%' AND status IN ('pending','running','waiting')")?
        .query_map([rid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
    for (kind, id, raw) in open {
        let mut payload: Value = serde_json::from_str(&raw)?;
        // Node fails a Claude tool call that has no result when its turn completes.
        let unanswered = status == "completed" && id.contains(":provider:claudeAgent:");
        let status = if unanswered { "failed" } else { status };
        payload["status"] = status.into();
        payload["completedAt"] = at.into();
        if payload.get("streaming").is_some() {
            payload["streaming"] = false.into();
        }
        let tid = payload["threadId"].as_str().unwrap_or_default().to_owned();
        if kind == "node" {
            tx.execute("UPDATE orchestration_v2_projection_nodes SET status=?2,completed_at=?3,payload_json=?4 WHERE node_id=?1",
                params![id, status, at, payload.to_string()])?;
            projection::event(tx, &tid, Some(rid), "node.updated", &payload, at)?;
        } else {
            payload["updatedAt"] = at.into();
            tx.execute("UPDATE orchestration_v2_projection_turn_items SET status=?2,updated_at=?3,payload_json=?4 WHERE turn_item_id=?1",
                params![id, status, at, payload.to_string()])?;
            projection::event(tx, &tid, Some(rid), "turn-item.updated", &payload, at)?;
        }
    }
    let Some((tid, attempt)): Option<(String, String)> = tx.query_row(
        "SELECT thread_id,json_extract(payload_json,'$.activeAttemptId') FROM orchestration_v2_projection_runs
         WHERE run_id=?1 AND json_extract(payload_json,'$.activeAttemptId') IS NOT NULL",
        [rid], |r| Ok((r.get(0)?, r.get(1)?))).optional()? else { return Ok(()) };
    let open = |sql: &str, update: &str, kind: &str, status: &str| -> Result<Vec<String>> {
        let rows: Vec<(String, String)> = tx.prepare(sql)?.query_map([&attempt], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut threads = Vec::new();
        for (id, raw) in rows {
            let mut payload: Value = serde_json::from_str(&raw)?;
            payload["status"] = status.into();
            payload["completedAt"] = at.into();
            if kind == "provider-turn.updated" && let Some(usage) = cache_usage {
                payload["tokenUsage"] = usage.clone();
            }
            tx.execute(update, params![id, status, payload.to_string(), at])?;
            projection::event(tx, &tid, Some(rid), kind, &payload, at)?;
            threads.extend(payload["providerThreadId"].as_str().map(str::to_owned));
        }
        Ok(threads)
    };
    let mut threads = open("SELECT provider_turn_id,payload_json FROM orchestration_v2_projection_provider_turns
            WHERE run_attempt_id=?1 AND status IN ('pending','running')",
        "UPDATE orchestration_v2_projection_provider_turns SET status=?2,payload_json=?3,completed_at=?4 WHERE provider_turn_id=?1",
        "provider-turn.updated", status)?;
    threads.extend(open("SELECT attempt_id,payload_json FROM orchestration_v2_projection_run_attempts
            WHERE attempt_id=?1 AND status IN ('pending','running')",
        "UPDATE orchestration_v2_projection_run_attempts SET status=?2,payload_json=?3 WHERE attempt_id=?1 AND ?4 IS NOT NULL",
        "run-attempt.updated", outcome)?);
    threads.sort();
    threads.dedup();
    for thread in threads {
        let Some(raw): Option<String> = tx.query_row(
            "SELECT payload_json FROM orchestration_v2_projection_provider_threads WHERE provider_thread_id=?1 AND status='active'",
            [&thread], |r| r.get(0)).optional()? else { continue };
        let mut payload: Value = serde_json::from_str(&raw)?;
        payload["status"] = "idle".into();
        payload["updatedAt"] = at.into();
        tx.execute("UPDATE orchestration_v2_projection_provider_threads SET status='idle',updated_at=?2,payload_json=?3
            WHERE provider_thread_id=?1", params![thread, at, payload.to_string()])?;
        projection::event(tx, &tid, Some(rid), "provider-thread.updated", &payload, at)?;
    }
    Ok(())
}
