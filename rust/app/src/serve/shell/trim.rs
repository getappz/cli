//! What a shell subscriber that opted in does not get. Mirrors Node's `trimShellSnapshot`.
use super::{Connection, Result, Value, json, pending_work};
use std::collections::{HashMap, HashSet};

const NEWEST_SETTLED_KEPT: usize = 25;

#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub(crate) struct Trims {
    pub(crate) idle_subagents: bool,
    pub(crate) older_settled: bool,
}

fn ids(db: &Connection, sql: &str) -> Result<HashSet<String>> {
    Ok(db
        .prepare_cached(sql)?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

fn subagent(thread: &Value) -> bool {
    thread["lineage"]["relationshipToParent"] == "subagent"
}

/// A thread the sidebar lists on its own row.
fn listed(thread: &Value) -> bool {
    !subagent(thread)
        && thread["lineage"]["sideChat"] != true
        && thread["lineage"]["workflowStep"] != true
}

fn older(thread: &Value, before: &str) -> bool {
    listed(thread)
        && thread["delegatedFrom"].is_null()
        && thread["settledOverride"] == "settled"
        // ISO strings in one format, so string order is time order.
        && thread["settledAt"].as_str().is_some_and(|at| at < before)
}

pub(super) fn apply(db: &Connection, snapshot: &Value, trims: Trims, now: &str) -> Result<Value> {
    let rows = snapshot["threads"].as_array().ok_or("Missing threads")?;
    // Threads with a task in a linked environment, whose clients nest it under them.
    let remote_parents = ids(
        db,
        "SELECT thread_id FROM orchestration_v2_projection_subagents
         WHERE origin='app_owned' AND child_thread_id IS NULL
           AND json_type(payload_json,'$.remoteChild')='object'",
    )?;
    // Only these can have background work, so finished threads cost no lookups.
    let maybe_working = ids(
        db,
        "SELECT thread_id FROM orchestration_v2_projection_turn_items
           INDEXED BY orchestration_v2_projection_turn_items_shell_pending_idx
           WHERE type IN ('command_execution','dynamic_tool','subagent')
             AND status NOT IN ('completed','interrupted','failed','cancelled')
         UNION SELECT thread_id FROM orchestration_v2_projection_subagents
           WHERE origin='app_owned' AND completion_delivery_state IN ('claimed','pending')
         UNION SELECT thread_id FROM orchestration_v2_projection_provider_threads
           WHERE CASE WHEN json_valid(payload_json)
             THEN json_array_length(payload_json,'$.pendingBackgroundTasks') > 0 ELSE 0 END
         UNION SELECT t.thread_id FROM orchestration_v2_projection_threads t
           WHERE CASE WHEN json_valid(t.payload_json) THEN EXISTS (
             SELECT 1 FROM json_each(t.payload_json,'$.pullRequests') link
             WHERE json_type(link.value,'$.watch') IS NOT NULL) ELSE 0 END",
    )?;
    let live = |thread: &Value| -> Result<bool> {
        if !thread["activityRunStatus"].is_null()
            || !thread["pendingRuntimeRequest"].is_null()
            || matches!(
                thread["status"].as_str(),
                Some("queued" | "preparing" | "starting" | "running" | "waiting")
            )
        {
            return Ok(true);
        }
        Ok(thread["id"]
            .as_str()
            .is_some_and(|id| maybe_working.contains(id))
            && !pending_work(db, thread)?.is_empty())
    };
    let remote = |thread: &Value| {
        thread["id"]
            .as_str()
            .is_some_and(|id| remote_parents.contains(id))
    };
    let parents: HashSet<&str> = rows
        .iter()
        .filter(|thread| subagent(thread))
        .filter_map(|thread| thread["lineage"]["parentThreadId"].as_str())
        .collect();

    let mut kept = Vec::with_capacity(rows.len());
    for thread in rows {
        if !trims.idle_subagents
            || !subagent(thread)
            || thread["id"].as_str().is_some_and(|id| parents.contains(id))
            || remote(thread)
            || live(thread)?
        {
            kept.push(thread);
        }
    }

    let mut next = Value::Object(
        snapshot
            .as_object()
            .ok_or("Invalid shell snapshot")?
            .iter()
            .map(|(key, value)| {
                let value = if key == "threads" { Value::Null } else { value.clone() };
                (key.clone(), value)
            })
            .collect(),
    );
    if trims.older_settled {
        // The cut and the counts read every row, sent or not.
        let mut settled: Vec<&str> = rows
            .iter()
            .filter(|thread| listed(thread) && thread["settledOverride"] == "settled")
            .filter_map(|thread| thread["settledAt"].as_str())
            .collect();
        settled.sort_unstable_by(|left, right| right.cmp(left));
        let before = settled
            .get(NEWEST_SETTLED_KEPT - 1)
            .or(settled.last())
            .copied()
            .unwrap_or(now);
        let mut order = Vec::<&str>::new();
        let mut counts = HashMap::<&str, u64>::new();
        for project in rows
            .iter()
            .filter(|thread| older(thread, before))
            .filter_map(|thread| thread["projectId"].as_str())
        {
            let count = counts.entry(project).or_default();
            if *count == 0 {
                order.push(project);
            }
            *count += 1;
        }
        // Walks over shell rows must reach a kept subagent or side chat's ancestors.
        let ancestors: HashSet<&str> = kept
            .iter()
            .filter(|thread| !listed(thread))
            .flat_map(|thread| {
                ["parentThreadId", "rootThreadId"].map(|key| thread["lineage"][key].as_str())
            })
            .flatten()
            .collect();
        let mut recent = Vec::with_capacity(kept.len());
        for thread in kept {
            if !older(thread, before)
                || !thread["pinnedAt"].is_null()
                || thread["snoozedUntil"].as_str().is_some_and(|at| at > now)
                || thread["id"]
                    .as_str()
                    .is_some_and(|id| ancestors.contains(id))
                || remote(thread)
                || live(thread)?
            {
                recent.push(thread);
            }
        }
        kept = recent;
        next["olderSettled"] = json!({
            "before": before,
            "asOfSequence": snapshot["snapshotSequence"],
            "counts": order.iter().map(|project| json!({"projectId":project,"count":counts[project]}))
                .collect::<Vec<_>>(),
        });
    }
    next["threads"] = kept.into_iter().cloned().collect();
    Ok(next)
}
