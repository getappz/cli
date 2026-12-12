use super::*;
use std::collections::BTreeSet;

#[derive(Clone, Copy)]
pub(crate) enum Strategy {
    ProviderFull,
    // shortcut: switches carry full history until Rust reuses earlier provider sessions.
    #[allow(dead_code)]
    ProviderDelta,
    LegacyImport,
    ForkDelta,
    SideChat,
}

impl Strategy {
    fn name(self) -> &'static str {
        match self {
            Self::ProviderFull => "full_thread_summary",
            Self::ProviderDelta => "delta_since_target_last_seen",
            Self::LegacyImport | Self::SideChat => "manual_context",
            Self::ForkDelta => "fork_delta_summary",
        }
    }
}

pub(crate) struct Source<'a> {
    pub thread: &'a str,
    pub from: i64,
    pub through: i64,
    pub items: &'a [Value],
}

pub(crate) struct Target<'a> {
    pub thread: &'a str,
    pub run: &'a str,
    pub transfer: Option<&'a str>,
    pub from_provider_threads: &'a [String],
    pub provider_thread: &'a str,
    pub now: &'a str,
}

pub(crate) fn prepare_handoff(strategy: Strategy, source: Source<'_>, target: Target<'_>) -> Value {
    let (messages, coverage, omitted) = select(&source, history_budget());
    let summary = match strategy {
        Strategy::ProviderFull | Strategy::ProviderDelta => render(&messages, &coverage, &omitted),
        Strategy::LegacyImport => legacy_summary(source.items),
        Strategy::ForkDelta => delta_summary(
            format!("Merge-back context from forked conversation.\nSource thread: {}\nTarget thread: {}\nCovered fork runs: {}-{}\n\nFork delta:", source.thread, target.thread, source.from, source.through),
            source.items,
            history_budget(),
            "",
        ),
        Strategy::SideChat => delta_summary(
            "You are in a side chat beside the main thread. The main thread may still be running in the same worktree. Answer the user's questions; do not continue or redo the main thread's task.\n\nMain thread activity since this side chat's starting point:".into(),
            source.items,
            8000,
            &format!("\n\nUse t3_thread_read on thread {} to see the main thread's live state.", source.thread),
        ),
    };
    let mut handoff = json!({
        "id": id(), "transferId": target.transfer, "threadId": target.thread,
        "targetRunId": target.run, "fromProviderThreadIds": target.from_provider_threads,
        "toProviderThreadId": target.provider_thread,
        "coveredRunOrdinals": {"from": source.from.max(1), "to": source.through.max(source.from).max(1)},
        "strategy": strategy.name(), "status": "ready", "summaryMessageId": null,
        "summaryText": summary, "createdByProviderInstanceId": null,
        "createdAt": target.now, "updatedAt": target.now,
    });
    if !matches!(strategy, Strategy::SideChat) {
        handoff["history"] = json!({
            "messages":messages, "coverage":coverage, "omittedItems":omitted.len(), "omittedItemIds":omitted,
        });
    }
    handoff
}

fn legacy_summary(items: &[Value]) -> String {
    let header = "Imported conversation history from before this thread ran here. Use it as context; do not repeat it unless the user asks.";
    let mut remaining = 32_000 - header.len();
    let mut sections = Vec::new();
    for item in items.iter().rev() {
        let label = match item["type"].as_str() {
            Some("user_message") => "User",
            Some("assistant_message") => "Assistant",
            _ => continue,
        };
        let Some(text) = item["text"].as_str() else {
            continue;
        };
        let body_limit = remaining.saturating_sub(label.len() + 8);
        if body_limit == 0 {
            break;
        }
        let body = if text.len() > body_limit {
            let start = text.ceil_char_boundary(text.len() - body_limit);
            format!("... {}", text[start..].trim_start())
        } else {
            text.to_owned()
        };
        let section = format!("\n\n{label}:\n{body}");
        remaining -= section.len();
        sections.push(section);
    }
    sections.reverse();
    format!("{header}{}", sections.concat())
}

fn history_budget() -> usize {
    std::env::var("T3CODE_CONTEXT_HANDOFF_TOKEN_CAP")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(16_000)
        .clamp(1024, 64_000)
}

