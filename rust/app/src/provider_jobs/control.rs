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

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ForceStop<'a> {
    thread_id: &'a str,
    #[serde(default, deserialize_with = "deserialize_run_id")]
    run_id: Option<&'a str>,
}

fn deserialize_run_id<'a, 'de: 'a, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<&'a str>, D::Error> {
    <&str>::deserialize(deserializer).map(Some)
}

pub(super) const FORCE_STOP_REASON: &str = "Force stopped by user";

pub(crate) fn force_stop(
    dir: &Path,
    input: &Value,
    codex: &provider_run::CodexPool,
    authorized: impl Fn() -> bool,
) -> Result<Option<Value>> {
    let ForceStop { thread_id, run_id } = ForceStop::deserialize(input)?;
    if !valid_browser_id(thread_id) || run_id.is_some_and(|id| !valid_browser_id(id)) {
        return Err("Invalid thread or run identifier".into());
    }
    let mut db = open(dir)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !authorized() {
        return Err("Missing orchestration permission".into());
    }
    tx.query_row(
        "SELECT 1 FROM orchestration_v2_projection_threads WHERE thread_id=?1",
        [thread_id],
        |_| Ok(()),
    )?;
    let target: Option<(String, i64, bool, bool)> = tx
        .query_row(
            "SELECT r.run_id,r.ordinal,
                r.status IN ('preparing','starting','running','waiting'),
                EXISTS(SELECT 1 FROM orchestration_v2_projection_provider_turns AS turn
                       JOIN orchestration_v2_projection_run_attempts AS attempt
                         ON attempt.attempt_id=turn.run_attempt_id AND attempt.run_id=r.run_id
                       WHERE turn.thread_id=r.thread_id
                         AND turn.run_attempt_id=json_extract(r.payload_json,'$.activeAttemptId'))
         FROM orchestration_v2_projection_runs AS r
         WHERE r.thread_id=?1 AND r.status<>'queued'
         ORDER BY 3 DESC,r.ordinal DESC LIMIT 1",
            [thread_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    if run_id.is_some_and(|id| target.as_ref().is_none_or(|target| target.0 != id)) {
        return Ok(None);
    }
    let mut through = 0;
    if let Some((run_id, ordinal, active, has_turn)) = &target {
        through = *ordinal;
        let at = now();
        stop_native_job(&tx, thread_id, run_id, *active, Some(FORCE_STOP_REASON))?;
        if *active {
            projection::status(&tx, run_id, "interrupted", &at)?;
            provider_turn::end(&tx, run_id, "interrupted", &at, None)?;
        }
        if *active || *has_turn {
            settle_background(&tx, thread_id, through, &at)?;
        }
    }
    tx.commit()?;
    publish_projection(thread_id);
    worker::notify();

    // A process checked out by a different turn is outside this request's ownership.
    codex.release_thread(thread_id, through);
    let mut releasing = false;
    if let Some((run_id, ..)) = target {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut epoch = worker::settled_epoch();
        loop {
            let running = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM native_provider_jobs
                   WHERE run_id=?1 AND thread_id=?2 AND state='running' AND error=?3)",
                params![run_id, thread_id, FORCE_STOP_REASON],
                |row| row.get::<_, bool>(0),
            )?;
            if !running {
                // Handle a completed turn that returned its process while the write committed.
                codex.release_thread(thread_id, through);
                break;
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                releasing = true;
                break;
            }
            worker::wait_settled(&mut epoch, remaining);
        }
    }
    Ok(Some(json!({
        "outcome": if releasing { "releasing" } else { "released" },
        "sharedWithThreadIds": [],
    })))
}

fn stop_native_job(
    tx: &Transaction,
    thread_id: &str,
    run_id: &str,
    active: bool,
    force: Option<&str>,
) -> Result<()> {
    // Running jobs keep their slot until the worker has reaped the provider process.
    tx.execute(
        "UPDATE native_provider_jobs
         SET state=CASE WHEN state='queued' THEN 'interrupted' ELSE state END,
             error=coalesce(?3,error)
         WHERE run_id=?1 AND thread_id=?2
           AND ((state='queued' AND ?4) OR (state='running' AND ?3 IS NOT NULL))",
        params![run_id, thread_id, force, active],
    )?;
    if active {
        tx.execute(
            "DELETE FROM native_provider_rebase_waits WHERE run_id=?1",
            [run_id],
        )?;
    }
    Ok(())
}

