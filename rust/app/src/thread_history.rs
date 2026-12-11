use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub(crate) struct Entry {
    pub source: String,
    pub id: String,
    pub ordinal: i64,
    pub kind: String,
    pub starts_turn: bool,
    pub message_id: Option<String>,
    pub raw_turn: bool,
    pub run_id: Option<String>,
    pub visibility: &'static str,
    marker: Option<Value>,
    pub deferred: Option<Value>,
}

impl Entry {
    pub fn item(&self, db: &Connection) -> Result<Value> {
        if let Some(marker) = &self.marker {
            return Ok(marker.clone());
        }
        let payload: String = db.query_row(
            "SELECT json_set(payload_json,'$.id',turn_item_id,'$.ordinal',ordinal)
             FROM orchestration_v2_projection_turn_items WHERE thread_id=?1 AND turn_item_id=?2",
            params![self.source, self.id],
            |row| row.get(0),
        )?;
        let mut item: Value = serde_json::from_str(&payload)?;
        if let Some(deferred) = &self.deferred {
            item["deferredWork"] = deferred.clone();
        }
        Ok(item)
    }
}

// Older native jobs wrote 'turn_start' for their queued prompt.
// Check `r.status` before `i.payload_json` so completed/running turns short-circuit without reading JSON blobs.
pub(crate) const LOCAL_VISIBILITY: &str = "
    NOT (i.type='user_message'
       AND (r.status IS 'queued' OR
            (r.status IS 'cancelled' AND json_extract(r.payload_json,'$.startedAt') IS NULL) OR
            (r.status IS 'rolled_back' AND ?2 IS NOT NULL
             AND json_extract(r.payload_json,'$.startedAt') IS NULL
             AND EXISTS (SELECT 1 FROM orchestration_v2_projection_run_attempts a
                         WHERE a.run_id=i.run_id AND a.status='cancelled')))
       AND CASE WHEN json_valid(i.payload_json) THEN
           json_extract(i.payload_json,'$.inputIntent') IS 'queued_turn'
           OR (json_extract(i.payload_json,'$.inputIntent') IS 'turn_start'
               AND i.turn_item_id IS 'item:' || json_extract(r.payload_json,'$.userMessageId')
               AND i.node_id IS 'node:' || r.run_id)
           ELSE 0 END)
    AND NOT (i.type='run_interrupt_result'
       AND EXISTS (SELECT 1 FROM orchestration_v2_projection_run_attempts a
                   WHERE a.run_id=i.run_id AND a.root_node_id=i.node_id AND a.status='superseded')
       AND NOT EXISTS (SELECT 1 FROM orchestration_v2_projection_turn_items paired
                       WHERE paired.thread_id=i.thread_id AND paired.run_id=i.run_id
                         AND paired.type='run_interrupt_request' AND paired.status<>'cancelled'))";

const WORK_ITEM: &str = "SELECT i.status='completed' AND i.inline_work_output=0,
       a.attempt_id, r.status IS 'completed' OR a.status IS 'superseded'
     FROM orchestration_v2_projection_turn_items i
     LEFT JOIN orchestration_v2_projection_runs r ON r.run_id=i.run_id AND r.thread_id=i.thread_id
     LEFT JOIN orchestration_v2_projection_nodes n ON n.node_id=i.node_id
     LEFT JOIN orchestration_v2_projection_run_attempts a ON a.attempt_id=(
       SELECT attempt_id FROM orchestration_v2_projection_run_attempts
       WHERE run_id=i.run_id AND root_node_id=coalesce(n.root_node_id,i.node_id)
       ORDER BY attempt_ordinal DESC LIMIT 1)
     WHERE i.thread_id=?1 AND i.turn_item_id=?2";

fn work_item(
    query: &mut rusqlite::Statement<'_>,
    entry: &Entry,
) -> rusqlite::Result<(bool, Option<String>, bool)> {
    query.query_row(params![entry.source, entry.id], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    })
}

