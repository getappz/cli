use rusqlite::{Connection, OptionalExtension, params};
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
pub(super) fn prune(db: &mut Connection) -> Result<usize> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let head: i64 = tx.query_row(
        "SELECT coalesce(max(sequence),0) FROM orchestration_events",
        [],
        |r| r.get(0),
    )?;
    let mark:Option<(i64,bool)>=tx.query_row("SELECT last_sequence,coalesce(julianday('now')-julianday(updated_at)>=1,0) FROM orchestration_v2_projection_metadata WHERE projection_name='event-log-prune-mark'",[],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    let read = |name: &str| {
        tx.query_row("SELECT last_sequence FROM orchestration_v2_projection_metadata WHERE projection_name=?1",[name],|r|r.get::<_,i64>(0)).optional()
    };
    let mut deleted = 0;
    if let Some((mark, true)) = mark {
        let old = read("event-log-pruned-through")?.unwrap_or(0);
        let through = mark.min(read("thread-projections")?.unwrap_or(0)).max(old);
        if through > old {
            tx.execute(META, params!["event-log-pruned-through", through])?;
        }
        // Doctor holds the exclusive server and SQLite locks for this entire pass.
        // Preserve pending import events for preview visibility and idempotent resume.
        // Materialize stream heads and prompt anchors before removing older rows.
        deleted+=tx.execute("WITH heads(seq) AS MATERIALIZED (SELECT max(sequence) FROM orchestration_events GROUP BY aggregate_kind,stream_id),
          anchors(seq) AS MATERIALIZED (SELECT json_extract(payload_json,'$.promptSequence') FROM orchestration_events WHERE (sequence>?1 OR sequence IN(SELECT seq FROM heads)) AND event_type IN('subagent.updated','turn-item.updated') AND json_type(payload_json,'$.promptSequence')='integer')
          DELETE FROM orchestration_events WHERE sequence>0 AND sequence<=?1 AND application_event_version<>1 AND event_type<>'thread.created' AND NOT(event_type='run.updated' AND json_extract(payload_json,'$.status') IS 'running') AND sequence NOT IN(SELECT seq FROM heads) AND sequence NOT IN(SELECT seq FROM anchors)
          AND NOT (aggregate_kind='thread' AND event_id GLOB 'migration:v1:*' AND EXISTS(
            SELECT 1 FROM orchestration_v2_legacy_imports i
            WHERE i.thread_id=orchestration_events.stream_id AND i.transcript_imported_at IS NULL
          ))",[through])?;
    }
    if mark.is_none_or(|(_, due)| due) {
        tx.execute(META, params!["event-log-prune-mark", head])?;
    }
    purge_deleted(&tx)?;
    deleted+=tx.execute("DELETE FROM orchestration_events WHERE application_event_version=1 AND sequence<=?1 AND aggregate_kind='thread' AND stream_id IN(SELECT thread_id FROM orchestration_v2_legacy_imports WHERE transcript_imported_at IS NOT NULL)",[head])?;
    let upper: i64 = tx.query_row(
        "SELECT coalesce(max(rowid),0) FROM orchestration_command_receipts",
        [],
        |r| r.get(0),
    )?;
    let prior = read("legacy-receipts-through")?;
    let bound = upper.min(prior.unwrap_or(upper));
    tx.execute("DELETE FROM orchestration_command_receipts WHERE rowid<=?1 AND command_type='legacy' AND aggregate_kind='thread' AND aggregate_id IN(SELECT thread_id FROM orchestration_v2_legacy_imports WHERE transcript_imported_at IS NOT NULL)",[bound])?;
    let left:i64=tx.query_row("SELECT coalesce(max(rowid),0) FROM orchestration_command_receipts WHERE rowid<=?1 AND command_type='legacy' AND aggregate_kind='thread'",[bound],|r|r.get(0))?;
    if prior != Some(left) {
        tx.execute(META, params!["legacy-receipts-through", left])?;
    }
    tx.commit()?;
    Ok(deleted)
}
pub(super) fn rebuild(db: &mut Connection) -> Result<()> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    crate::migrations::rebuild_message_search(&tx)?;
    tx.commit()
}
