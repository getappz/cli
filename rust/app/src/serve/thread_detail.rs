use super::{Arc, Connection, Path, StatusCode, Value, json, shell};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

mod replay;
mod wire;
use wire::items as wire_items;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

const PAGE_ITEMS: usize = 75;
const LOCAL_ITEMS: &str = "FROM orchestration_v2_projection_turn_items i
    WHERE i.thread_id=?1 AND i.type IN ('user_message','assistant_message','system_notice','error','proposed_plan','reasoning','checkpoint',
      'command_execution','file_change','dynamic_tool','web_search','todo_list','file_search')";
const VISIBLE_RUN: &str = "AND NOT EXISTS (
    SELECT 1 FROM orchestration_v2_projection_runs r
    WHERE r.run_id=i.run_id AND r.thread_id=i.thread_id
      AND (r.status IN ('rolled_back','queued') OR (r.status='cancelled'
        AND json_extract(r.payload_json,'$.startedAt') IS NULL
        AND json_type(r.payload_json,'$.restartContinuationOfRunId') IS NULL))
)";
const ITEM_PAYLOAD: &str = "json_set(i.payload_json,'$.id',i.turn_item_id,'$.ordinal',i.ordinal)";
const MESSAGES: &str =
    "SELECT payload_json FROM orchestration_v2_projection_messages WHERE thread_id=?1";

pub(super) enum View {
    Full,
    Bounded,
    History,
}

pub(super) fn http_route(path: &str) -> Option<(String, View)> {
    let path = path.strip_prefix("/api/orchestration/threads/")?;
    let (raw_id, view) = if let Some(id) = path.strip_suffix("/bounded") {
        (id, View::Bounded)
    } else if let Some(id) = path.strip_suffix("/history") {
        (id, View::History)
    } else {
        (path, View::Full)
    };
    if raw_id.contains('/') {
        return None;
    }
    let id = percent_encoding::percent_decode_str(raw_id)
        .decode_utf8()
        .ok()?;
    (!id.is_empty() && id.trim() == id).then(|| (id.into_owned(), view))
}

pub(super) fn http_snapshot(
    dir: &Path,
    id: &str,
    view: View,
    query: &str,
) -> std::result::Result<Value, StatusCode> {
    if matches!(view, View::History) {
        return history_page(dir, id, query);
    }
    let mut snapshot = snapshot(dir, id, matches!(view, View::Bounded))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;
    snapshot.as_object_mut().unwrap().remove("kind");
    Ok(snapshot)
}

#[derive(Deserialize, Serialize)]
struct Cursor {
    v: u8,
    seq: u64,
    st: String,
    si: String,
    p: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    o: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    inclusive: bool,
}

fn history_page(dir: &Path, id: &str, query: &str) -> std::result::Result<Value, StatusCode> {
    let query: BTreeMap<_, _> = url::form_urlencoded::parse(query.as_bytes()).collect();
    let invalid = StatusCode::BAD_REQUEST;
    let encoded = query
        .get("cursor")
        .filter(|value| value.len() <= 4096)
        .ok_or(invalid)?;
    let decoded = URL_SAFE_NO_PAD
        .decode(encoded.as_bytes())
        .map_err(|_| invalid)?;
    let cursor: Cursor = serde_json::from_slice(&decoded).map_err(|_| invalid)?;
    if cursor.v != 1 || cursor.st != id || cursor.si.trim().is_empty() {
        return Err(invalid);
    }

    let internal = StatusCode::INTERNAL_SERVER_ERROR;
    let db = shell::open(dir).map_err(|_| internal)?;
    let tx = db.unchecked_transaction().map_err(|_| internal)?;
    let exists: bool = tx
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM orchestration_v2_projection_threads
         WHERE thread_id=?1 AND deleted_at IS NULL)",
            [id],
            |row| row.get(0),
        )
        .map_err(|_| internal)?;
    if !exists {
        return Err(StatusCode::NOT_FOUND);
    }
    let sequence = u64::try_from(sequence(&tx, id).map_err(|_| internal)?).map_err(|_| internal)?;
    if cursor.seq > sequence {
        return Err(invalid);
    }
    let ordinal: Option<i64> = tx
        .query_row(
            &format!("SELECT i.ordinal {LOCAL_ITEMS} AND i.turn_item_id=?2 {VISIBLE_RUN}"),
            [id, &cursor.si],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| internal)?;
    let ordinal = ordinal
        .or_else(|| cursor.o.and_then(|ordinal| i64::try_from(ordinal).ok()))
        .ok_or(invalid)?;
    let conversation = query.get("view").is_some_and(|view| view == "conversation");
    let items = records(
        &tx,
        rusqlite::params![
            id,
            cursor.si,
            ordinal,
            cursor.inclusive,
            conversation,
            PAGE_ITEMS as i64 + 1
        ],
        &format!(
            "SELECT {ITEM_PAYLOAD} {LOCAL_ITEMS}
         AND (i.ordinal, i.turn_item_id) <= (?3, ?2)
         AND (?4 OR i.turn_item_id <> ?2)
         AND (NOT ?5 OR i.type IN ('user_message','assistant_message','system_notice','error','proposed_plan','checkpoint')) {VISIBLE_RUN}
         ORDER BY i.ordinal DESC, i.turn_item_id DESC LIMIT ?6"
        ),
    )
    .map_err(|_| internal)?;
    tx.commit().map_err(|_| internal)?;
    let items = wire_items(items);
    let rows: Vec<_> = items
        .iter()
        .rev()
        .enumerate()
        .map(|(position, item)| projected_item(id, position, item))
        .collect();
    let (items, cursor) = recent_page(&rows, id, sequence);
    Ok(json!({
        "snapshotSequence": sequence,
        "items": items,
        "nextCursor": cursor,
        "hasMoreHistory": cursor.is_some(),
    }))
}

