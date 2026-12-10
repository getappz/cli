use super::*;
use rusqlite::OptionalExtension;
use std::sync::LazyLock;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
pub(super) static WEBHOOK: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r#"(/(?:v1/hooks/[0-9a-f]{16}|api/hooks)/[^/\s"'\\]+/)[A-Za-z0-9_-]+"#)
        .unwrap()
});

fn n(args: &Value, key: &str, default: i64, min: i64, max: i64) -> Result<i64> {
    match args.get(key) {
        None => Ok(default),
        Some(v) => Ok(v
            .as_i64()
            .filter(|n| *n >= min)
            .ok_or_else(|| format!("Invalid {key}"))?
            .min(max)),
    }
}
pub(super) fn read(dir: &Path, tool: &str, args: &Value) -> Result<Value> {
    let db =
        Connection::open_with_flags(dir.join("statev2.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::from_secs(5))?;
    let tx = db.unchecked_transaction()?;
    let env = fs::read_to_string(dir.join("environment-id"))?;
    let env = env.trim();
    if tool == "t3_thread_list" {
        return list(&tx, env, args);
    }
    let id = args["threadId"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or("Missing thread id.")?;
    let mut thread =
        summary(&tx, env, id, true)?.ok_or_else(|| format!("Thread {id} was not found."))?;
    let mut query=tx.prepare("SELECT run_id,ordinal,status,provider_instance_id,requested_at,completed_at,payload_json FROM orchestration_v2_projection_runs WHERE thread_id=?1 ORDER BY ordinal DESC LIMIT ?2")?;
    let runs=query.query_map(params![id,n(args,"runLimit",5,1,100)?],|r|{
        let payload:String=r.get(6)?;let v:Value=serde_json::from_str(&payload).map_err(|_|rusqlite::Error::InvalidQuery)?;
        Ok(json!({"runId":r.get::<_,String>(0)?,"ordinal":r.get::<_,i64>(1)?,"status":r.get::<_,String>(2)?,"providerInstanceId":r.get::<_,String>(3)?,"model":v["modelSelection"]["model"],"executedModel":null,"requestedAt":r.get::<_,String>(4)?,"startedAt":v["startedAt"],"completedAt":r.get::<_,Option<String>>(5)?}))
    })?.collect::<rusqlite::Result<Vec<_>>>()?;
    let limit = n(args, "limit", 20, 1, 100)? as usize;
    let after = n(args, "afterPosition", -1, -1, i64::MAX)?;
    let before = n(args, "beforePosition", i64::MAX, 0, i64::MAX)?;
    let offset = n(args, "textOffset", 0, 0, i64::MAX)? as usize;
    let chars = n(args, "maxCharsPerItem", 2000, 1, 20000)? as usize;
    let mut q=tx.prepare("SELECT i.turn_item_id,i.run_id,i.type,i.status,i.updated_at,i.payload_json,m.payload_json FROM orchestration_v2_projection_turn_items i LEFT JOIN orchestration_v2_projection_runs r ON i.run_id=r.run_id LEFT JOIN orchestration_v2_projection_messages m ON m.message_id=json_extract(i.payload_json,'$.messageId')
        WHERE i.thread_id=?1 AND (i.run_id IS NULL OR (r.status NOT IN ('rolled_back','queued')
          AND NOT (r.status='cancelled' AND json_extract(r.payload_json,'$.startedAt') IS NULL
            AND json_type(r.payload_json,'$.restartContinuationOfRunId') IS NULL))) ORDER BY i.ordinal,i.turn_item_id")?;
    let mut rows = q.query([id])?;
    let mut position = 0;
    let mut items = Vec::new();
    while let Some(r) = rows.next()? {
        let kind: String = r.get(2)?;
        let item_id: String = r.get(0)?;
        let pos = position;
        position += 1;
        if args["itemId"].as_str().is_some_and(|v| v != item_id) || pos <= after || pos >= before {
            continue;
        }
        if args["view"] != "activity"
            && args.get("itemId").is_none()
            && !matches!(kind.as_str(), "user_message" | "assistant_message")
        {
            continue;
        }
        let payload: Value = serde_json::from_str(&r.get::<_, String>(5)?)?;
        let message: Value = r
            .get::<_, Option<String>>(6)?
            .map(|s| serde_json::from_str(&s))
            .transpose()?
            .unwrap_or(Value::Null);
        let raw = match kind.as_str() {
            "error" => payload["failure"]["message"].as_str(),
            "proposed_plan" => payload["markdown"].as_str(),
            "system_notice" | "run_interrupt_request" | "run_interrupt_result" => {
                payload["message"].as_str()
            }
            _ => payload["text"].as_str(),
        };
        let mut next = None;
        let text = raw.map(|s| {
            let safe = WEBHOOK.replace_all(s, "${1}[withheld]");
            let mut count = 0;
            let mut value = String::new();
            for c in safe.chars() {
                let end = count + c.len_utf16();
                if end > offset {
                    if !value.is_empty() && end > offset.saturating_add(chars) {
                        next = Some(count);
                        break;
                    }
                    value.push(c)
                }
                count = end
            }
            value
        });
        let mut item = json!({"position":pos,"visibility":"local","sourceThreadId":id,"itemId":item_id,"runId":r.get::<_,Option<String>>(1)?,"messageId":payload["messageId"],"createdBy":message["createdBy"],"creationSource":message["creationSource"],"type":kind,"status":r.get::<_,String>(3)?,"title":payload["title"],"text":text,"textTruncated":next.is_some(),"updatedAt":r.get::<_,String>(4)?});
        if let Some(offset) = next {
            item["nextTextOffset"] = offset.into()
        }
        items.push(item);
    }
    thread["itemCount"] = position.into();
    let newest = args.get("afterPosition").is_none() || args.get("beforePosition").is_some();
    let has_more = !newest && items.len() > limit;
    let has_earlier = newest && items.len() > limit;
    if has_earlier {
        items.drain(..items.len() - limit);
    } else {
        items.truncate(limit)
    }
    Ok(
        json!({"thread":thread,"recentRuns":runs,"nextPosition":items.last().map(|i|&i["position"]),"hasMore":has_more,"earlierPosition":if has_earlier{items.first().map(|i|&i["position"])}else{None},"items":items}),
    )
}
pub(super) fn wait(dir: &Path, user: &McpPrincipal, args: &Value) -> Result<Value> {
    let id = args["threadId"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or("Missing thread id.")?;
    let requested = args["runId"].as_str();
    let deadline = std::time::Instant::now()
        + Duration::from_millis(n(args, "timeoutMs", 30000, 1, 45000)? as u64);
    let db =
        Connection::open_with_flags(dir.join("statev2.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut selected = requested.map(str::to_owned);
    let mut epoch = crate::provider_jobs::settled_epoch();
    loop {
        let tx = db.unchecked_transaction()?;
        if !tx.query_row("SELECT EXISTS(SELECT 1 FROM auth_sessions WHERE session_id=? AND revoked_at IS NULL AND julianday(expires_at)>julianday('now') AND EXISTS(SELECT 1 FROM json_each(scopes) WHERE value='orchestration:read'))",[&user.session_id],|r|r.get::<_,bool>(0))?{return Err("Access denied.".into())}
        if !tx.query_row("SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_threads WHERE thread_id=? AND deleted_at IS NULL)",[id],|r|r.get::<_,bool>(0))?{return Err(format!("Thread {id} was not found.").into())}
        let latest:Option<(String,String,String)>=tx.query_row("SELECT run_id,status,payload_json FROM orchestration_v2_projection_runs WHERE thread_id=? ORDER BY ordinal DESC LIMIT 1",[id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
        if selected.is_none() {
            selected = latest.as_ref().map(|x| x.0.clone())
        }
        let Some(run) = selected.as_deref() else {
            return Ok(json!({"threadId":id,"runId":null,"status":"idle","timedOut":false}));
        };
        let (status,raw):(String,String)=tx.query_row("SELECT status,payload_json FROM orchestration_v2_projection_runs WHERE thread_id=?1 AND run_id=?2",params![id,run],|r|Ok((r.get(0)?,r.get(1)?))).optional()?.ok_or_else(||format!("Run {run} was not found."))?;
        let value: Value = serde_json::from_str(&raw)?;
        let terminal = |status: &str| {
            matches!(
                status,
                "completed" | "failed" | "cancelled" | "interrupted" | "rolled_back"
            )
        };
        let mut settled = terminal(&status)
            && !(args["untilOutput"] == true
                && status == "completed"
                && !value["outputSchema"].is_null()
                && value.get("output").is_none());
        let mut result = json!({"threadId":id,"runId":run,"status":status,"timedOut":false});
        if let Some(output) = value["output"].get("value") {
            result["output"] = output.clone()
        }
        if settled && args["untilDelegatedWorkSettled"] == true {
            settled=!tx.query_row("SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runs WHERE thread_id=? AND status NOT IN ('completed','failed','cancelled','interrupted','rolled_back'))",[id],|r|r.get::<_,bool>(0))?;
            if settled && let Some((run, status, _)) = latest {
                result["resultRun"] = json!({"runId":run,"status":status});
            }
        }
        drop(tx);
        if settled {
            return Ok(result);
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            result["timedOut"] = true.into();
            return Ok(result);
        }
        crate::provider_jobs::wait_settled(&mut epoch, remaining.min(Duration::from_millis(100)));
    }
}
fn list(db: &Connection, env: &str, args: &Value) -> Result<Value> {
    let project = if args["allProjects"] == true {
        None
    } else {
        Some(args["projectId"].as_str().ok_or("Pass projectId, or allProjects: true for every project. This MCP client is not running inside a T3 thread.")?)
    };
    if let Some(id)=project && !db.query_row("SELECT EXISTS(SELECT 1 FROM projection_projects WHERE project_id=? AND deleted_at IS NULL)",[id],|r|r.get::<_,bool>(0))?{return Err(format!("Project {id} was not found.").into())}
    let mut query=db.prepare("SELECT thread_id FROM orchestration_v2_projection_threads WHERE deleted_at IS NULL AND archived_at IS NULL AND (?1 IS NULL OR project_id=?1) ORDER BY updated_at DESC,thread_id ASC")?;
    let mut rows = query.query([project])?;
    let mut selected = Vec::new();
    let limit = n(args, "limit", 20, 1, 100)? as usize;
    let cursor = n(args, "cursor", 0, 0, i64::MAX)? as usize;
    let mut total = 0;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let Some(v) = summary(db, env, &id, false)? else {
            continue;
        };
        if args["includeSubagents"] == false && v["relationshipToParent"] == "subagent"
            || ["settled", "snoozed"]
                .iter()
                .any(|k| args.get(*k).is_some_and(|a| a != &v[*k]))
            || args["titleContains"].as_str().is_some_and(|needle| {
                !v["title"]
                    .as_str()
                    .unwrap_or("")
                    .to_lowercase()
                    .contains(&needle.to_lowercase())
            })
            || args["statuses"]
                .as_array()
                .is_some_and(|a| !a.is_empty() && !a.contains(&v["status"]))
        {
            continue;
        }
        if total >= cursor && selected.len() < limit {
            selected.push(v)
        }
        total += 1;
    }
    Ok(
        json!({"projectId":project,"currentThreadId":null,"threads":selected,"nextCursor":(cursor.saturating_add(limit)<total).then(||cursor+limit),"total":total}),
    )
}
fn summary(db: &Connection, env: &str, id: &str, detail: bool) -> Result<Option<Value>> {
    let Some(raw)=db.query_row("SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?1 AND deleted_at IS NULL",[id],|r|r.get::<_,String>(0)).optional()? else{return Ok(None)};
    let t: Value = serde_json::from_str(&raw)?;
    let run=db.query_row("SELECT run_id,status FROM orchestration_v2_projection_runs WHERE thread_id=?1 AND NOT(status='queued' AND json_extract(payload_json,'$.queueHeld') IS 1) ORDER BY ordinal DESC LIMIT 1",[id],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?))).optional()?;
    let active=db.query_row("SELECT run_id,status FROM orchestration_v2_projection_runs WHERE thread_id=?1 AND status IN ('preparing','starting','running','waiting') ORDER BY ordinal DESC LIMIT 1",[id],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?))).optional()?;
    let count:i64=db.query_row("SELECT COALESCE((SELECT item_count FROM orchestration_v2_projection_thread_item_counts WHERE thread_id=?1),0)",[id],|r|r.get(0))?;
    let settled = t["settledOverride"] == "settled";
    let snoozed = t["snoozedUntil"]
        .as_str()
        .and_then(|v| chrono::DateTime::parse_from_rfc3339(v).ok())
        .is_some_and(|d| {
            d.timestamp_millis()
                > chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now())
                    .timestamp_millis()
        });
    let link = hosted_link(env, id);
    let mut v = json!({"threadId":id,"projectId":t["projectId"],"title":t["title"],"link":link.as_str(),"createdBy":t["createdBy"],"creationSource":t["creationSource"],"status":active.as_ref().or(run.as_ref()).map_or("idle",|r|r.1.as_str()),"latestRunId":run.as_ref().map(|r|&r.0),"providerInstanceId":t["modelSelection"]["instanceId"],"model":t["modelSelection"]["model"],"runtimeMode":t["runtimeMode"],"interactionMode":t["interactionMode"],"linkedPullRequest":t["linkedPullRequest"],"pullRequests":[],"pullRequestCount":0,"openPullRequestCount":0,"settled":settled,"settledAt":if settled{&t["settledAt"]}else{&Value::Null},"snoozed":snoozed,"snoozedUntil":if snoozed{&t["snoozedUntil"]}else{&Value::Null},"pinned":!t["pinnedAt"].is_null(),"blockedOnThreadWait":false,"pendingBackgroundTasks":[],"parentThreadId":t["lineage"]["parentThreadId"],"relationshipToParent":t["lineage"]["relationshipToParent"],"itemCount":count,"createdAt":t["createdAt"],"updatedAt":t["updatedAt"]});
    if !t["delegatedFrom"].is_null() {
        v["delegatedFrom"] = t["delegatedFrom"].clone()
    }
    if detail {
        for k in [
            "titleRegeneration",
            "lastTitleRegeneration",
            "branch",
            "worktreePath",
        ] {
            v[k] = t[k].clone()
        }
        v["activeRunId"] = json!(active.map(|r| r.0));
        v["archived"] = (!t["archivedAt"].is_null()).into();
        v["runCount"] = db
            .query_row(
                "SELECT count(*) FROM orchestration_v2_projection_runs WHERE thread_id=?1",
                [id],
                |r| r.get::<_, i64>(0),
            )?
            .into();
        v["pendingRequestCount"]=db.query_row("SELECT count(*) FROM orchestration_v2_projection_runtime_requests WHERE thread_id=?1 AND status='pending'",[id],|r|r.get::<_,i64>(0))?.into();
    }
    Ok(Some(v))
}

pub(super) fn hosted_link(env: &str, id: &str) -> String {
    const SEGMENT:&percent_encoding::AsciiSet=&percent_encoding::NON_ALPHANUMERIC.remove(b'-').remove(b'_');
    format!("https://app.t3.codes/threads/{}/{}",percent_encoding::utf8_percent_encode(env,SEGMENT),percent_encoding::utf8_percent_encode(id,SEGMENT))
}
