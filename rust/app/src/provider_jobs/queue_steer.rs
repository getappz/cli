use super::*;
use serde::Deserialize;

pub(super) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS native_queued_steers(
        queued_run_id TEXT PRIMARY KEY, target_run_id TEXT NOT NULL, prompt TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS native_queued_steers_target ON native_queued_steers(target_run_id);";

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Promote<'a> {
    #[serde(rename = "type")]
    _kind: &'a str,
    command_id: &'a str,
    thread_id: &'a str,
    queued_run_id: &'a str,
    target_run_id: &'a str,
}

pub(super) fn dispatch(dir: &Path, input: &Value, authorized: impl Fn() -> bool) -> Result<Value> {
    let command = Promote::deserialize(input)?;
    let Promote { command_id, thread_id, queued_run_id, target_run_id, .. } = command;
    if [command_id, thread_id, queued_run_id, target_run_id].into_iter().any(|id| !valid_browser_id(id)) {
        return Err("Invalid command, thread or run identifier".into());
    }
    let mut db = open(dir)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !authorized() {
        return Err("Missing orchestration permission".into());
    }
    let key = serde_json::to_string(&("browser.dispatch", command_id))?;
    if let Some(result) = request_receipt(&tx, &key, input)? {
        return Ok(result);
    }
    // shortcut: plain Codex app-server steering only, until other adapters and rich input share the live worker contract.
    let changed = tx.execute(
        "INSERT INTO native_queued_steers(queued_run_id,target_run_id,prompt)
         SELECT q.run_id,j.run_id,q.prompt
         FROM native_provider_jobs q
         JOIN orchestration_v2_projection_runs queued ON queued.run_id=q.run_id AND queued.thread_id=q.thread_id
         JOIN orchestration_v2_projection_messages m
           ON m.message_id=json_extract(queued.payload_json,'$.userMessageId') AND m.run_id=q.run_id
         JOIN orchestration_v2_projection_threads t ON t.thread_id=q.thread_id
         JOIN projection_projects p ON p.project_id=t.project_id
         JOIN native_provider_jobs j ON j.run_id=?3 AND j.thread_id=q.thread_id
         JOIN orchestration_v2_projection_runs active ON active.run_id=j.run_id AND active.thread_id=q.thread_id
         JOIN orchestration_v2_projection_provider_turns native
           ON native.run_attempt_id=json_extract(active.payload_json,'$.activeAttemptId')
         JOIN orchestration_v2_projection_run_attempts a ON a.attempt_id=native.run_attempt_id
         WHERE q.run_id=?1 AND q.thread_id=?2 AND q.state='queued' AND queued.status='queued'
           AND j.state='running' AND active.status='running' AND native.status='running' AND a.provider='codex'
           AND t.archived_at IS NULL AND t.deleted_at IS NULL AND p.archived_at IS NULL AND p.deleted_at IS NULL
           AND q.selection=j.selection AND ltrim(q.prompt) NOT LIKE '/%' AND ltrim(j.prompt) NOT LIKE '/%'
           AND json_extract(m.payload_json,'$.delegatedCompletion') IS NULL
           AND json_extract(m.payload_json,'$.notification') IS NULL
           AND json_extract(m.payload_json,'$.context') IS NULL
           AND coalesce(json_array_length(m.payload_json,'$.attachments'),0)=0
           AND json_extract(queued.payload_json,'$.outputSchema') IS NULL
           AND NOT EXISTS(SELECT 1 FROM native_provider_fresh_sessions f WHERE f.run_id=q.run_id)
           AND NOT EXISTS(SELECT 1 FROM native_provider_design d WHERE d.run_id IN (q.run_id,j.run_id))
           AND NOT EXISTS(SELECT 1 FROM native_provider_rebase_waits w WHERE w.run_id=q.run_id)
           AND json_extract(queued.payload_json,'$.freshContext') IS NOT 1
           AND NOT EXISTS(SELECT 1 FROM native_provider_restarts s WHERE s.run_id=j.run_id)
         ON CONFLICT(queued_run_id) DO NOTHING",
        params![queued_run_id, thread_id, target_run_id],
    )?;
    if changed != 1 {
        return Err("This queued message cannot steer the specified active turn.".into());
    }
    control::commit(tx, thread_id, &key, input)
}

pub(super) fn next(db: &Connection, rid: &str) -> Result<Option<(String, String)>> {
    Ok(db.query_row(
        "SELECT s.queued_run_id,s.prompt FROM native_queued_steers s
         JOIN orchestration_v2_projection_runs target ON target.run_id=s.target_run_id
         WHERE s.target_run_id=? AND target.status='running' ORDER BY s.rowid LIMIT 1",
        [rid], |row| Ok((row.get(0)?,row.get(1)?)),
    ).optional()?)
}

pub(super) fn finish(db: &Connection, tid: &str, rid: &str, queued: &str, accepted: bool) -> Result<()> {
    let tx = Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
    let changed = tx.execute(
        "DELETE FROM native_queued_steers WHERE queued_run_id=?1 AND target_run_id=?2",
        params![queued, rid],
    )?;
    if changed == 1 && accepted {
        let at = now();
        let (mid, node, provider_thread, provider_turn): (String, String, String, String) = tx.query_row(
            "SELECT json_extract(q.payload_json,'$.userMessageId'),
                    t.node_id,t.provider_thread_id,t.provider_turn_id
             FROM orchestration_v2_projection_runs q
             JOIN orchestration_v2_projection_runs r ON r.run_id=?2 AND r.thread_id=q.thread_id
             JOIN orchestration_v2_projection_provider_turns t
               ON t.run_attempt_id=json_extract(r.payload_json,'$.activeAttemptId')
             WHERE q.run_id=?1",
            params![queued, rid], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?)),
        )?;
        tx.execute("UPDATE native_provider_jobs SET state='cancelled' WHERE run_id=? AND state='queued'", [queued])?;
        projection::status(&tx, queued, "cancelled", &at)?;
        let raw: String = tx.query_row(
            "UPDATE orchestration_v2_projection_messages SET run_id=?2,node_id=?3,updated_at=?4,
                 payload_json=json_set(payload_json,'$.runId',?2,'$.nodeId',?3,'$.updatedAt',?4)
             WHERE message_id=?1 RETURNING payload_json",
            params![mid, rid, node, at], |row| row.get(0),
        )?;
        projection::event(&tx, tid, Some(rid), "message.updated", &serde_json::from_str(&raw)?, &at)?;
        let ordinal: i64 = tx.query_row(
            "SELECT coalesce(max(ordinal),0)+1 FROM orchestration_v2_projection_turn_items WHERE thread_id=?",
            [tid], |row| row.get(0),
        )?;
        let raw: String = tx.query_row(
            "UPDATE orchestration_v2_projection_turn_items SET run_id=?2,node_id=?3,updated_at=?4,ordinal=?7,
                 payload_json=json_set(payload_json,'$.runId',?2,'$.nodeId',?3,'$.updatedAt',?4,
                     '$.completedAt',?4,'$.providerThreadId',?5,'$.providerTurnId',?6,
                     '$.ordinal',?7,'$.inputIntent','promoted_queued_to_steer')
             WHERE turn_item_id=?1 RETURNING payload_json",
            params![format!("item:{mid}"), rid, node, at, provider_thread, provider_turn, ordinal],
            |row| row.get(0),
        )?;
        projection::event(&tx, tid, Some(rid), "turn-item.updated", &serde_json::from_str(&raw)?, &at)?;
    }
    tx.commit()?;
    if changed == 1 && accepted {
        publish_projection(tid);
    }
    Ok(())
}
