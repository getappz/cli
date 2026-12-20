use rusqlite::{Connection, OptionalExtension, Transaction, params};
use std::collections::HashSet;
type Result<T> = rusqlite::Result<T>;
const META: &str = "INSERT INTO orchestration_v2_projection_metadata(projection_name,schema_version,last_sequence,updated_at) VALUES(?1,2,?2,strftime('%Y-%m-%dT%H:%M:%fZ','now')) ON CONFLICT(projection_name) DO UPDATE SET last_sequence=excluded.last_sequence,updated_at=excluded.updated_at";
const CONTENT: &[&str] = &[
    "orchestration_v2_turn_item_positions",
    "orchestration_v2_projection_turn_items",
    "orchestration_v2_projection_messages",
    "orchestration_v2_projection_nodes",
    "orchestration_v2_projection_runs",
    "orchestration_v2_projection_subagents",
    "orchestration_v2_projection_context_handoffs",
    "orchestration_v2_projection_runtime_requests",
    "orchestration_v2_projection_plans",
    "mcp_app_model_context",
    "projection_thread_messages",
];

/// Node's content purge for deleted threads. The server runs no effect worker: it does a deleted
/// thread's other effects as it deletes it, so their rows must not hold the content back.
pub(crate) fn purge(db: &mut Connection) -> Result<()> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    purge_deleted(&tx)?;
    tx.commit()
}

/// Node's `attachment.cleanup` for deleted threads. A row is settled only once its files are
/// gone; one that cannot remove them keeps its thread's content for a later pass.
fn remove_attachments(db: &Connection) -> Result<()> {
    let Some(dir) = db
        .path()
        .and_then(|path| std::path::Path::new(path).parent())
    else {
        return Ok(());
    };
    // `skipReferenced` rows are Node's queued edits, whose files a live fork may still show.
    let rows = db
        .prepare(
            "SELECT rowid,payload_json FROM orchestration_v2_effect_outbox
             WHERE status='pending' AND effect_type='attachment.cleanup'
               AND json_extract(payload_json,'$.skipReferenced') IS NOT 1
               AND thread_id IN(SELECT thread_id FROM orchestration_v2_projection_threads
                 WHERE deleted_at IS NOT NULL)",
        )?
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
        .collect::<Result<Vec<_>>>()?;
    for (row, payload) in rows {
        let payload: serde_json::Value = serde_json::from_str(&payload).unwrap_or_default();
        let Some(ids) = payload["attachmentIds"].as_array() else {
            continue;
        };
        let mut removed = true;
        for id in ids.iter().filter_map(|id| id.as_str()) {
            if let Err(error) = crate::serve::attachments::delete_stored(dir, id) {
                eprintln!("Could not remove attachment {id}: {error}");
                removed = false;
            }
        }
        if removed {
            db.execute(
                "UPDATE orchestration_v2_effect_outbox SET status='succeeded' WHERE rowid=?1",
                [row],
            )?;
        }
    }
    Ok(())
}

