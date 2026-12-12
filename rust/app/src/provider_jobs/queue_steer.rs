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

const REFUSED: &str = "This queued message cannot steer the specified active turn.";

pub(super) fn dispatch(dir: &Path, input: &Value, authorized: impl Fn() -> bool) -> Result<Value> {
    let command = Promote::deserialize(input)?;
    let Promote {
        command_id,
        thread_id,
        queued_run_id,
        target_run_id,
        ..
    } = command;
    if [command_id, thread_id, queued_run_id, target_run_id]
        .into_iter()
        .any(|id| !valid_browser_id(id))
    {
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
    let (text, attachments, fresh, wants_result): (String, i64, bool, bool) = tx.query_row(
        "SELECT json_extract(m.payload_json,'$.text'),
                coalesce(json_array_length(m.payload_json,'$.attachments'),0),
                json_extract(queued.payload_json,'$.freshContext') IS 1
                  OR EXISTS(SELECT 1 FROM native_provider_fresh_sessions f WHERE f.run_id=q.run_id),
                json_extract(queued.payload_json,'$.outputSchema') IS NOT NULL
         FROM native_provider_jobs q
         JOIN orchestration_v2_projection_runs queued ON queued.run_id=q.run_id AND queued.thread_id=q.thread_id
         JOIN orchestration_v2_projection_messages m
           ON m.message_id=json_extract(queued.payload_json,'$.userMessageId') AND m.run_id=q.run_id
         JOIN orchestration_v2_projection_threads t ON t.thread_id=q.thread_id
         JOIN projection_projects p ON p.project_id=t.project_id
         WHERE q.run_id=?1 AND q.thread_id=?2 AND q.state='queued' AND queued.status='queued'
           AND t.archived_at IS NULL AND t.deleted_at IS NULL AND p.archived_at IS NULL AND p.deleted_at IS NULL
           AND json_extract(m.payload_json,'$.delegatedCompletion') IS NULL
           AND json_extract(m.payload_json,'$.notification') IS NULL",
        params![queued_run_id, thread_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    ).optional()?.ok_or(REFUSED)?;
    let target: Option<(bool, String, i64)> = tx.query_row(
        "SELECT j.state IN ('queued','running') AND r.status IN ('preparing','starting','running'),
                json_extract(m.payload_json,'$.text'),
                coalesce(json_array_length(m.payload_json,'$.attachments'),0)
         FROM native_provider_jobs j
         JOIN orchestration_v2_projection_runs r ON r.run_id=j.run_id AND r.thread_id=j.thread_id
         JOIN orchestration_v2_projection_messages m
           ON m.message_id=json_extract(r.payload_json,'$.userMessageId')
         WHERE j.run_id=?1 AND j.thread_id=?2",
        params![target_run_id, thread_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).optional()?;
    // A compacting turn takes no steering input, so promoting skips the compaction instead.
    if let Some((live, message, files)) = &target
        && *files == 0
        && message.trim().eq_ignore_ascii_case("/compact")
    {
        let at = now();
        run_next(&tx, thread_id, queued_run_id, &at)?;
        if *live {
            control::interrupt_run(&tx, thread_id, target_run_id, &at)?;
        }
        return control::commit(tx, thread_id, &key, input);
    }
    if fresh {
        return Err("A message that starts a fresh session can't steer the current turn.".into());
    }
    if wants_result {
        return Err("A message that asks for a result can't steer the current turn.".into());
    }
    // A command replaces the turn's task, so promoting one only moves it first.
    if attachments == 0 && text.trim_start().starts_with('/') {
        if !run_next(&tx, thread_id, queued_run_id, &now())? {
            return Err("Commands can't be sent into a running turn; it will run next.".into());
        }
        return control::commit(tx, thread_id, &key, input);
    }
    // shortcut: live steering is Codex app-server only; add other drivers with their live-input transport.
    // A turn that is not running yet, or is restarting, takes the message once it is.
    let parked: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM native_provider_restarts s WHERE s.run_id=j.run_id)
             OR NOT EXISTS(SELECT 1 FROM orchestration_v2_projection_provider_turns native
                 WHERE native.run_attempt_id=json_extract(active.payload_json,'$.activeAttemptId')
                   AND native.status='running')
         FROM native_provider_jobs q
         JOIN native_provider_jobs j ON j.run_id=?3 AND j.thread_id=q.thread_id
         JOIN orchestration_v2_projection_runs active ON active.run_id=j.run_id AND active.thread_id=q.thread_id
         WHERE q.run_id=?1 AND q.thread_id=?2 AND j.state IN ('queued','running')
           AND active.status IN ('preparing','starting','running') AND active.provider='codex'
           AND json_extract(q.selection,'$.instanceId')=json_extract(j.selection,'$.instanceId')
           AND ltrim(j.prompt) NOT LIKE '/%'
           AND NOT EXISTS(SELECT 1 FROM native_provider_design d WHERE d.run_id IN (q.run_id,j.run_id))
           AND NOT EXISTS(SELECT 1 FROM native_provider_rebase_waits w WHERE w.run_id=q.run_id)",
        params![queued_run_id, thread_id, target_run_id],
        |row| row.get(0),
    ).optional()?.ok_or(REFUSED)?;
    let changed = tx.execute(
        "INSERT INTO native_queued_steers(queued_run_id,target_run_id,prompt) VALUES (?1,?2,?3)
         ON CONFLICT(queued_run_id) DO UPDATE SET target_run_id=excluded.target_run_id
           WHERE native_queued_steers.target_run_id<>excluded.target_run_id",
        params![queued_run_id, target_run_id, text],
    )?;
    if changed != 1 {
        return Err(REFUSED.into());
    }
    if parked {
        let raw: String = tx.query_row(
            "UPDATE orchestration_v2_projection_runs
             SET payload_json=json_set(payload_json,'$.steerWhenReadyRunId',?2)
             WHERE run_id=?1 RETURNING payload_json",
            params![queued_run_id, target_run_id],
            |row| row.get(0),
        )?;
        projection::event(
            &tx,
            thread_id,
            Some(queued_run_id),
            "run.updated",
            &serde_json::from_str(&raw)?,
            &now(),
        )?;
    }
    control::commit(tx, thread_id, &key, input)
}

/// Takes a parked message back off its turn, leaving it an ordinary queued one.
pub(crate) fn unpark(dir: &Path, queued: &str) -> Result<()> {
    let mut db = open(dir)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some((tid, raw)): Option<(String, String)> = tx.query_row(
        "UPDATE orchestration_v2_projection_runs
         SET payload_json=json_remove(payload_json,'$.steerWhenReadyRunId')
         WHERE run_id=?1 AND status='queued' AND json_extract(payload_json,'$.steerWhenReadyRunId') IS NOT NULL
         RETURNING thread_id,payload_json",
        [queued], |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()? else {
        return Ok(());
    };
    if in_flight(&tx, queued)? {
        return Ok(());
    }
    tx.execute(
        "DELETE FROM native_queued_steers WHERE queued_run_id=?1",
        [queued],
    )?;
    projection::event(
        &tx,
        &tid,
        Some(queued),
        "run.updated",
        &serde_json::from_str(&raw)?,
        &now(),
    )?;
    tx.commit()?;
    super::worker::notify();
    Ok(())
}

/// Whether promoting only reorders the queue, so no words reach the running turn.
pub(crate) fn reorders_only(db: &Connection, queued: &str, target: &str) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runs r
         JOIN orchestration_v2_projection_messages m
           ON m.message_id=json_extract(r.payload_json,'$.userMessageId')
         WHERE coalesce(json_array_length(m.payload_json,'$.attachments'),0)=0
           AND (r.run_id=?1 AND ltrim(json_extract(m.payload_json,'$.text')) LIKE '/%'
             OR r.run_id=?2 AND lower(trim(json_extract(m.payload_json,'$.text')))='/compact'))",
        [queued, target],
        |row| row.get(0),
    )
}