fn settle_background(tx: &Transaction, thread_id: &str, through: i64, at: &str) -> Result<()> {
    let items = tx.prepare(
        "UPDATE orchestration_v2_projection_turn_items AS i
         SET status='interrupted',updated_at=?3,payload_json=json_set(payload_json,
             '$.status','interrupted','$.updatedAt',?3,'$.completedAt',?3)
         WHERE i.thread_id=?1 AND i.type IN ('command_execution','dynamic_tool','subagent')
           AND i.status IN ('pending','running','waiting')
           AND NOT (i.type='dynamic_tool' AND json_type(i.payload_json,'$.input.persistent') IS 'true')
           AND (i.run_id IS NULL OR EXISTS(SELECT 1 FROM orchestration_v2_projection_runs r
                  WHERE r.run_id=i.run_id AND r.thread_id=?1 AND r.ordinal<=?2 AND r.status NOT IN ('queued','rolled_back')))
           AND NOT EXISTS(SELECT 1 FROM orchestration_v2_projection_provider_threads p
                  WHERE p.provider_thread_id=i.provider_thread_id
                    AND (p.thread_id IS NOT ?1 OR p.last_run_ordinal>?2))
         RETURNING run_id,payload_json",
    )?.query_map(params![thread_id, through, at], |row| {
        Ok((row.get::<_, Option<String>>(0)?, row.get::<_, String>(1)?))
    })?.collect::<rusqlite::Result<Vec<_>>>()?;
    for (run_id, raw) in items {
        projection::event(
            tx,
            thread_id,
            run_id.as_deref(),
            "turn-item.updated",
            &serde_json::from_str(&raw)?,
            at,
        )?;
    }
    let providers = tx.prepare(
        "UPDATE orchestration_v2_projection_provider_threads
         SET status=CASE WHEN status='active' AND last_run_ordinal<=?2 THEN 'idle' ELSE status END,
             updated_at=?3,payload_json=json_set(payload_json,'$.pendingBackgroundTasks',json('[]'),
                 '$.status',CASE WHEN status='active' AND last_run_ordinal<=?2 THEN 'idle' ELSE status END,
                 '$.updatedAt',?3)
         WHERE thread_id=?1 AND (last_run_ordinal IS NULL OR last_run_ordinal<=?2)
           AND json_array_length(payload_json,'$.pendingBackgroundTasks')>0
         RETURNING payload_json",
    )?.query_map(params![thread_id, through, at], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for raw in providers {
        projection::event(
            tx,
            thread_id,
            None,
            "provider-thread.updated",
            &serde_json::from_str(&raw)?,
            at,
        )?;
    }
    Ok(())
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
        Command::Resume {
            command_id,
            thread_id,
        },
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
            interrupt_run(&tx, thread_id, run_id, &at)?;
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
                   AND NOT EXISTS(SELECT 1 FROM native_queued_steers WHERE queued_run_id=?1)
                   AND EXISTS(SELECT 1 FROM orchestration_v2_projection_runs
                     WHERE run_id=?1 AND thread_id=?2 AND status='queued')",
                params![run_id, thread_id],
            )?;
            if changed != 1 {
                return Err("Run is not queued in this thread".into());
            }
            tx.execute(
                "DELETE FROM native_provider_rebase_waits WHERE run_id=?1",
                [run_id],
            )?;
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

pub(super) fn interrupt_run(tx: &Transaction, thread_id: &str, run_id: &str, at: &str) -> Result<()> {
    stop_native_job(tx, thread_id, run_id, true, None)?;
    projection::status(tx, run_id, "interrupted", at)
}

pub(super) fn set_queue_held(
    tx: &Transaction,
    thread_id: &str,
    hold: bool,
    at: &str,
) -> Result<()> {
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
    if tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM native_queued_steers WHERE queued_run_id=?1)",
        [run_id],
        |row| row.get::<_, bool>(0),
    )? {
        return Err("The queued message is being sent as steering.".into());
    }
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