fn purge_deleted(db: &Connection) -> Result<()> {
    remove_attachments(db)?;
    db.execute(
        "UPDATE orchestration_v2_effect_outbox SET status='succeeded'
         WHERE status='pending' AND effect_type IN('provider-session.detach','scheduled-tasks.cleanup',
             'terminal.cleanup','preview.cleanup')
           AND thread_id IN(SELECT thread_id FROM orchestration_v2_projection_threads
             WHERE deleted_at IS NOT NULL)",
        [],
    )?;
    db.execute(
        "UPDATE orchestration_v2_effect_outbox SET status='succeeded'
         WHERE status='pending' AND effect_type='attachment.cleanup'
           AND json_extract(payload_json,'$.skipReferenced') IS 1
           AND thread_id IN(SELECT thread_id FROM orchestration_v2_projection_threads
             WHERE deleted_at IS NOT NULL)",
        [],
    )?;
    // A live run fork inherits history recursively. Pending merge-backs, delegates
    // and outstanding effects still need their source even when it was deleted.
    let predicate = CONTENT
        .iter()
        .map(|t| format!("EXISTS(SELECT 1 FROM {t} WHERE thread_id=t.thread_id)"))
        .collect::<Vec<_>>()
        .join(" OR ");
    let sql=format!("WITH RECURSIVE shown(id) AS (
         SELECT thread_id FROM orchestration_v2_projection_threads WHERE deleted_at IS NULL
         UNION SELECT x.source_thread_id FROM orchestration_v2_projection_context_transfers x JOIN orchestration_v2_projection_threads t ON t.thread_id=x.target_thread_id WHERE x.type='merge_back' AND x.status='pending' AND t.deleted_at IS NULL
         UNION SELECT json_extract(t.payload_json,'$.forkedFrom.threadId') FROM shown JOIN orchestration_v2_projection_threads t ON t.thread_id=shown.id WHERE json_extract(t.payload_json,'$.forkedFrom.type')='run')
      SELECT t.thread_id FROM orchestration_v2_projection_threads t WHERE t.deleted_at IS NOT NULL AND t.thread_id NOT IN(SELECT id FROM shown WHERE id IS NOT NULL)
      AND NOT EXISTS(SELECT 1 FROM orchestration_v2_effect_outbox e WHERE e.thread_id=t.thread_id AND e.status IN('pending','running') AND e.effect_type NOT IN('thread-content.purge','thread-title.generate'))
      AND NOT EXISTS(SELECT 1 FROM orchestration_v2_projection_subagents a JOIN orchestration_v2_projection_threads p ON p.thread_id=a.thread_id WHERE a.child_thread_id=t.thread_id AND a.status IN('idle','pending','running','waiting') AND p.deleted_at IS NULL)
      AND (t.title<>'Deleted thread' OR json_type(t.payload_json,'$.guestShare') IS NOT NULL OR {predicate} OR EXISTS(SELECT 1 FROM orchestration_events e WHERE e.application_event_version=2 AND e.aggregate_kind='thread' AND e.stream_id=t.thread_id AND ((e.event_type IN('thread.created','thread.deleted') AND json_extract(e.payload_json,'$.title') IS NOT 'Deleted thread') OR (e.event_type NOT IN('thread.created','thread.deleted') AND NOT (e.event_type='run.updated' AND json_extract(e.payload_json,'$.status')='running'))))
      OR EXISTS(SELECT 1 FROM orchestration_v2_effect_outbox e WHERE e.thread_id=t.thread_id AND e.effect_type<>'thread-content.purge' AND (e.status IN('succeeded','cancelled') OR (e.status='failed' AND e.last_error IS NOT NULL))))");
    let ids = db
        .prepare(&sql)?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>>>()?;
    for id in ids {
        db.execute("UPDATE orchestration_events SET payload_json=json_remove(json_set(payload_json,'$.title','Deleted thread'),'$.guestShare') WHERE application_event_version=2 AND aggregate_kind='thread' AND stream_id=?1 AND event_type IN('thread.created','thread.deleted')",[&id])?;
        let head_sql = "SELECT MAX(sequence) FROM orchestration_events WHERE application_event_version=2 AND aggregate_kind='thread' AND stream_id=?1";
        let eligible = "event_type NOT IN('thread.created','thread.deleted') AND NOT (event_type='run.updated' AND json_extract(payload_json,'$.status')='running')";
        db.execute(&format!("UPDATE orchestration_events SET event_type='thread.deleted', metadata_json='{{}}',payload_json=(SELECT json_remove(json_set(payload_json,'$.title','Deleted thread'),'$.guestShare') FROM orchestration_v2_projection_threads WHERE thread_id=?1) WHERE sequence=({head_sql}) AND {eligible}"),[&id])?;
        for table in CONTENT {
            db.execute(&format!("DELETE FROM {table} WHERE thread_id=?1"), [&id])?;
        }
        db.execute(&format!("DELETE FROM orchestration_events WHERE application_event_version=2 AND aggregate_kind='thread' AND stream_id=?1 AND {eligible} AND sequence<({head_sql})"),[&id])?;
        for sql in [
            "UPDATE orchestration_v2_effect_outbox SET status='succeeded' WHERE thread_id=?1 AND effect_type='thread-content.purge' AND status='pending'",
            "DELETE FROM orchestration_v2_effect_outbox WHERE thread_id=?1 AND status IN('succeeded','cancelled')",
            "UPDATE orchestration_v2_effect_outbox SET payload_json=CASE WHEN json_type(payload_json,'$.title')='text' THEN json_set(payload_json,'$.title','Deleted thread') ELSE json_remove(payload_json,'$.feedback','$.answers') END,last_error=NULL WHERE thread_id=?1 AND status='failed'",
            "UPDATE orchestration_v2_legacy_imports SET transcript_imported_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE thread_id=?1 AND transcript_imported_at IS NULL",
            "UPDATE projection_threads SET title='Deleted thread' WHERE thread_id=?1",
            "UPDATE orchestration_v2_projection_threads SET title='Deleted thread',payload_json=json_remove(json_set(payload_json,'$.title','Deleted thread'),'$.guestShare') WHERE thread_id=?1 AND deleted_at IS NOT NULL",
        ] {
            db.execute(sql, [&id])?;
        }
    }
    Ok(())
}
/// Rows a page reads, and so the most one delete holds the writer for.
const PAGE: usize = 50;
/// Sequences scanned per step while collecting prompt anchors.
const SCAN: i64 = 1000;
const ANCHOR: &str = "event_type IN('subagent.updated','turn-item.updated') AND json_type(payload_json,'$.promptSequence')='integer'";