/// Moves a queued run to the front. Returns false when it already was there.
fn run_next(tx: &Transaction, tid: &str, rid: &str, at: &str) -> Result<bool> {
    let first: String = tx.query_row(
        "SELECT r.run_id FROM orchestration_v2_projection_runs r JOIN native_provider_jobs j USING(run_id)
         WHERE r.thread_id=?1 AND r.status='queued' AND j.state='queued'
         ORDER BY coalesce(json_extract(r.payload_json,'$.queuePosition'),r.ordinal),r.ordinal LIMIT 1",
        [tid], |row| row.get(0),
    )?;
    tx.execute(
        "DELETE FROM native_queued_steers WHERE queued_run_id=?",
        [rid],
    )?;
    if first == rid {
        return Ok(false);
    }
    control::reorder(tx, tid, rid, Some(&first), at)?;
    Ok(true)
}

/// A message on its way into a running provider turn can no longer be changed. A parked one can.
pub(super) fn in_flight(db: &Connection, queued: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM native_queued_steers s
         JOIN orchestration_v2_projection_runs target ON target.run_id=s.target_run_id
         JOIN orchestration_v2_projection_provider_turns native
           ON native.run_attempt_id=json_extract(target.payload_json,'$.activeAttemptId')
         WHERE s.queued_run_id=?1 AND target.status='running' AND native.status='running'
           AND NOT EXISTS(SELECT 1 FROM native_provider_restarts r WHERE r.run_id=s.target_run_id))",
        [queued], |row| row.get(0),
    )?)
}

