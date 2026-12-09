use super::*;
use serde::Deserialize;

#[derive(serde::Deserialize)]
#[serde(tag = "type", deny_unknown_fields, rename_all_fields = "camelCase")]
enum Command<'a> {
    #[serde(rename = "run.interrupt")]
    Interrupt {
        command_id: &'a str,
        thread_id: &'a str,
        run_id: &'a str,
        #[serde(default)]
        hold_queue: bool,
        #[serde(rename = "reason")]
        _reason: Option<&'a str>,
    },
    #[serde(rename = "queue.resume")]
    Resume {
        command_id: &'a str,
        thread_id: &'a str,
    },
    #[serde(rename = "queued-run.start")]
    Start {
        command_id: &'a str,
        thread_id: &'a str,
        run_id: &'a str,
    },
    #[serde(rename = "queued-run.cancel")]
    Cancel {
        command_id: &'a str,
        thread_id: &'a str,
        run_id: &'a str,
    },
    #[serde(rename = "queued-run.reorder")]
    Reorder {
        command_id: &'a str,
        thread_id: &'a str,
        run_id: &'a str,
        #[serde(deserialize_with = "Deserialize::deserialize")]
        before_run_id: Option<&'a str>,
    },
}

pub(super) fn dispatch(dir: &Path, input: &Value, authorized: impl Fn() -> bool) -> Result<Value> {
    dispatch_command(dir, input, Command::deserialize(input)?, None, authorized)
}

pub(super) fn resume_after_rebase_abort(
    dir: &Path,
    input: &Value,
    command_id: &str,
    thread_id: &str,
    stopped_run: &str,
    authorized: impl Fn() -> bool,
) -> Result<Value> {
    dispatch_command(
        dir,
        input,
        Command::Resume { command_id, thread_id },
        Some(stopped_run),
        authorized,
    )
}