fn recent_page(rows: &[Value], id: &str, sequence: u64) -> (Vec<Value>, Option<String>) {
    let mut size = 0;
    let mut start = rows.len();
    for row in rows.iter().rev().take(PAGE_ITEMS) {
        size += row.to_string().len();
        if size > 1_048_576 && start < rows.len() {
            break;
        }
        start -= 1;
    }
    let cursor = (start > 0).then(|| {
        let anchor = &rows[start];
        let cursor = Cursor {
            v: 1,
            seq: sequence,
            st: id.to_owned(),
            si: anchor["sourceItemId"].as_str().unwrap().to_owned(),
            p: anchor["position"].as_u64().unwrap() as usize,
            o: anchor["item"]["ordinal"].as_u64(),
            inclusive: false,
        };
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&cursor).unwrap())
    });
    let items = rows[start..]
        .iter()
        .enumerate()
        .map(|(position, row)| {
            let mut row = row.clone();
            row["position"] = json!(position);
            row
        })
        .collect();
    (items, cursor)
}

/// `orchestration.getTurnItem`.
pub(super) fn turn_item(dir: &Path, thread: &str, item: &str) -> Result<Value> {
    wire::get(&shell::open(dir)?, thread, item)
}

pub(super) fn snapshot(dir: &Path, id: &str, bounded: bool) -> Result<Option<Value>> {
    let db = shell::open(dir)?;
    let tx = db.unchecked_transaction()?;
    let result = read(&tx, id, bounded)?;
    tx.commit()?;
    Ok(result)
}

type Cached = (i64, Option<Arc<Value>>);

#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct Selection {
    pub id: String,
    pub bounded: bool,
}

pub(super) struct Update {
    pub snapshot: Arc<Value>,
    pub replay: Option<Vec<Value>>,
}

#[derive(Default)]
pub(super) struct Feed {
    db: Option<Connection>,
    snapshots: BTreeMap<Selection, Cached>,
}

impl Feed {
    pub(super) fn read<K: Clone + Ord>(
        &mut self,
        dir: &Path,
        active: &BTreeSet<Selection>,
        requested: &BTreeMap<K, (Selection, Option<u64>)>,
    ) -> Result<BTreeMap<K, Option<Update>>> {
        self.snapshots.retain(|id, _| active.contains(id));
        if requested.is_empty() {
            return Ok(BTreeMap::new());
        }
        if self.db.is_none() {
            self.db = Some(shell::open(dir)?);
        }
        let tx = self.db.as_ref().unwrap().unchecked_transaction()?;
        let version = tx.query_row("PRAGMA data_version", [], |row| row.get(0))?;
        let mut result = BTreeMap::new();
        for (request_id, (selection, after)) in requested {
            let entry = self
                .snapshots
                .entry(selection.clone())
                .or_insert((-1, None));
            if entry.0 != version {
                // A bad projection for one thread should not end other thread subscriptions.
                let next = read(&tx, &selection.id, selection.bounded).ok().flatten();
                if entry.1.as_deref() != next.as_ref() {
                    entry.1 = next.map(Arc::new);
                }
                entry.0 = version;
            }
            let update = entry.1.as_ref().map(|snapshot| {
                let replay = after.and_then(|after| {
                    let through = snapshot["snapshotSequence"].as_u64()?;
                    if after >= through {
                        return None;
                    }
                    replay::read(&tx, &selection.id, after, through)
                        .ok()
                        .flatten()
                });
                Update {
                    snapshot: snapshot.clone(),
                    replay,
                }
            });
            result.insert(request_id.clone(), update);
        }
        tx.commit()?;
        Ok(result)
    }
}

