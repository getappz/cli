use super::*;
pub(crate) mod script;

pub(crate) fn dispatch(
    dir: &Path,
    input: &Value,
    authorized: impl Fn() -> bool,
    on_settled: impl FnOnce(&str),
) -> Result<Value> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Command<'a> {
        command_id: &'a str,
        thread_id: &'a str,
    }

    let Command {
        command_id,
        thread_id,
    } = serde::Deserialize::deserialize(input)?;
    if !valid_browser_id(command_id) || !valid_browser_id(thread_id) {
        return Err("Invalid command or thread identifier".into());
    }
    let mut db = open(dir)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !authorized() {
        return Err("Missing orchestration permission".into());
    }
    let key = browser_request_key(false, command_id)?;
    if let Some(result) = request_receipt(&tx, &key, input)? {
        return Ok(result);
    }
    let raw: String = tx
        .query_row(
            "SELECT thread.payload_json FROM orchestration_v2_projection_threads AS thread
         JOIN projection_projects AS project ON project.project_id=thread.project_id
         WHERE thread.thread_id=?1 AND thread.archived_at IS NULL AND thread.deleted_at IS NULL
           AND project.archived_at IS NULL AND project.deleted_at IS NULL",
            [thread_id],
            |row| row.get(0),
        )
        .optional()?
        .ok_or("Thread is not active")?;
    let mut thread: Value = serde_json::from_str(&raw)?;
    let before = thread.clone();
    let at = now();
    let event = if input["type"] == "thread.settle" {
        if let Some(expected) = input.get("expectedLatestRunId") {
            let expected = expected
                .as_str()
                .filter(|id| valid_browser_id(id))
                .ok_or("Invalid run id")?;
            let latest: Option<String> = tx
                .query_row(
                    "SELECT run_id FROM orchestration_v2_projection_runs
                 WHERE thread_id=?1 ORDER BY ordinal DESC LIMIT 1",
                    [thread_id],
                    |row| row.get(0),
                )
                .optional()?;
            if latest.as_deref() != Some(expected) {
                return Err("The thread received another run before settlement".into());
            }
        }
        let busy: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runs
                WHERE thread_id=?1 AND status IN ('queued','preparing','starting','running','waiting'))
              OR EXISTS(SELECT 1 FROM orchestration_v2_projection_runtime_requests
                WHERE thread_id=?1 AND status='pending')
              OR EXISTS(SELECT 1 FROM native_provider_jobs
                WHERE thread_id=?1 AND state IN ('queued','running'))",
            [thread_id], |row| row.get(0),
        )?;
        if busy {
            return Err(
                "Finish running work, queued messages, or pending requests before settling".into(),
            );
        }
        let settled_at = timestamp(input.get("settledAt"), &at)?;
        if thread["settledOverride"] != "settled"
            || thread["settledAt"].is_null()
            || !thread["pinnedAt"].is_null()
        {
            thread["settledAt"] = settled_at;
        }
        thread["settledOverride"] = "settled".into();
        for field in [
            "unsettledAt",
            "pinnedAt",
            "pinOrderKey",
            "activeOrderKey",
            "snoozedUntil",
            "snoozedAt",
        ] {
            thread[field] = Value::Null;
        }
        if let Some(recovery) = thread
            .get_mut("limitRecovery")
            .and_then(Value::as_object_mut)
        {
            recovery.insert("autoResume".into(), false.into());
            recovery.insert("snooze".into(), false.into());
        }
        if let Some(links) = thread.get_mut("pullRequests").and_then(Value::as_array_mut) {
            for link in links.iter_mut().filter_map(Value::as_object_mut) {
                if let Some(watch) = link.remove("watch") {
                    link.insert("endedWatch".into(), watch);
                }
            }
        }
        super::link_request::close_pending(&tx, thread_id, &at)?;
        "thread.settled"
    } else {
        if input["reason"] != "user" {
            return Err("Invalid unsettle reason".into());
        }
        let anchor = match input.get("restoreUnsettledAt") {
            Some(Value::Null) => Value::Null,
            value => timestamp(value, &at)?,
        };
        if thread["settledOverride"] != "active" {
            thread["unsettledAt"] = anchor;
        }
        thread["settledOverride"] = "active".into();
        thread["settledAt"] = Value::Null;
        "thread.unsettled"
    };
    if thread != before {
        thread["updatedAt"] = at.clone().into();
        tx.execute(
            "UPDATE orchestration_v2_projection_threads SET payload_json=?2 WHERE thread_id=?1",
            params![thread_id, thread.to_string()],
        )?;
        projection::event(&tx, thread_id, None, event, &thread, &at)?;
    }
    let result = control::commit(tx, thread_id, &key, input)?;
    if event == "thread.settled" && thread != before {
        super::pull_request_sync::request_unmerged(&thread);
        on_settled(thread_id);
    }
    let worktree = thread["worktreePath"]
        .as_str()
        .filter(|_| event == "thread.settled" && thread["settledAt"] != before["settledAt"]);
    if let (Some(worktree), Some(sequence)) = (worktree, result["sequence"].as_i64()) {
        script::enqueue(
            dir.to_owned(),
            thread_id.to_owned(),
            worktree.to_owned(),
            sequence,
        );
    }
    Ok(result)
}

fn timestamp(value: Option<&Value>, default: &str) -> Result<Value> {
    let Some(value) = value else {
        return Ok(default.into());
    };
    let text = value.as_str().ok_or("Invalid settlement timestamp")?;
    let date = chrono::DateTime::parse_from_rfc3339(text)?;
    Ok(date
        .with_timezone(&chrono::Utc)
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        .into())
}