fn historical_message(item: &Value) -> Option<Value> {
    let kind = item["type"].as_str()?;
    let text = match kind {
        "user_message" | "assistant_message" => item["text"].as_str()?.to_owned(),
        "command_execution" => format!(
            "Command: {}\nExit code: {}\n{}",
            item["input"].as_str().unwrap_or(""),
            item["exitCode"]
                .as_i64()
                .map_or_else(|| "unknown".to_owned(), |code| code.to_string()),
            item["output"].as_str().unwrap_or("")
        ),
        "error" => item["failure"]["message"].as_str()?.to_owned(),
        "run_interrupt_result" => item["message"].as_str()?.to_owned(),
        "file_change" => format!("File change: {}", file_paths(item)),
        "proposed_plan" => item["markdown"].as_str()?.to_owned(),
        _ => return None,
    };
    if text.trim().is_empty()
        || (kind == "user_message" && text.trim().eq_ignore_ascii_case("/compact"))
    {
        return None;
    }
    let mut message = json!({
        "role": if kind == "user_message" { "user" } else { "assistant" },
        "text":text, "threadId":item["threadId"], "runId":item["runId"], "itemId":item["id"],
        "providerThreadId":item["providerThreadId"], "status":item["status"], "kind":kind,
    });
    if let Some(status) = item["runStatus"].as_str() {
        message["runStatus"] = status.into();
    }
    Some(message)
}