fn read(db: &Connection, id: &str, bounded: bool) -> Result<Option<Value>> {
    let raw = db.query_row(
        "SELECT json_set(payload_json, '$.id', thread_id, '$.projectId', project_id,
                  '$.title', title, '$.providerInstanceId', coalesce(provider_instance_id, default_provider),
                  '$.runtimeMode', runtime_mode, '$.interactionMode', interaction_mode,
                  '$.activeProviderThreadId', active_provider_thread_id, '$.createdAt', created_at,
                  '$.updatedAt', updated_at, '$.archivedAt', archived_at, '$.deletedAt', deleted_at)
         FROM orchestration_v2_projection_threads WHERE thread_id=?1 AND deleted_at IS NULL",
        [id], |row| row.get::<_, String>(0),
    ).optional()?;
    let Some(raw) = raw else { return Ok(None) };
    let mut thread: Value = serde_json::from_str(&raw)?;
    for field in ["branch", "worktreePath", "forkedFrom"] {
        if thread.get(field).is_none() {
            thread[field] = Value::Null;
        }
    }
    if thread["modelSelection"].is_object() && thread["modelSelection"].get("instanceId").is_none()
    {
        thread["modelSelection"]["instanceId"] = thread["providerInstanceId"].clone();
    }

    let sequence = sequence(db, id)?;
    let runs = records(db, [id],
        "SELECT json_set(payload_json, '$.id', run_id, '$.threadId', thread_id, '$.ordinal', ordinal,
          '$.status', status, '$.providerThreadId', provider_thread_id, '$.requestedAt', requested_at,
          '$.providerInstanceId', coalesce(provider_instance_id, json_extract(payload_json,'$.modelSelection.instanceId')),
          '$.completedAt', completed_at, '$.startedAt', json_extract(payload_json,'$.startedAt'),
          '$.rootNodeId', json_extract(payload_json,'$.rootNodeId'), '$.activeAttemptId', json_extract(payload_json,'$.activeAttemptId'),
          '$.checkpointId', json_extract(payload_json,'$.checkpointId'), '$.contextHandoffId', json_extract(payload_json,'$.contextHandoffId'))
         FROM orchestration_v2_projection_runs WHERE thread_id=?1 ORDER BY ordinal")?;
    let (window, cursor) = if bounded {
        let newest = records(
            db,
            rusqlite::params![id, PAGE_ITEMS as i64 + 1],
            &format!(
                "SELECT {ITEM_PAYLOAD} {LOCAL_ITEMS} {VISIBLE_RUN}
                      ORDER BY i.ordinal DESC, i.turn_item_id DESC LIMIT ?2"
            ),
        )?;
        let newest = wire_items(newest);
        let rows: Vec<_> = newest
            .iter()
            .rev()
            .enumerate()
            .map(|(position, item)| projected_item(id, position, item))
            .collect();
        recent_page(&rows, id, u64::try_from(sequence)?)
    } else {
        (Vec::new(), None)
    };
    let (items, visible_items, messages) = if cursor.is_some() {
        let items: Vec<_> = window.iter().map(|row| row["item"].clone()).collect();
        let messages = window_messages(db, id, &items, &runs)?;
        (items, window, messages)
    } else {
        full_timeline(db, id, &runs)?
    };
    let mut projection = json!({
        "updatedAt":thread["updatedAt"],"thread":thread,"runs":runs,"messages":messages,
        "turnItems":items,"visibleTurnItems":visible_items,
        "subagents":[],"checkpointScopes":[],"checkpoints":[],"contextHandoffs":[],"contextTransfers":[],
    });
    for (field, table, order) in [
        ("attempts", "run_attempts", "run_id, attempt_ordinal"),
        ("nodes", "nodes", "rowid"),
        (
            "providerSessions",
            "provider_sessions",
            "updated_at, provider_session_id",
        ),
        (
            "providerThreads",
            "provider_threads",
            "updated_at, provider_thread_id",
        ),
        (
            "providerTurns",
            "provider_turns",
            "provider_thread_id, ordinal",
        ),
        (
            "runtimeRequests",
            "runtime_requests",
            "created_at, runtime_request_id",
        ),
        ("plans", "plans", "rowid"),
        ("contextHandoffs", "context_handoffs", "updated_at, context_handoff_id"),
        ("checkpointScopes", "checkpoint_scopes", "created_at, scope_id"),
        ("checkpoints", "checkpoints", "captured_at, checkpoint_id"),
    ] {
        let sql = format!(
            "SELECT payload_json FROM orchestration_v2_projection_{table} WHERE thread_id=?1 ORDER BY {order}"
        );
        projection[field] = records(db, [id], &sql)?.into();
    }
    projection["contextTransfers"] = records(db, [id],
        "SELECT payload_json FROM orchestration_v2_projection_context_transfers
         WHERE target_thread_id=?1 OR source_thread_id=?1 ORDER BY updated_at,context_transfer_id")?.into();
    let mut snapshot =
        json!({"kind":"snapshot","snapshotSequence":sequence,"projection":projection});
    if bounded {
        let latest: Option<i64> = db.query_row(
            &format!("SELECT i.ordinal {LOCAL_ITEMS} ORDER BY i.ordinal DESC, i.turn_item_id DESC LIMIT 1"),
            [id], |row| row.get(0),
        ).optional()?;
        snapshot["latestLocalTurnOrdinal"] = json!(latest);
        snapshot["hasMoreHistory"] = cursor.is_some().into();
        snapshot["historyCursor"] = json!(cursor);
    }
    Ok(Some(snapshot))
}