fn dispatch_command(
    dir: &Path,
    input: &Value,
    command: Command<'_>,
    stopped_rebase: Option<&str>,
    authorized: impl Fn() -> bool,
) -> Result<Value> {
    let (command_id, thread_id) = match command {
        Command::Interrupt {
            command_id,
            thread_id,
            ..
        }
        | Command::Resume {
            command_id,
            thread_id,
        }
        | Command::Start {
            command_id,
            thread_id,
            ..
        }
        | Command::Cancel {
            command_id,
            thread_id,
            ..
        }
        | Command::Reorder {
            command_id,
            thread_id,
            ..
        } => (command_id, thread_id),
    };
    if !valid_browser_id(command_id) || !valid_browser_id(thread_id) {
        return Err("Invalid command or thread identifier".into());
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
    let active: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_threads AS thread
         JOIN projection_projects AS project ON project.project_id=thread.project_id
         WHERE thread.thread_id=?1 AND thread.archived_at IS NULL AND thread.deleted_at IS NULL
           AND project.archived_at IS NULL AND project.deleted_at IS NULL)",
        [thread_id],
        |row| row.get(0),
    )?;
    if !active {
        return Err("Thread is not active".into());
    }

    let at = now();
    let hold = match command {
        Command::Interrupt {
            run_id, hold_queue, ..
        } => {
            let interruptible: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM native_provider_jobs AS job
                 JOIN orchestration_v2_projection_runs AS run ON run.run_id=job.run_id
                 WHERE job.run_id=?1 AND job.thread_id=?2 AND run.thread_id=?2
                   AND job.state IN ('queued','running') AND run.status IN ('preparing','running'))",
                params![run_id, thread_id], |row| row.get(0),
            )?;
            if !interruptible {
                return Err("Run is not interruptible in this thread".into());
            }
            // Running jobs keep their slot until the worker has reaped the provider process.
            tx.execute("UPDATE native_provider_jobs SET state='interrupted' WHERE run_id=?1 AND state='queued'", [run_id])?;
            tx.execute("DELETE FROM native_provider_rebase_waits WHERE run_id=?1", [run_id])?;
            projection::status(&tx, run_id, "interrupted", &at)?;
            hold_queue.then_some(true)
        }
        Command::Resume { .. } => {
            // Composer Resume can target the interrupted turn. Release its queue without replaying it.
            if let Some(run_id) = stopped_rebase {
                let stopped: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM native_provider_jobs
                     WHERE thread_id=?1 AND run_id=?2 AND state='interrupted' AND error=?3)",
                    params![thread_id, run_id, worker::REBASE_ABORT_NOTICE],
                    |row| row.get(0),
                )?;
                if !stopped {
                    return Err("Only the queue can be resumed after an aborted rebase.".into());
                }
            }
            Some(false)
        }
        Command::Start { run_id, .. } => {
            let can_start: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM native_provider_jobs AS job
                 JOIN orchestration_v2_projection_runs AS run ON run.run_id=job.run_id
                 WHERE job.run_id=?1 AND job.thread_id=?2 AND run.thread_id=?2
                   AND job.state='queued' AND run.status='queued'
                   AND NOT EXISTS(SELECT 1 FROM native_provider_rebase_waits
                       JOIN native_provider_jobs AS waiting USING(run_id)
                       WHERE waiting.thread_id=?2 AND waiting.state='queued')
                   AND NOT EXISTS(SELECT 1 FROM orchestration_v2_projection_runs
                       WHERE thread_id=?2 AND status IN ('preparing','starting','running','waiting')))",
                params![run_id, thread_id], |row| row.get(0),
            )?;
            if !can_start {
                return Err(
                    "A queued message can only be sent now while its thread is stopped and no rebase is pending".into(),
                );
            }
            Some(false)
        }
        Command::Cancel { run_id, .. } => {
            let changed = tx.execute(
                "UPDATE native_provider_jobs SET state='cancelled'
                 WHERE run_id=?1 AND thread_id=?2 AND state='queued'
                   AND EXISTS(SELECT 1 FROM orchestration_v2_projection_runs
                     WHERE run_id=?1 AND thread_id=?2 AND status='queued')",
                params![run_id, thread_id],
            )?;
            if changed != 1 {
                return Err("Run is not queued in this thread".into());
            }
            tx.execute("DELETE FROM native_provider_rebase_waits WHERE run_id=?1", [run_id])?;
            projection::status(&tx, run_id, "cancelled", &at)?;
            None
        }
        Command::Reorder {
            run_id,
            before_run_id,
            ..
        } => {
            reorder(&tx, thread_id, run_id, before_run_id, &at)?;
            None
        }
    };
    if let Some(hold) = hold {
        set_queue_held(&tx, thread_id, hold, &at)?;
    }
    if let Command::Start { run_id, .. } = command {
        projection::status(&tx, run_id, "preparing", &at)?;
    }
    commit(tx, thread_id, &key, input)
}