fn work_type(kind: &str) -> bool {
    matches!(
        kind,
        "command_execution"
            | "reasoning"
            | "file_change"
            | "file_search"
            | "web_search"
            | "dynamic_tool"
    )
}

pub(crate) fn work_page(db: &Connection, entries: Vec<Entry>, start: usize) -> Result<Vec<Entry>> {
    let mut query = db.prepare_cached(WORK_ITEM)?;
    let anchor = &entries[start];
    let (_, attempt, _) = work_item(&mut query, anchor)?;
    let source = anchor.source.clone();
    let run = anchor.run_id.clone();
    let mut results = Vec::new();
    for entry in entries.into_iter().skip(start) {
        if entry.source != source || entry.run_id != run || !work_type(&entry.kind) {
            continue;
        }
        let (completed, entry_attempt, _) = work_item(&mut query, &entry)?;
        if completed && entry_attempt == attempt {
            results.push(entry);
        }
    }
    Ok(results)
}

pub(crate) fn foldable_groups(
    db: &Connection,
    entries: &[Entry],
    inline_limit: usize,
) -> Result<Vec<Vec<usize>>> {
    let mut blocked = BTreeSet::new();
    for entry in entries {
        let Some(run) = entry.run_id.as_deref() else {
            continue;
        };
        if matches!(
            entry.kind.as_str(),
            "run_interrupt_request" | "run_interrupt_result"
        ) {
            blocked.insert(run);
        } else if entry.kind == "error" {
            let item = entry.item(db)?;
            if item["status"] == "failed" && item["parentItemId"].is_null() {
                blocked.insert(run);
            }
        }
    }
    let mut query = db.prepare_cached(WORK_ITEM)?;
    let mut segments = BTreeMap::new();
    let mut groups: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for (index, entry) in entries.iter().enumerate() {
        let Some(run) = entry.run_id.as_deref() else {
            continue;
        };
        let segment = segments.entry(run).or_insert(0);
        if entry.kind == "user_message" {
            *segment += 1;
        }
        if blocked.contains(run) || !work_type(&entry.kind) {
            continue;
        }
        let (completed, attempt, foldable) = work_item(&mut query, entry)?;
        if completed && foldable {
            groups
                .entry((&entry.source, run, *segment, attempt))
                .or_default()
                .push(index);
        }
    }
    Ok(groups
        .into_values()
        .filter(|group| group.len() > inline_limit)
        .collect())
}

pub(crate) fn visible(db: &Connection, thread: &str) -> Result<Vec<Entry>> {
    let mut entries = lineage(db, thread, None, &mut BTreeSet::new())?;
    let mut started = BTreeSet::new();
    for entry in &mut entries {
        if matches!(entry.kind.as_str(), "user_message" | "notification") {
            let first = entry
                .run_id
                .as_ref()
                .is_some_and(|id| started.insert(id.clone()));
            if entry.kind == "notification" {
                entry.raw_turn = first;
            }
        }
    }
    Ok(entries)
}