fn watermark(db: &Connection, name: &str) -> Result<Option<(i64, bool)>> {
    db.query_row(
        "SELECT last_sequence,coalesce(julianday('now')-julianday(updated_at)>=1,0) FROM orchestration_v2_projection_metadata WHERE projection_name=?1",
        [name],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
}

/// Node's `pruneEventStore`, for `doctor` and the running server. A pass prunes through the mark
/// an earlier pass left once that mark is a day old. `rest` runs between pages with no
/// transaction open; returning false ends the pass, and a later one repeats it.
pub(crate) fn prune(db: &mut Connection, rest: &mut dyn FnMut() -> bool) -> Result<usize> {
    let count = |db: &Connection, sql: &str| db.query_row(sql, [], |r| r.get::<_, i64>(0));
    let head = count(
        db,
        "SELECT coalesce(max(sequence),0) FROM orchestration_events",
    )?;
    let receipts = count(
        db,
        "SELECT coalesce(max(rowid),0) FROM orchestration_command_receipts",
    )?;
    let mark = watermark(db, "event-log-prune-mark")?;
    let mut deleted = 0;
    if let Some((mark, true)) = mark {
        let old = watermark(db, "event-log-pruned-through")?.map_or(0, |row| row.0);
        // Node also caps this at its `thread-projections` watermark. Rust only moves that one when
        // a thread is deleted, and needs no cap: it projects each event as it appends it.
        let through = mark.min(head).max(old);
        // Published first, so a resuming client takes a snapshot and never a partial replay.
        if through > old {
            db.execute(META, params!["event-log-pruned-through", through])?;
        }
        if !prune_superseded(db, through, head, rest, &mut deleted)? {
            return Ok(deleted);
        }
    }
    if mark.is_none_or(|(_, due)| due) {
        db.execute(META, params!["event-log-prune-mark", head])?;
    }
    // Before the legacy rows, which a purge releases.
    purge(db)?;
    // Imported legacy threads are served from v2 rows; their v1 rows have no reader.
    let imported = "SELECT thread_id FROM orchestration_v2_legacy_imports WHERE transcript_imported_at IS NOT NULL";
    let events = format!(
        "SELECT sequence,coalesce(aggregate_kind='thread' AND stream_id IN({imported}),0) FROM orchestration_events
         WHERE application_event_version=1 AND sequence>?1 AND sequence<=?2 ORDER BY sequence LIMIT ?3"
    );
    let finished = pages(db, &events, head, rest, |db, keys| {
        deleted += delete(
            immediate(db)?,
            "DELETE FROM orchestration_events WHERE sequence=?1",
            &keys,
        )?;
        Ok(())
    })?;
    if !finished {
        return Ok(deleted);
    }
    let prior = watermark(db, "legacy-receipts-through")?.map(|row| row.0);
    let bound = receipts.min(prior.unwrap_or(receipts));
    let legacy = format!(
        "SELECT rowid,coalesce(command_type='legacy' AND aggregate_kind='thread' AND aggregate_id IN({imported}),0)
         FROM orchestration_command_receipts WHERE rowid>?1 AND rowid<=?2 ORDER BY rowid LIMIT ?3"
    );
    let finished = pages(db, &legacy, bound, rest, |db, keys| {
        delete(
            immediate(db)?,
            "DELETE FROM orchestration_command_receipts WHERE rowid=?1",
            &keys,
        )?;
        Ok(())
    })?;
    if !finished {
        return Ok(deleted);
    }
    let left: i64 = db.query_row(
        "SELECT coalesce(max(rowid),0) FROM orchestration_command_receipts WHERE rowid<=?1 AND command_type='legacy' AND aggregate_kind='thread'",
        [bound],
        |r| r.get(0),
    )?;
    if prior != Some(left) {
        db.execute(META, params!["legacy-receipts-through", left])?;
    }
    Ok(deleted)
}

/// Walks `sql`'s (key, prunable) rows up to `through` and hands each page's prunable keys on.
fn pages(
    db: &mut Connection,
    sql: &str,
    through: i64,
    rest: &mut dyn FnMut() -> bool,
    mut apply: impl FnMut(&mut Connection, Vec<i64>) -> Result<()>,
) -> Result<bool> {
    let mut cursor = 0;
    loop {
        let rows = db
            .prepare_cached(sql)?
            .query_map(params![cursor, through, PAGE as i64], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, bool>(1)?))
            })?
            .collect::<Result<Vec<_>>>()?;
        let Some(&(last, _)) = rows.last() else {
            return Ok(true);
        };
        let keys: Vec<_> = rows.iter().filter(|row| row.1).map(|row| row.0).collect();
        if !keys.is_empty() {
            apply(db, keys)?;
        }
        if !rest() {
            return Ok(false);
        }
        if rows.len() < PAGE {
            return Ok(true);
        }
        cursor = last;
    }
}