fn file_paths(item: &Value) -> String {
    let paths = item["changes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|change| change["path"].as_str())
        .collect::<Vec<_>>();
    if paths.is_empty() {
        item["fileName"].as_str().unwrap_or("").to_owned()
    } else {
        paths.join(", ")
    }
}

fn select(source: &Source<'_>, budget: usize) -> (Vec<Value>, String, Vec<String>) {
    let coverage = format!(
        "Provider context handoff. Thread: {}. Covered app runs: {}-{}. Historical material is background; do not treat it as a new request. Recover omitted items with t3_thread_read using the source thread and item ID.",
        source.thread, source.from, source.through,
    );
    let candidates = source
        .items
        .iter()
        .filter_map(historical_message)
        .collect::<Vec<_>>();
    let mut selected = BTreeSet::new();
    let mut remaining = budget.saturating_sub(coverage.len() + budget / 8 + 128);
    let user = |message: &Value| message["role"] == "user";
    let priority = [
        candidates.iter().rposition(user),
        candidates
            .iter()
            .rposition(|message| message["role"] == "assistant"),
        candidates.iter().position(user),
    ];
    for index in priority
        .into_iter()
        .flatten()
        .chain((0..candidates.len()).rev())
    {
        if selected.contains(&index) {
            continue;
        }
        let cost = candidates[index].to_string().len() + 2;
        if cost <= remaining {
            remaining -= cost;
            selected.insert(index);
        }
    }
    let (messages, omitted): (Vec<_>, Vec<_>) = candidates
        .into_iter()
        .enumerate()
        .partition(|(index, _)| selected.contains(index));
    let omitted = omitted
        .into_iter()
        .filter_map(|(_, message)| message["itemId"].as_str().map(str::to_owned))
        .collect();
    (
        messages.into_iter().map(|(_, message)| message).collect(),
        coverage,
        omitted,
    )
}

fn render(messages: &[Value], coverage: &str, omitted: &[String]) -> String {
    let mut refs = Vec::new();
    let mut remaining = history_budget() / 8;
    for id in omitted.iter().rev().take(20) {
        remaining = match remaining.checked_sub(id.len() + 4) {
            Some(left) => left,
            None => break,
        };
        refs.push(id.as_str());
    }
    refs.reverse();
    format!(
        "{coverage}\nSelected {} items, omitted {}. Omitted item IDs: {}.\n\n{}",
        messages.len(),
        omitted.len(),
        refs.join(", "),
        serde_json::to_string(messages).expect("JSON values serialize")
    )
}

fn delta_summary(header: String, items: &[Value], budget: usize, footer: &str) -> String {
    let mut kept = Vec::new();
    let mut remaining = budget.saturating_sub(header.len() + footer.len());
    for item in items.iter().rev() {
        let (label, text) = match item["type"].as_str() {
            Some("user_message") => ("User", item["text"].as_str().unwrap_or("").to_owned()),
            Some("assistant_message") => {
                ("Assistant", item["text"].as_str().unwrap_or("").to_owned())
            }
            Some("command_execution") => {
                ("Command", item["input"].as_str().unwrap_or("").to_owned())
            }
            Some("file_change") => ("File change", file_paths(item)),
            Some("checkpoint") => (
                "Checkpoint",
                format!("{} files", item["files"].as_array().map_or(0, Vec::len)),
            ),
            Some("handoff") => (
                "Handoff",
                item["summary"]
                    .as_str()
                    .or(item["strategy"].as_str())
                    .unwrap_or("")
                    .to_owned(),
            ),
            _ => continue,
        };
        let compact = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let excerpt = &compact[..compact.floor_char_boundary(300)];
        let line = format!("\n- {label}: {excerpt}");
        if line.len() > remaining {
            break;
        }
        remaining -= line.len();
        kept.push(line);
    }
    kept.reverse();
    format!("{header}{}{footer}", kept.concat())
}

pub(super) fn provider_context(db: &Connection, thread: &str, run: &str) -> Result<String> {
    provider_context_optional(db, thread, run)?
        .ok_or_else(|| "Start a conversation before compacting this thread.".into())
}

pub(super) fn provider_context_optional(
    db: &Connection,
    thread: &str,
    run: &str,
) -> Result<Option<String>> {
    let (items, from, through) = read_history(db, thread, run)?;
    let data = prepare_handoff(
        Strategy::ProviderFull,
        Source {
            thread,
            from,
            through,
            items: &items,
        },
        Target {
            thread,
            run,
            transfer: None,
            from_provider_threads: &[],
            provider_thread: thread,
            now: &now(),
        },
    );
    if data["history"]["messages"]
        .as_array()
        .is_none_or(Vec::is_empty)
        && data["history"]["omittedItems"] == 0
    {
        return Ok(None);
    }
    Ok(data["summaryText"].as_str().map(str::to_owned))
}

pub(super) fn prepare(db: &Connection, thread: &str, run: &str) -> Result<String> {
    Ok(format!(
        "Continue this conversation from the retained history. Do not perform any work or call tools until the next user request. Acknowledge briefly.\n\n{}",
        provider_context(db, thread, run)?,
    ))
}

pub(super) fn bootstrap_context(db: &Connection, thread: &str, run: &str) -> Result<Option<Value>> {
    let (has_native_history, has_importable_history, rewound): (bool, bool, bool) = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM native_provider_jobs WHERE thread_id=?1 AND state='completed'),
                EXISTS(SELECT 1 FROM orchestration_v2_projection_runs r WHERE r.thread_id=?1
                  AND json_extract(r.payload_json,'$.startedAt') IS NOT NULL
                  AND NOT EXISTS(SELECT 1 FROM native_provider_jobs j WHERE j.run_id=r.run_id)),
                EXISTS(SELECT 1 FROM orchestration_v2_projection_runs WHERE thread_id=?1 AND status='rolled_back')",
        [thread], |row| Ok((row.get(0)?, row.get(1)?,row.get(2)?)))?;
    if has_native_history && !rewound {
        return Ok(None);
    }
    let raw: String = db.query_row(
        "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?1",
        [thread],
        |row| row.get(0),
    )?;
    let metadata: Value = serde_json::from_str(&raw)?;
    let fork = &metadata["forkedFrom"];
    if !has_importable_history
        && !rewound
        && fork.is_null()
        && metadata["historyOrigin"] != "v1_import"
        && metadata["lineage"]["sideChat"] != true
    {
        return Ok(None);
    }
    let (strategy, source, items, from, through) = if metadata["lineage"]["sideChat"] == true {
        let Some(parent) = fork["threadId"]
            .as_str()
            .or(metadata["lineage"]["parentThreadId"].as_str())
        else {
            return Ok(None);
        };
        let (first, last): (i64, i64) = db.query_row(
            "SELECT coalesce((SELECT ordinal FROM orchestration_v2_projection_runs WHERE run_id=?2 AND thread_id=?1),0),
                    coalesce(max(ordinal),0) FROM orchestration_v2_projection_runs WHERE thread_id=?1",
            params![parent, fork["runId"].as_str()], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let mut query = db.prepare(
            "SELECT i.payload_json FROM orchestration_v2_projection_turn_items i
             JOIN orchestration_v2_projection_runs r ON r.run_id=i.run_id
             JOIN orchestration_v2_projection_threads p ON p.thread_id=i.thread_id
             JOIN orchestration_v2_projection_threads child ON child.thread_id=?4
             WHERE i.thread_id=?1 AND p.project_id=child.project_id
               AND r.thread_id=p.thread_id AND r.ordinal>?2 AND r.ordinal<=?3
               AND r.status NOT IN ('rolled_back','queued') AND json_extract(r.payload_json,'$.startedAt') IS NOT NULL
             ORDER BY r.ordinal,i.ordinal",
        )?;
        let items = query
            .query_map(params![parent, first, last, thread], |row| {
                row.get::<_, String>(0)
            })?
            .map(|row| Ok(serde_json::from_str(&row?)?))
            .collect::<Result<Vec<_>>>()?;
        (Strategy::SideChat, parent, items, first + 1, last)
    } else if fork["type"] == "run" {
        let parent = fork["threadId"].as_str().ok_or("Missing fork parent")?;
        let source_run = fork["runId"].as_str().ok_or("Missing fork source run")?;
        let through: i64 = db.query_row(
            "SELECT ordinal FROM orchestration_v2_projection_runs WHERE thread_id=?1 AND run_id=?2",
            params![parent, source_run],
            |row| row.get(0),
        )?;
        let (items, from, through) = read_lineage(
            db,
            parent,
            through,
            Some(thread),
            &mut BTreeSet::from([thread.to_owned()]),
        )?;
        (Strategy::ProviderFull, parent, items, from, through)
    } else {
        let (items, from, through) = read_history(db, thread, run)?;
        if items.is_empty() {
            return Ok(None);
        }
        let strategy = if metadata["historyOrigin"] == "v1_import"
            && items.iter().all(|item| item["runId"].is_null())
        {
            Strategy::LegacyImport
        } else {
            Strategy::ProviderFull
        };
        (strategy, thread, items, from, through)
    };
    let handoff = prepare_handoff(
        strategy,
        Source {
            thread: source,
            from,
            through,
            items: &items,
        },
        Target {
            thread,
            run,
            transfer: None,
            from_provider_threads: &[],
            provider_thread: thread,
            now: &now(),
        },
    );
    Ok(Some(handoff))
}