pub(super) fn active_codex(db: &Connection, tid: &str) -> Result<Option<(String, Value)>> {
    let active: Option<(String, String)> = db.query_row(
        "SELECT j.run_id, j.selection FROM native_provider_jobs j
         JOIN orchestration_v2_projection_runs r USING(run_id)
         JOIN orchestration_v2_projection_run_attempts a ON a.run_id=j.run_id AND a.status='running'
         WHERE j.thread_id=?1 AND j.state='running' AND r.status='running' AND a.provider='codex'
           AND ltrim(j.prompt) NOT LIKE '/%'
           AND NOT EXISTS(SELECT 1 FROM native_provider_restarts restart WHERE restart.run_id=j.run_id)
           AND EXISTS(SELECT 1 FROM orchestration_v2_projection_provider_turns t
                      WHERE t.run_attempt_id=a.attempt_id AND t.status='running')",
        [tid], |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?;
    active.map(|(rid, raw)| Ok((rid, serde_json::from_str(&raw)?))).transpose()
}

pub(super) fn enqueue_steer(tx: &Transaction, tid: &str, rid: &str, mid: &str, prompt: &str, at: &str) -> Result<()> {
    tx.execute("INSERT INTO native_provider_steers(message_id,run_id,prompt,after_ordinal)
        SELECT ?1,?2,?3,max(ordinal) FROM orchestration_v2_projection_runs WHERE thread_id=?4",
        params![mid, rid, prompt, tid])?;
    let raw: String = tx.query_row(
        "UPDATE orchestration_v2_projection_turn_items SET status='pending',
           payload_json=json_set(payload_json,'$.inputIntent','steer','$.status','pending','$.completedAt',NULL)
         WHERE turn_item_id=?1 RETURNING payload_json",
        [format!("item:{mid}")], |row| row.get(0),
    )?;
    projection::event(tx, tid, Some(rid), "turn-item.updated", &serde_json::from_str(&raw)?, at)
}

pub(super) fn steer_finished(tx: &Transaction, tid: &str, rid: &str, mid: &str, status: &str, at: &str) -> Result<()> {
    tx.execute("DELETE FROM native_provider_steers WHERE message_id=?1 AND run_id=?2", params![mid, rid])?;
    let raw: String = tx.query_row(
        "UPDATE orchestration_v2_projection_turn_items SET status=?2,updated_at=?3,
           payload_json=json_set(payload_json,'$.status',?2,'$.completedAt',?3,'$.updatedAt',?3)
         WHERE turn_item_id=?1 RETURNING payload_json",
        params![format!("item:{mid}"), status, at], |row| row.get(0),
    )?;
    projection::event(tx, tid, Some(rid), "turn-item.updated", &serde_json::from_str(&raw)?, at)
}

pub(super) fn cancel_steers(tx: &Transaction, tid: &str, rid: &str, at: &str) -> Result<Vec<String>> {
    let messages = tx.prepare(
        "SELECT s.message_id,json_extract(m.payload_json,'$.text') FROM native_provider_steers s
         JOIN orchestration_v2_projection_messages m USING(message_id) WHERE s.run_id=?1 ORDER BY s.rowid",
    )?.query_map([rid], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut undelivered = Vec::new();
    for (mid, text) in messages {
        steer_finished(tx, tid, rid, &mid, "cancelled", at)?;
        undelivered.push(text);
    }
    Ok(undelivered)
}

pub(super) fn recover_steers(tx: &Transaction, tid: &str, rid: &str, at: &str) -> Result<()> {
    let steers = tx.prepare(
        "SELECT message_id,prompt,after_ordinal FROM native_provider_steers
         WHERE run_id=?1 ORDER BY rowid",
    )?.query_map([rid], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, Option<i64>>(2)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if steers.is_empty() {
        return Ok(());
    }
    let (project, mode, selection, driver): (String, String, String, String) = tx.query_row(
        "SELECT j.project_id,j.mode,j.selection,r.provider FROM native_provider_jobs j
         JOIN orchestration_v2_projection_runs r USING(run_id) WHERE j.run_id=?1",
        [rid], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    let model = serde_json::from_str(&selection)?;
    for (mid, prompt, after) in steers {
        let followup = id();
        let queued = tx.prepare(
            "SELECT r.run_id,
                    ?2 IS NULL OR r.ordinal<=?2 OR coalesce(i.ordinal<steer.ordinal,0)
             FROM orchestration_v2_projection_runs r JOIN native_provider_jobs j USING(run_id)
             JOIN orchestration_v2_projection_turn_items steer ON steer.turn_item_id='item:'||?3
             LEFT JOIN orchestration_v2_projection_turn_items i
                 ON i.turn_item_id='item:'||json_extract(r.payload_json,'$.userMessageId')
             WHERE r.thread_id=?1 AND r.status='queued' AND j.state='queued'
             ORDER BY coalesce(json_extract(r.payload_json,'$.queuePosition'),r.ordinal),r.ordinal",
        )?.query_map(params![tid, after, mid], |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let position = queued.iter().rposition(|(_, before)| *before).map_or(0, |index| index + 1);
        let before = queued.get(position).map(|(run, _)| run.as_str());
        projection::create_run(tx, tid, &followup, &mid, &model, &driver, "queued", false, None, at)?;
        tx.execute("INSERT INTO native_provider_jobs(run_id,thread_id,project_id,selection,mode,prompt,state)
                    VALUES (?1,?2,?3,?4,?5,?6,'queued')",
            params![followup, tid, project, selection, mode, prompt])?;
        if before.is_some() || tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runs r
             JOIN native_provider_jobs j USING(run_id)
             WHERE r.thread_id=?1 AND j.state='queued' AND json_extract(r.payload_json,'$.queuePosition') IS NOT NULL)",
             [tid], |row| row.get::<_, bool>(0))?
        {
            reorder(tx, tid, &followup, before, at)?;
        }
        let node = format!("node:{followup}");
        let message: String = tx.query_row(
            "UPDATE orchestration_v2_projection_messages SET run_id=?2,node_id=?3,updated_at=?4,
               payload_json=json_set(payload_json,'$.runId',?2,'$.nodeId',?3,'$.updatedAt',?4)
             WHERE message_id=?1 RETURNING payload_json",
            params![mid, followup, node, at], |row| row.get(0),
        )?;
        projection::event(tx, tid, Some(&followup), "message.updated", &serde_json::from_str(&message)?, at)?;
        let item: String = tx.query_row(
            "UPDATE orchestration_v2_projection_turn_items SET run_id=?2,node_id=?3,status='completed',updated_at=?4,
               payload_json=json_set(payload_json,'$.runId',?2,'$.nodeId',?3,'$.status','completed',
                                     '$.inputIntent','queued_turn','$.completedAt',?4,'$.updatedAt',?4)
             WHERE turn_item_id=?1 RETURNING payload_json",
            params![format!("item:{mid}"), followup, node, at], |row| row.get(0),
        )?;
        projection::event(tx, tid, Some(&followup), "turn-item.updated", &serde_json::from_str(&item)?, at)?;
        tx.execute("DELETE FROM native_provider_steers WHERE message_id=?1", [&mid])?;
    }
    Ok(())
}

pub(super) fn set_queue_held(tx: &Transaction, thread_id: &str, hold: bool, at: &str) -> Result<()> {
    let updates = tx.prepare(
            "UPDATE orchestration_v2_projection_runs AS run
             SET payload_json=json_set(payload_json,'$.queueHeld',json(?2))
             WHERE thread_id=?1 AND status='queued'
               AND coalesce(json_extract(payload_json,'$.queueHeld'),0)<>?3
               AND EXISTS(SELECT 1 FROM native_provider_jobs AS job WHERE job.run_id=run.run_id AND job.state='queued')
             RETURNING run_id,payload_json",
        )?.query_map(params![thread_id, if hold { "true" } else { "false" }, hold], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
    for (run_id, payload) in updates {
        projection::event(
            tx,
            thread_id,
            Some(&run_id),
            "run.updated",
            &serde_json::from_str(&payload)?,
            at,
        )?;
    }
    Ok(())
}

pub(super) fn commit(tx: Transaction, thread_id: &str, key: &str, input: &Value) -> Result<Value> {
    let sequence: i64 = tx.query_row(
        "SELECT coalesce(max(sequence),0) FROM orchestration_events
         WHERE stream_id=?1 AND aggregate_kind='thread' AND application_event_version=2",
        [thread_id],
        |row| row.get(0),
    )?;
    let result = json!({"sequence":sequence});
    save_receipt(&tx, key, input, &result)?;
    tx.commit()?;
    super::worker::notify();
    Ok(result)
}

fn reorder(
    tx: &Transaction,
    thread_id: &str,
    run_id: &str,
    before_run_id: Option<&str>,
    at: &str,
) -> Result<()> {
    let mut runs = tx
        .prepare(
            "SELECT r.run_id,json_extract(r.payload_json,'$.queuePosition') AS position
         FROM orchestration_v2_projection_runs r JOIN native_provider_jobs j USING(run_id)
         WHERE r.thread_id=?1 AND j.thread_id=?1 AND r.status='queued' AND j.state='queued'
         ORDER BY coalesce(position,r.ordinal),r.ordinal",
        )?
        .query_map([thread_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let source = runs
        .iter()
        .position(|(id, _)| id == run_id)
        .ok_or("Run is not queued in this thread")?;
    let moving = runs.remove(source);
    let destination = match before_run_id {
        Some(before) => runs
            .iter()
            .position(|(id, _)| id == before)
            .ok_or("Queue target is not queued in this thread")?,
        None => runs.len(),
    };
    runs.insert(destination, moving);
    let mut update = tx.prepare(
        "UPDATE orchestration_v2_projection_runs SET payload_json=json_set(payload_json,'$.queuePosition',?2)
         WHERE run_id=?1 RETURNING payload_json",
    )?;
    for (index, (id, previous)) in runs.into_iter().enumerate() {
        let position = index as i64 + 1;
        if previous != Some(position) {
            let payload: String = update.query_row(params![id, position], |row| row.get(0))?;
            projection::event(
                tx,
                thread_id,
                Some(&id),
                "run.updated",
                &serde_json::from_str(&payload)?,
                at,
            )?;
        }
    }
    Ok(())
}