/// The next promoted message for a running turn, in queue order, as it reads now.
pub(super) fn next(db: &Connection, rid: &str) -> Result<Option<(String, String, String)>> {
    Ok(db.query_row(
        "SELECT s.queued_run_id,q.prompt,m.payload_json FROM native_queued_steers s
         JOIN native_provider_jobs q ON q.run_id=s.queued_run_id AND q.state='queued'
         JOIN orchestration_v2_projection_runs queued ON queued.run_id=q.run_id AND queued.status='queued'
         JOIN orchestration_v2_projection_messages m
           ON m.message_id=json_extract(queued.payload_json,'$.userMessageId')
         JOIN native_provider_jobs j ON j.run_id=s.target_run_id
         JOIN orchestration_v2_projection_runs target ON target.run_id=j.run_id AND target.status='running'
         JOIN orchestration_v2_projection_provider_turns native
           ON native.run_attempt_id=json_extract(target.payload_json,'$.activeAttemptId') AND native.status='running'
         WHERE s.target_run_id=?1 AND ltrim(q.prompt) NOT LIKE '/%'
           AND json_extract(q.selection,'$.instanceId')=json_extract(j.selection,'$.instanceId')
           AND NOT EXISTS(SELECT 1 FROM native_provider_restarts r WHERE r.run_id=j.run_id)
         ORDER BY coalesce(json_extract(queued.payload_json,'$.queuePosition'),queued.ordinal),queued.ordinal
         LIMIT 1",
        [rid], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).optional()?)
}

/// Runs inside the writer's transaction; the caller publishes the projection after it commits.
pub(super) fn finish(
    tx: &Transaction,
    tid: &str,
    rid: &str,
    queued: &str,
    accepted: bool,
) -> Result<()> {
    let changed = tx.execute(
        "DELETE FROM native_queued_steers WHERE queued_run_id=?1 AND target_run_id=?2",
        params![queued, rid],
    )?;
    if changed != 1 {
        return Ok(());
    }
    let at = now();
    if !accepted {
        // The message stays queued in its place, so it no longer waits on this turn.
        let raw: Option<String> = tx
            .query_row(
                "UPDATE orchestration_v2_projection_runs
             SET payload_json=json_remove(payload_json,'$.steerWhenReadyRunId')
             WHERE run_id=?1 AND json_extract(payload_json,'$.steerWhenReadyRunId') IS NOT NULL
             RETURNING payload_json",
                [queued],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(raw) = raw {
            projection::event(
                tx,
                tid,
                Some(queued),
                "run.updated",
                &serde_json::from_str(&raw)?,
                &at,
            )?;
        }
        return Ok(());
    }
    let (mid, node, provider_thread, provider_turn): (String, String, String, String) = tx
        .query_row(
            "SELECT json_extract(q.payload_json,'$.userMessageId'),
                t.node_id,t.provider_thread_id,t.provider_turn_id
         FROM orchestration_v2_projection_runs q
         JOIN orchestration_v2_projection_runs r ON r.run_id=?2 AND r.thread_id=q.thread_id
         JOIN orchestration_v2_projection_provider_turns t
           ON t.run_attempt_id=json_extract(r.payload_json,'$.activeAttemptId')
         WHERE q.run_id=?1",
            params![queued, rid],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
    // The sender's model pick reaches the thread; a scheduled delivery follows the thread's own.
    let picked: Option<String> = tx.query_row(
        "SELECT q.selection FROM native_provider_jobs q
         JOIN orchestration_v2_projection_threads t ON t.thread_id=q.thread_id
         JOIN projection_projects p ON p.project_id=t.project_id
         JOIN orchestration_v2_projection_messages m ON m.message_id=?2
         WHERE q.run_id=?1 AND json_extract(m.payload_json,'$.scheduledTaskId') IS NULL
           AND t.archived_at IS NULL AND t.deleted_at IS NULL AND p.archived_at IS NULL AND p.deleted_at IS NULL",
        params![queued, mid], |row| row.get(0),
    ).optional()?;
    if let Some(selection) = picked {
        projection::select_model(
            tx,
            tid,
            &serde_json::from_str(&selection)?,
            provider_run::Provider::Codex,
            &at,
        )?;
    }
    tx.execute(
        "UPDATE native_provider_jobs SET state='cancelled' WHERE run_id=? AND state='queued'",
        [queued],
    )?;
    projection::status(tx, queued, "cancelled", &at)?;
    let raw: String = tx.query_row(
        "UPDATE orchestration_v2_projection_messages SET run_id=?2,node_id=?3,updated_at=?4,
             payload_json=json_set(payload_json,'$.runId',?2,'$.nodeId',?3,'$.updatedAt',?4)
         WHERE message_id=?1 RETURNING payload_json",
        params![mid, rid, node, at],
        |row| row.get(0),
    )?;
    projection::event(
        tx,
        tid,
        Some(rid),
        "message.updated",
        &serde_json::from_str(&raw)?,
        &at,
    )?;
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
    projection::event(
        tx,
        tid,
        Some(rid),
        "turn-item.updated",
        &serde_json::from_str(&raw)?,
        &at,
    )
}