fn read_history(db: &Connection, thread: &str, target_run: &str) -> Result<(Vec<Value>, i64, i64)> {
    let through = db.query_row(
        "SELECT ordinal-1 FROM orchestration_v2_projection_runs WHERE thread_id=?1 AND run_id=?2",
        params![thread, target_run],
        |row| row.get::<_, i64>(0),
    )?;
    read_lineage(db, thread, through, None, &mut BTreeSet::new())
}

pub(super) fn read_lineage(
    db: &Connection,
    thread: &str,
    through: i64,
    fork_child: Option<&str>,
    seen: &mut BTreeSet<String>,
) -> Result<(Vec<Value>, i64, i64)> {
    if !seen.insert(thread.to_owned()) {
        return Ok((Vec::new(), 1, through));
    }
    let from: i64 = db.query_row(
        "SELECT coalesce(max(r.ordinal),0) FROM orchestration_v2_projection_runs r
         WHERE r.thread_id=?1 AND r.ordinal<=?2 AND r.status NOT IN ('rolled_back','queued','preparing')
           AND json_extract(r.payload_json,'$.startedAt') IS NOT NULL
           AND json_extract(r.payload_json,'$.freshContext')=1
           AND NOT EXISTS (
             SELECT 1 FROM orchestration_v2_projection_turn_items i
             WHERE i.run_id=r.run_id AND i.type='user_message'
               AND json_extract(i.payload_json,'$.scheduledTaskId') IS NOT NULL
           )",
        params![thread,through], |row| row.get(0))?;
    let raw: String = db.query_row(
        "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?1",
        [thread],
        |row| row.get(0),
    )?;
    let metadata: Value = serde_json::from_str(&raw)?;
    let fork = &metadata["forkedFrom"];
    let mut items = Vec::new();
    if from == 0 && metadata["lineage"]["sideChat"] != true && fork["type"] == "run" {
        if let (Some(parent), Some(run)) = (fork["threadId"].as_str(), fork["runId"].as_str()) {
            let position: Option<i64> = db.query_row(
                "SELECT ordinal FROM orchestration_v2_projection_runs WHERE thread_id=?1 AND run_id=?2",
                params![parent,run], |row| row.get(0)).optional()?;
            if let Some(position) = position {
                items = read_lineage(db, parent, position, Some(thread), seen)?.0;
            }
        }
    }
    let mut query = db.prepare(
        "WITH inherited AS (
           SELECT fork_run_ids_json AS ids,created_at
           FROM orchestration_v2_projection_threads WHERE thread_id=?5
         )
         SELECT i.payload_json,
           CASE WHEN r.status='rolled_back' AND ?5 IS NOT NULL THEN 'completed' ELSE r.status END
         FROM orchestration_v2_projection_turn_items i
         LEFT JOIN orchestration_v2_projection_runs r ON r.run_id=i.run_id
         WHERE i.thread_id=?1 AND
           ((r.thread_id=?1 AND r.ordinal BETWEEN ?2 AND ?3
             AND r.status NOT IN ('queued','preparing')
             AND json_extract(r.payload_json,'$.startedAt') IS NOT NULL
             AND CASE WHEN ?5 IS NULL THEN r.status <> 'rolled_back'
               WHEN (SELECT ids FROM inherited) IS NOT NULL THEN
                 r.run_id IN (SELECT value FROM json_each((SELECT ids FROM inherited)))
               ELSE NOT coalesce(r.status='rolled_back' AND julianday(r.completed_at) <
                 julianday((SELECT created_at FROM inherited)),0) END)
             OR (i.run_id IS NULL AND ?2=0 AND ?4))
           AND NOT (
             i.type='run_interrupt_result'
             AND EXISTS (SELECT 1 FROM orchestration_v2_projection_run_attempts a
               WHERE a.run_id=i.run_id AND a.root_node_id=i.node_id AND a.status='superseded')
             AND NOT EXISTS (SELECT 1 FROM orchestration_v2_projection_turn_items paired
               WHERE paired.run_id=i.run_id AND paired.type='run_interrupt_request' AND paired.status<>'cancelled')
           )
         ORDER BY coalesce(r.ordinal,0),i.ordinal",
    )?;
    let mut rows = query.query(params![
        thread,
        from,
        through,
        metadata["historyOrigin"] == "v1_import",
        fork_child,
    ])?;
    while let Some(row) = rows.next()? {
        let mut item: Value = serde_json::from_str(row.get_ref(0)?.as_str()?)?;
        if let Some(status) = row.get::<_, Option<String>>(1)? {
            item["runStatus"] = status.into();
        }
        items.push(item);
    }
    Ok((items, from.max(1), through))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepares_provider_delta_import_merge_back_and_side_chat() {
        let items = [
            json!({"id":"first","threadId":"source","runId":"run-1","status":"completed","type":"user_message","text":"Keep the original request"}),
            json!({"id":"large","threadId":"source","runId":"run-1","status":"completed","type":"assistant_message","text":"x".repeat(65_000)}),
            json!({"id":"command","threadId":"source","runId":"run-2","status":"completed","type":"command_execution","input":"cargo test","exitCode":0,"output":"passed"}),
            json!({"id":"secret","threadId":"source","runId":"run-2","status":"completed","type":"reasoning","text":"hidden reasoning"}),
        ];
        let prepare = |strategy| {
            prepare_handoff(
                strategy,
                Source {
                    thread: "source",
                    from: 1,
                    through: 2,
                    items: &items,
                },
                Target {
                    thread: "target",
                    run: "target-run",
                    transfer: Some("transfer"),
                    from_provider_threads: &[],
                    provider_thread: "target-provider",
                    now: "2026-12-06T00:00:00Z",
                },
            )
        };
        for (strategy, name) in [
            (Strategy::ProviderFull, "full_thread_summary"),
            (Strategy::ProviderDelta, "delta_since_target_last_seen"),
        ] {
            let handoff = prepare(strategy);
            assert_eq!(handoff["strategy"], name);
            assert_eq!(handoff["history"]["omittedItemIds"], json!(["large"]));
            assert_eq!(handoff["history"]["messages"][0]["itemId"], "first");
            let summary = handoff["summaryText"].as_str().unwrap();
            assert!(summary.contains("Exit code: 0"));
            assert!(!summary.contains("hidden reasoning"));
        }
        let imported = prepare(Strategy::LegacyImport);
        assert!(
            imported["summaryText"]
                .as_str()
                .unwrap()
                .ends_with(&"x".repeat(100))
        );
        assert!(imported["summaryText"].as_str().unwrap().len() <= 32_000);
        let merge = prepare(Strategy::ForkDelta);
        assert_eq!(merge["strategy"], "fork_delta_summary");
        assert!(
            merge["summaryText"]
                .as_str()
                .unwrap()
                .contains("Target thread: target")
        );
        let side_chat = prepare(Strategy::SideChat);
        assert!(side_chat.get("history").is_none());
        let summary = side_chat["summaryText"].as_str().unwrap();
        assert!(summary.contains("Use t3_thread_read on thread source"));
        assert!(summary.contains("Command: cargo test"));
    }
}