fn lineage(
    db: &Connection,
    thread: &str,
    cutoff: Option<(&str, i64)>,
    seen: &mut BTreeSet<String>,
) -> Result<Vec<Entry>> {
    if !seen.insert(thread.to_owned()) {
        return Ok(Vec::new());
    }
    let meta: Option<(String, String)> = db
        .query_row(
            "SELECT payload_json,created_at FROM orchestration_v2_projection_threads
         WHERE thread_id=?1 AND (?2 OR deleted_at IS NULL)",
            params![thread, cutoff.is_some()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((meta, created_at)) = meta else {
        return Ok(Vec::new());
    };
    let meta: Value = serde_json::from_str(&meta)?;
    let fork = &meta["forkedFrom"];
    let mut rows = Vec::new();
    if meta["lineage"]["sideChat"] != true
        && fork["type"] == "run"
        && let (Some(parent), Some(run)) = (fork["threadId"].as_str(), fork["runId"].as_str())
        && !seen.contains(parent)
    {
        let ordinal: Option<i64> = db.query_row(
            "SELECT ordinal FROM orchestration_v2_projection_runs WHERE thread_id=?1 AND run_id=?2",
            params![parent, run], |row| row.get(0),
        ).optional()?;
        if let Some(ordinal) = ordinal {
            rows = lineage(db, parent, Some((thread, ordinal)), seen)?;
            for row in &mut rows {
                row.visibility = "inherited";
            }
        }
        if ordinal.is_some()
            || db.query_row(
                "SELECT EXISTS (SELECT 1 FROM orchestration_v2_projection_threads WHERE thread_id=?1)",
                [parent],
                |row| row.get::<_, bool>(0),
            )?
        {
            let id = format!("turn-item:fork:{thread}");
            let marker = json!({
                "id":id,"threadId":thread,"runId":null,"nodeId":null,"providerTurnId":null,
                "nativeItemRef":null,"parentItemId":null,"ordinal":0,"status":"completed",
                "title":"Forked from conversation","startedAt":null,"completedAt":created_at,
                "updatedAt":created_at,"type":"fork","source":fork,"targetThreadId":thread,
            });
            rows.push(Entry {
                source: parent.into(),
                id,
                ordinal: 0,
                kind: "fork".into(),
                starts_turn: false,
                visibility: "synthetic",
                marker: Some(marker),
                deferred: None,
                message_id: None,
                raw_turn: false,
                run_id: None,
            });
        }
    }
    let sql = format!(
        "SELECT i.turn_item_id,i.ordinal,i.type,
           CASE WHEN i.type='user_message' AND json_valid(i.payload_json) THEN
             (json_extract(i.payload_json,'$.createdBy') IS 'user'
                AND coalesce(json_extract(i.payload_json,'$.inputIntent') IN ('turn_start','queued_turn'),0))
             ELSE 0 END,
           CASE WHEN i.type IN ('user_message','assistant_message') AND json_valid(i.payload_json)
                THEN json_extract(i.payload_json,'$.messageId') END,
           CASE WHEN i.type='user_message' AND json_valid(i.payload_json) THEN
             coalesce(json_extract(i.payload_json,'$.inputIntent') IN ('turn_start','queued_turn'),0)
             ELSE 0 END,
           i.run_id
         FROM orchestration_v2_projection_turn_items i
         LEFT JOIN orchestration_v2_projection_runs r ON r.run_id=i.run_id AND r.thread_id=i.thread_id
         LEFT JOIN orchestration_v2_projection_threads fork ON fork.thread_id=?2
         WHERE i.thread_id=?1 AND (
           (?2 IS NULL AND r.status IS NOT 'rolled_back')
           OR (?2 IS NOT NULL AND (
             (i.run_id IS NULL AND ?4)
             OR (r.ordinal<=?3 AND CASE WHEN fork.fork_run_ids_json IS NOT NULL THEN
               r.run_id IN (SELECT value FROM json_each(fork.fork_run_ids_json))
               ELSE NOT coalesce(r.status='rolled_back'
                 AND julianday(r.completed_at)<julianday(fork.created_at),0) END)
           ))
         ) AND {LOCAL_VISIBILITY}
           AND (i.turn_item_id NOT GLOB 'migration:v1:turn-item:*' OR {published})
         ORDER BY i.ordinal,i.turn_item_id",
        published = crate::legacy_history::published_event("i.thread_id", "i.turn_item_id"),
    );
    let mut query = db.prepare_cached(&sql)?;
    let local = query.query_map(
        params![
            thread,
            cutoff.map(|(child, _)| child),
            cutoff.map(|(_, ordinal)| ordinal),
            meta["historyOrigin"] == "v1_import",
        ],
        |row| {
            Ok(Entry {
                source: thread.into(),
                id: row.get(0)?,
                ordinal: row.get(1)?,
                kind: row.get(2)?,
                starts_turn: row.get(3)?,
                visibility: "local",
                marker: None,
                deferred: None,
                message_id: row.get(4)?,
                raw_turn: row.get(5)?,
                run_id: row.get(6)?,
            })
        },
    )?;
    for row in local {
        rows.push(row?);
    }
    Ok(rows)
}