// shortcut: include local conversation items until tool-body projection and inherited history are ported.
fn full_timeline(
    db: &Connection,
    id: &str,
    runs: &[Value],
) -> Result<(Vec<Value>, Vec<Value>, Vec<Value>)> {
    let items = records(
        db,
        [id],
        &format!("SELECT {ITEM_PAYLOAD} {LOCAL_ITEMS} ORDER BY i.ordinal, i.turn_item_id"),
    )?;
    let items = wire_items(items);
    let hidden_runs: BTreeSet<_> = runs
        .iter()
        .filter(|r| {
            matches!(r["status"].as_str(), Some("rolled_back" | "queued"))
                || (r["status"] == "cancelled" && r["startedAt"].is_null()
                    && r.get("restartContinuationOfRunId").is_none())
        })
        .filter_map(|r| r["id"].as_str())
        .collect();
    let visible_items: Vec<_> = items
        .iter()
        .filter(|item| {
            item["runId"]
                .as_str()
                .is_none_or(|run| !hidden_runs.contains(run))
        })
        .enumerate()
        .map(|(position, item)| projected_item(id, position, item))
        .collect();
    let messages = records(
        db,
        [id],
        &format!("{MESSAGES} ORDER BY created_at, message_id"),
    )?;
    Ok((items, visible_items, messages))
}

fn window_messages(
    db: &Connection,
    id: &str,
    items: &[Value],
    runs: &[Value],
) -> Result<Vec<Value>> {
    let mut ids: BTreeSet<_> = items
        .iter()
        .filter_map(|item| item["messageId"].as_str())
        .collect();
    for (index, run) in runs.iter().enumerate() {
        if index + 1 == runs.len()
            || matches!(
                run["status"].as_str(),
                Some("preparing" | "starting" | "running" | "waiting" | "queued")
            )
        {
            ids.extend(run["userMessageId"].as_str());
        }
    }
    records(
        db,
        rusqlite::params![id, serde_json::to_string(&ids)?],
        &format!(
            "{MESSAGES} AND (
            message_id IN (SELECT value FROM json_each(?2))
            OR CASE WHEN json_valid(payload_json) THEN
                json_type(payload_json,'$.workflowScript')='true'
                OR json_type(payload_json,'$.delegatedCompletion') IS NOT NULL
            END
        ) ORDER BY created_at, message_id"
        ),
    )
}

fn projected_item(id: &str, position: usize, item: &Value) -> Value {
    json!({"position":position,"visibility":"local", "sourceThreadId":id,
        "sourceItemId":item["id"],"item":item})
}

fn sequence(db: &Connection, id: &str) -> rusqlite::Result<i64> {
    db.query_row(
        "SELECT coalesce(max(sequence),0) FROM orchestration_events
         WHERE stream_id=?1 AND aggregate_kind='thread' AND application_event_version=2",
        [id],
        |row| row.get(0),
    )
}

fn records(db: &Connection, params: impl rusqlite::Params, sql: &str) -> Result<Vec<Value>> {
    let mut query = db.prepare_cached(sql)?;
    let rows = query.query_map(params, |row| row.get::<_, String>(0))?;
    rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
}