fn immediate(db: &mut Connection) -> Result<Transaction<'_>> {
    db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
}

/// Deletes each key's row and commits.
fn delete(tx: Transaction<'_>, sql: &str, keys: &[i64]) -> Result<usize> {
    let mut deleted = 0;
    for key in keys {
        deleted += tx.prepare_cached(sql)?.execute([key])?;
    }
    tx.commit()?;
    Ok(deleted)
}

/// Adds the prompt anchors `sql` selects.
fn anchors(db: &Connection, sql: &str, range: &[i64], into: &mut HashSet<i64>) -> Result<()> {
    let mut statement = db.prepare_cached(sql)?;
    for anchor in statement.query_map(rusqlite::params_from_iter(range), |r| r.get::<_, i64>(0))? {
        into.insert(anchor?);
    }
    Ok(())
}

/// Removes events a newer one of their stream replaced, keeping the prompts later rows borrow.
fn prune_superseded(
    db: &mut Connection,
    through: i64,
    head: i64,
    rest: &mut dyn FnMut() -> bool,
    deleted: &mut usize,
) -> Result<bool> {
    let between = format!(
        "SELECT json_extract(payload_json,'$.promptSequence') FROM orchestration_events WHERE sequence>?1 AND sequence<=?2 AND {ANCHOR}"
    );
    let mut referenced = HashSet::new();
    let mut scanned = through;
    while scanned < head {
        let end = (scanned + SCAN).min(head);
        anchors(db, &between, &[scanned, end], &mut referenced)?;
        scanned = end;
        if !rest() {
            return Ok(false);
        }
    }
    // Stream heads at or below the boundary stay, so the prompts they borrow stay too.
    let heads = format!(
        "SELECT json_extract(payload_json,'$.promptSequence') FROM orchestration_events
         WHERE sequence IN(SELECT max(sequence) FROM orchestration_events GROUP BY aggregate_kind,stream_id)
           AND sequence<=?1 AND {ANCHOR}"
    );
    anchors(db, &heads, &[through], &mut referenced)?;
    // Kept besides the newest of each stream: legacy rows, thread creations (the importer reads
    // them), running runs (usage history), and an unfinished import's rows.
    let superseded = "SELECT e.sequence,e.application_event_version<>1
           AND e.event_type<>'thread.created'
           AND NOT(e.event_type='run.updated' AND json_extract(e.payload_json,'$.status') IS 'running')
           AND e.sequence<>(SELECT max(n.sequence) FROM orchestration_events n
             WHERE n.aggregate_kind=e.aggregate_kind AND n.stream_id=e.stream_id)
           AND NOT(e.aggregate_kind='thread' AND e.event_id GLOB 'migration:v1:*' AND EXISTS(
             SELECT 1 FROM orchestration_v2_legacy_imports i
             WHERE i.thread_id=e.stream_id AND i.transcript_imported_at IS NULL))
         FROM orchestration_events e WHERE e.sequence>?1 AND e.sequence<=?2 ORDER BY e.sequence LIMIT ?3";
    let appended = format!(
        "SELECT json_extract(payload_json,'$.promptSequence') FROM orchestration_events WHERE sequence>?1 AND {ANCHOR}"
    );
    let mut seen = head;
    pages(db, superseded, through, rest, |db, mut keys| {
        let tx = immediate(db)?;
        // Rows appended since the scan may borrow a prompt from one of these. Read them while
        // holding the writer, so none can arrive before the delete.
        let newest: i64 = tx.query_row(
            "SELECT coalesce(max(sequence),0) FROM orchestration_events",
            [],
            |r| r.get(0),
        )?;
        if newest > seen {
            anchors(&tx, &appended, &[seen], &mut referenced)?;
            seen = newest;
        }
        keys.retain(|key| !referenced.contains(key));
        *deleted += delete(
            tx,
            "DELETE FROM orchestration_events WHERE sequence=?1",
            &keys,
        )?;
        Ok(())
    })
}

pub(super) fn rebuild(db: &mut Connection) -> Result<()> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    crate::migrations::rebuild_message_search(&tx)?;
    tx.commit()
}
