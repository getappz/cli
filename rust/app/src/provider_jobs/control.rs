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
        // Owned: an agent's reason can hold escapes a borrowed `&str` cannot decode.
        reason: Option<String>,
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
    link_request::close_pending(&tx, thread_id, &now())?;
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

/// Node's `ProviderAuthService.stopSessions`: a credential change ends every running turn and
/// warm process of the instance first, so none keeps using the replaced sign-in.
pub(crate) fn stop_instance_sessions(
    dir: &Path,
    instance: &str,
    codex: &provider_run::CodexPool,
) -> Result<()> {
    let runs = open(dir)?
        .prepare(
            "SELECT thread_id,run_id FROM orchestration_v2_projection_runs
             WHERE provider_instance_id=?1 AND status IN ('preparing','starting','running','waiting')",
        )?
        .query_map([instance], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (thread_id, run_id) in runs {
        force_stop(dir, &json!({"threadId":thread_id,"runId":run_id}), codex, || true)?;
    }
    codex.release_instance(instance);
    Ok(())
}

pub(super) fn stop_native_job(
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
        tx.execute(
            "DELETE FROM native_provider_setup_waits WHERE run_id=?1",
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
    let mut stopped = vec![thread_id.to_owned()];
    let hold = match command {
        Command::Interrupt {
            run_id, hold_queue, ref reason, ..
        } => {
            let interruptible: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM native_provider_jobs AS job
                 JOIN orchestration_v2_projection_runs AS run ON run.run_id=job.run_id
                 WHERE job.run_id=?1 AND job.thread_id=?2 AND run.thread_id=?2
                   AND job.state IN ('queued','running') AND run.status IN ('preparing','running'))",
                params![run_id, thread_id], |row| row.get(0),
            )?;
            if interruptible {
                interrupt_run(&tx, thread_id, run_id, &at)?;
            } else if hold_queue && delegating_run(&tx, thread_id)?.as_deref() == Some(run_id) {
                projection::status(&tx, run_id, "interrupted", &at)?;
            } else {
                return Err("Run is not interruptible in this thread".into());
            }
            request_interrupt(&tx, thread_id, run_id, reason.as_deref(), &at)?;
            if hold_queue {
                hold_stopped_thread(
                    &tx,
                    thread_id,
                    reason.as_deref(),
                    &at,
                    &mut stopped,
                )?;
            } else {
                delegation::drop_wakes(&tx, thread_id, Some(run_id), &at)?;
            }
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
                   AND NOT EXISTS(SELECT 1 FROM native_provider_setup_waits WHERE thread_id=?2)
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
            if queue_steer::in_flight(&tx, run_id)? {
                return Err("The queued message is being sent as steering.".into());
            }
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
            tx.execute(
                "DELETE FROM native_provider_rebase_waits WHERE run_id=?1",
                [run_id],
            )?;
            tx.execute(
                "DELETE FROM native_provider_setup_waits WHERE run_id=?1",
                [run_id],
            )?;
            tx.execute("DELETE FROM native_queued_steers WHERE queued_run_id=?1", [run_id])?;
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
    // A thread waiting to move, moving or moved starts nothing here: the run stays queued,
    // where the worker's own fence holds it.
    if let Command::Start { run_id, .. } = command
        && !worker::is_load_gated()
        && matches!(
            organize::read_thread(&tx, thread_id)?["handoff"]["state"].as_str(),
            None | Some("failed")
        )
    {
        projection::status(&tx, run_id, "preparing", &at)?;
    }
    let result = commit(tx, thread_id, &key, input)?;
    // The caller publishes its own thread; a Stop also changed its delegates'.
    for thread in &stopped[1..] {
        publish_projection(thread);
    }
    Ok(result)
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
    // A deleted thread takes no more turns, so what it had not read goes with it.
    if !tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_threads
                       WHERE thread_id=?1 AND deleted_at IS NULL)",
        [tid],
        |row| row.get::<_, bool>(0),
    )? {
        cancel_steers(tx, tid, rid, at)?;
        return Ok(());
    }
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
        super::delegation::show_wake(tx, tid, &mid, at)?;
        tx.execute("DELETE FROM native_provider_steers WHERE message_id=?1", [&mid])?;
    }
    Ok(())
}

/// `thread.stop`: interrupts the running turn, holds the queue, ends pull request watches, and
/// stops app-owned delegated children the same way. Returns the run it interrupted; a retry with
/// the same command id reports that run even after the turn has ended.
pub(crate) fn stop_thread(
    dir: &Path,
    command_id: &str,
    thread_id: &str,
    reason: &str,
    authorized: impl Fn() -> bool,
) -> Result<Option<String>> {
    if !valid_browser_id(command_id) || !valid_browser_id(thread_id) {
        return Err("Invalid command or thread identifier".into());
    }
    let input = json!({"type": "thread.stop", "commandId": command_id, "threadId": thread_id});
    let key = serde_json::to_string(&("thread.stop", command_id))?;
    let mut db = open(dir)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !authorized() {
        return Err("Missing orchestration permission".into());
    }
    if let Some(result) = request_receipt(&tx, &key, &input)? {
        return Ok(result["runId"].as_str().map(str::to_owned));
    }
    let at = now();
    let mut stopped = Vec::new();
    let run = stop_tree(&tx, thread_id, Some(reason), &at, true, &mut stopped)?;
    save_receipt(&tx, &key, &input, &json!({"runId": run}))?;
    tx.commit()?;
    for thread in &stopped {
        publish_projection(thread);
    }
    worker::notify();
    Ok(run)
}

fn stop_tree(
    tx: &Transaction,
    thread_id: &str,
    reason: Option<&str>,
    at: &str,
    mark: bool,
    stopped: &mut Vec<String>,
) -> Result<Option<String>> {
    if stopped.iter().any(|seen| seen == thread_id) {
        return Ok(None);
    }
    stopped.push(thread_id.to_owned());
    let run: Option<String> = tx
        .query_row(
            "SELECT run.run_id FROM orchestration_v2_projection_runs AS run
             JOIN native_provider_jobs AS job ON job.run_id=run.run_id AND job.thread_id=run.thread_id
             WHERE run.thread_id=?1 AND job.state IN ('queued','running')
               AND run.status IN ('preparing','running')
             ORDER BY run.ordinal DESC LIMIT 1",
            [thread_id],
            |row| row.get(0),
        )
        .optional()?;
    let run = match run {
        Some(run) => {
            interrupt_run(tx, thread_id, &run, at)?;
            Some(run)
        }
        None => {
            let run = delegating_run(tx, thread_id)?;
            if let Some(run) = &run {
                projection::status(tx, run, "interrupted", at)?;
            }
            run
        }
    };
    match &run {
        Some(run) => request_interrupt(tx, thread_id, run, reason, at)?,
        None if mark => mark_stopped(tx, thread_id, reason, at)?,
        None => {}
    }
    hold_stopped_thread(tx, thread_id, reason, at, stopped)?;
    Ok(run)
}

/// Node's `agentStopReason`: what a Stop an agent asked for says.
pub(crate) fn agent_stop_reason(reason: Option<&str>) -> String {
    match reason {
        Some(reason) => format!("Stopped by an agent: {reason}"),
        None => "Stopped by an agent".into(),
    }
}

/// Node's `run_interrupt_request` item: the transcript's record of a Stop and why. A run keeps
/// the first one, as Node's `markStoppedRun` does.
pub(super) fn request_interrupt(
    tx: &Transaction,
    thread_id: &str,
    run_id: &str,
    reason: Option<&str>,
    at: &str,
) -> Result<()> {
    write_signal(tx, thread_id, run_id, "interrupt-request", reason.unwrap_or("Stopped by user"), at, true)?;
    // A running turn gets its result from the worker once its provider has stopped.
    let running: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM native_provider_jobs WHERE run_id=?1 AND state='running')",
        [run_id],
        |row| row.get(0),
    )?;
    if !running {
        interrupt_result(tx, run_id, at)?;
    }
    Ok(())
}

/// Node's `markStoppedRun`: a Stop with nothing to interrupt is still recorded on the last run
/// the thread executed, with no provider turn and no change to the run.
pub(super) fn mark_stopped(
    tx: &Transaction,
    thread_id: &str,
    reason: Option<&str>,
    at: &str,
) -> Result<()> {
    let run: Option<String> = tx
        .query_row(
            "SELECT run_id FROM (SELECT run_id,ordinal,status,
                     json_extract(payload_json,'$.startedAt') AS started,
                     json_extract(payload_json,'$.completedAt') AS completed,
                     json_extract(payload_json,'$.providerThreadId') AS provider_thread,
                     json_extract(payload_json,'$.rootNodeId') AS root
                 FROM orchestration_v2_projection_runs
                 WHERE thread_id=?1 AND status<>'queued'
                   AND NOT (status='cancelled' AND json_extract(payload_json,'$.startedAt') IS NULL)
                 ORDER BY completed IS NULL DESC,completed DESC,ordinal DESC LIMIT 1)
             WHERE provider_thread IS NOT NULL AND root IS NOT NULL",
            [thread_id],
            |row| row.get(0),
        )
        .optional()?;
    match run {
        Some(run) => {
            write_signal(tx, thread_id, &run, "interrupt-request", reason.unwrap_or("Stopped by user"), at, false)
        }
        None => Ok(()),
    }
}

/// Node's `childNeedsStop`: whether a parent's Stop reaches this child at all.
fn child_needs_stop(tx: &Transaction, parent: &str, child: &str) -> Result<bool> {
    Ok(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_subagents
                WHERE thread_id=?1 AND child_thread_id=?2 AND origin='app_owned'
                  AND status IN ('idle','pending','running','waiting'))
            OR EXISTS(SELECT 1 FROM orchestration_v2_projection_runs
                WHERE thread_id=?2 AND (status IN ('queued','preparing','starting','running')
                  OR json_extract(payload_json,'$.delegatedCompletion.delivery') IS NOT NULL))
            OR EXISTS(SELECT 1 FROM (SELECT run_id,status FROM orchestration_v2_projection_runs
                    WHERE thread_id=?2 AND status<>'queued' ORDER BY ordinal DESC LIMIT 1) AS latest
                WHERE latest.status='cancelled' OR (latest.status='failed' AND NOT EXISTS(
                    SELECT 1 FROM orchestration_v2_projection_threads WHERE thread_id=?2
                      AND json_extract(payload_json,'$.limitRecovery.runId')=latest.run_id
                      AND json_extract(payload_json,'$.limitRecovery.autoResume')=0)))
            OR EXISTS(SELECT 1 FROM orchestration_v2_projection_threads AS thread
                WHERE thread.thread_id=?2
                  AND (json_extract(payload_json,'$.limitRecovery.autoResume')=1
                    OR EXISTS(SELECT 1 FROM json_each(thread.payload_json,'$.pullRequests')
                        WHERE json_extract(value,'$.watch') IS NOT NULL)))
            OR EXISTS(SELECT 1 FROM orchestration_v2_projection_turn_items
                WHERE thread_id=?2 AND status IN ('pending','running','waiting')
                  AND type IN ('command_execution','dynamic_tool','subagent','link_request'))
            OR EXISTS(SELECT 1 FROM orchestration_v2_projection_subagents WHERE thread_id=?2
                AND ((origin='app_owned' AND (status IN ('idle','pending','running','waiting')
                      OR (json_extract(payload_json,'$.runId') IS NOT NULL
                        AND coalesce(json_extract(payload_json,'$.completionDelivery.state'),'')
                          NOT IN ('acknowledged','delivered','disposed'))))
                  OR (origin='provider_native' AND json_extract(payload_json,'$.runId') IS NOT NULL
                      AND status IN ('idle','pending','running','waiting'))))",
        [parent, child],
        |row| row.get(0),
    )?)
}

/// Node's `run_interrupt_result` item: the transcript's Stop row, which the clients show in place
/// of the request it pairs with. It ends a stopped run once, carrying the request's reason.
pub(super) fn interrupt_result(tx: &Transaction, run_id: &str, at: &str) -> Result<()> {
    let request: Option<(String, String)> = tx
        .query_row(
            "SELECT thread_id,json_extract(payload_json,'$.message') FROM orchestration_v2_projection_turn_items
             WHERE turn_item_id=?1 AND status<>'cancelled'",
            [signal_item(run_id, "interrupt-request")],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    match request {
        Some((thread_id, reason)) => write_signal(tx, &thread_id, run_id, "interrupt-result", &reason, at, true),
        None => Ok(()),
    }
}

/// Node's `IdAllocator.derive.runSignalTurnItem`.
fn signal_item(run_id: &str, signal: &str) -> String {
    use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
    // `encodeURIComponent`, as Node's `IdAllocator` joins id parts.
    const COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
        .remove(b'-').remove(b'_').remove(b'.').remove(b'!').remove(b'~')
        .remove(b'*').remove(b'\'').remove(b'(').remove(b')');
    format!("turn-item:run:{}:signal:{signal}", utf8_percent_encode(run_id, COMPONENT))
}

fn write_signal(
    tx: &Transaction,
    thread_id: &str,
    run_id: &str,
    signal: &str,
    message: &str,
    at: &str,
    with_turn: bool,
) -> Result<()> {
    let item = signal_item(run_id, signal);
    let (kind, status, title, parent) = match signal {
        "interrupt-request" => ("run_interrupt_request", "completed", "Interrupt requested", None),
        _ => ("run_interrupt_result", "interrupted", "Interrupted", Some(signal_item(run_id, "interrupt-request"))),
    };
    let (run, turn, ordinal): (String, Option<String>, i64) = tx.query_row(
        "SELECT run.payload_json,
            (SELECT turn.provider_turn_id FROM orchestration_v2_projection_provider_turns AS turn
             WHERE turn.thread_id=run.thread_id
               AND turn.run_attempt_id=json_extract(run.payload_json,'$.activeAttemptId')
             ORDER BY turn.ordinal DESC LIMIT 1),
            (SELECT coalesce(max(ordinal),0)+1 FROM orchestration_v2_projection_turn_items WHERE thread_id=?2)
         FROM orchestration_v2_projection_runs AS run WHERE run.run_id=?1",
        params![run_id, thread_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let run: Value = serde_json::from_str(&run)?;
    let node = run["rootNodeId"].as_str().map_or_else(|| format!("node:{run_id}"), str::to_owned);
    let payload = json!({"id":item,"threadId":thread_id,"runId":run_id,"nodeId":node,
        "providerThreadId":run["providerThreadId"],"providerTurnId":turn.filter(|_| with_turn),"nativeItemRef":null,
        "parentItemId":parent,"ordinal":ordinal,"status":status,"title":title,
        "startedAt":at,"completedAt":at,"updatedAt":at,"type":kind,"message":message});
    let inserted = tx.execute(
        "INSERT INTO orchestration_v2_projection_turn_items(turn_item_id,thread_id,run_id,node_id,ordinal,type,status,updated_at,payload_json)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9) ON CONFLICT(turn_item_id) DO NOTHING",
        params![item, thread_id, run_id, node, ordinal, kind, status, at, payload.to_string()],
    )?;
    if inserted > 0 {
        projection::event(tx, thread_id, Some(run_id), "turn-item.updated", &payload, at)?;
    }
    Ok(())
}

/// The completed latest turn of a thread whose delegated tasks still run. Node's Stop reaches it
/// and ends it as interrupted.
pub(super) fn delegating_run(tx: &Transaction, thread_id: &str) -> Result<Option<String>> {
    Ok(tx
        .query_row(
            "SELECT run_id FROM (SELECT run_id,status FROM orchestration_v2_projection_runs
                 WHERE thread_id=?1 AND status<>'queued' ORDER BY ordinal DESC LIMIT 1)
             WHERE status='completed' AND EXISTS(SELECT 1 FROM orchestration_v2_projection_subagents
                 WHERE thread_id=?1 AND origin='app_owned' AND status IN ('idle','pending','running','waiting'))",
            [thread_id],
            |row| row.get(0),
        )
        .optional()?)
}

/// Node's `holdStoppedThread` and `delegated-tasks.stop`: what a Stop ends besides its turn.
/// `stopped` collects the threads already reached.
fn hold_stopped_thread(
    tx: &Transaction,
    thread_id: &str,
    reason: Option<&str>,
    at: &str,
    stopped: &mut Vec<String>,
) -> Result<()> {
    set_queue_held(tx, thread_id, true, at)?;
    link_request::close_pending(tx, thread_id, at)?;
    delegation::drop_wakes(tx, thread_id, None, at)?;
    delegation::remote::stop_all(tx, thread_id, reason, at)?;
    if let Ok(mut thread) = organize::read_thread(tx, thread_id) {
        let mut ended = false;
        for link in thread["pullRequests"]
            .as_array_mut()
            .into_iter()
            .flatten()
            .filter_map(Value::as_object_mut)
        {
            if let Some(watch) = link.remove("watch") {
                link.insert("endedWatch".into(), watch);
                ended = true;
            }
        }
        if ended {
            thread["updatedAt"] = at.into();
            organize::save_thread(tx, thread_id, "thread.pull-request-synced", &thread, at)?;
        }
    }
    let children: Vec<String> = tx
        .prepare(
            "SELECT DISTINCT child_thread_id FROM orchestration_v2_projection_subagents
             WHERE thread_id=?1 AND origin='app_owned' AND child_thread_id IS NOT NULL",
        )?
        .query_map([thread_id], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for child in children {
        let mark = child_needs_stop(tx, thread_id, &child)?;
        stop_tree(tx, &child, reason, at, mark, stopped)?;
    }
    Ok(())
}

/// Node's archive cancels the runs that have not started: the queued and the preparing ones.
pub(super) fn cancel_unstarted(tx: &Transaction, thread_id: &str, at: &str) -> Result<()> {
    let runs = tx
        .prepare(
            "SELECT run_id FROM orchestration_v2_projection_runs
             WHERE thread_id=?1 AND status IN ('queued','preparing') ORDER BY ordinal",
        )?
        .query_map([thread_id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for run_id in runs {
        tx.execute(
            "UPDATE native_provider_jobs SET state='cancelled' WHERE run_id=?1 AND state='queued'",
            [&run_id],
        )?;
        for table in [
            "native_provider_rebase_waits",
            "native_provider_setup_waits",
        ] {
            tx.execute(&format!("DELETE FROM {table} WHERE run_id=?1"), [&run_id])?;
        }
        tx.execute(
            "DELETE FROM native_queued_steers WHERE queued_run_id=?1",
            [&run_id],
        )?;
        projection::status(tx, &run_id, "cancelled", at)?;
    }
    Ok(())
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

pub(super) fn reorder(
    tx: &Transaction,
    thread_id: &str,
    run_id: &str,
    before_run_id: Option<&str>,
    at: &str,
) -> Result<()> {
    if queue_steer::in_flight(tx, run_id)? {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stop_with_nothing_to_interrupt_is_still_recorded() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        crate::migrations::startup::standalone(&dir.join("statev2.sqlite"), |_| Ok(())).unwrap();
        let _workers = worker::prepare(dir, None).unwrap();
        let mut db = open(dir).unwrap();
        let at = now();
        let tx = db.transaction().unwrap();
        tx.execute("INSERT INTO projection_projects(project_id,title,workspace_root,scripts_json,created_at,updated_at,tracked_folders_json)
            VALUES('project','Project',?1,'[]',?2,?2,'[]')", params![dir.to_str(), at]).unwrap();
        let selection = json!({"instanceId":"codex","model":"gpt-5","options":[]});
        // `idle` has a delegate that finished and was delivered; `busy` finished its turn
        // while its own delegate still runs.
        for thread in ["idle", "done", "busy"] {
            projection::create_thread(
                &tx, thread, "project", "Thread", &selection, "codex", "approval-required",
                "default", "web", None, None, None, None, &at,
            )
            .unwrap();
            let run = format!("{thread}-run");
            projection::create_run(
                &tx, thread, &run, &format!("{thread}-message"), &selection, "codex", "completed",
                false, None, &at,
            )
            .unwrap();
            tx.execute(
                "UPDATE orchestration_v2_projection_runs
                 SET payload_json=json_set(payload_json,'$.providerThreadId','provider','$.completedAt',?2)
                 WHERE run_id=?1",
                params![run, at],
            )
            .unwrap();
        }
        for (task, parent, child, status) in
            [("a", "idle", "done", "completed"), ("b", "busy", "grandchild", "running")]
        {
            tx.execute(
                "INSERT INTO orchestration_v2_projection_subagents(subagent_id,thread_id,parent_node_id,provider,
                   child_thread_id,origin,status,updated_at,payload_json)
                 VALUES(?1,?2,'node','codex',?3,'app_owned',?4,?5,?6)",
                params![task, parent, child, status, at,
                    json!({"id":task,"threadId":parent,"parentNodeId":"node","childThreadId":child,
                        "status":status}).to_string()],
            )
            .unwrap();
        }
        delegation::stop_child(&tx, "busy", 16, "Stopped by an agent", &at, &mut Vec::new())
            .unwrap();
        tx.commit().unwrap();

        assert_eq!(stop_thread(dir, "stop-1", "idle", "Stopped by an agent", || true).unwrap(), None);

        let stops: Vec<(String, bool, String)> = db
            .prepare(
                "SELECT item.run_id,json_extract(item.payload_json,'$.providerTurnId') IS NULL,run.status
                 FROM orchestration_v2_projection_turn_items AS item
                 JOIN orchestration_v2_projection_runs AS run USING(run_id)
                 WHERE item.type='run_interrupt_request' ORDER BY item.run_id",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            stops,
            [
                ("busy-run".into(), true, "interrupted".into()),
                ("idle-run".into(), true, "completed".into()),
            ]
        );
    }

    #[test]
    fn credential_change_interrupts_only_the_changed_instance() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        crate::migrations::startup::standalone(&dir.join("statev2.sqlite"), |_| Ok(())).unwrap();
        let _workers = worker::prepare(dir, None).unwrap();
        let mut db = open(dir).unwrap();
        let at = now();
        let tx = db.transaction().unwrap();
        tx.execute("INSERT INTO projection_projects(project_id,title,workspace_root,scripts_json,created_at,updated_at,tracked_folders_json)
            VALUES('project','Project',?1,'[]',?2,?2,'[]')", params![dir.to_str(), at]).unwrap();
        for (thread, instance) in [("changed", "codex"), ("other", "codex-work")] {
            let selection = json!({"instanceId":instance,"model":"gpt-5","options":[]});
            projection::create_thread(
                &tx, thread, "project", "Thread", &selection, "codex", "approval-required",
                "default", "web", None, None, None, None, &at,
            )
            .unwrap();
            projection::create_run(
                &tx, thread, &format!("{thread}-run"), &format!("{thread}-message"), &selection,
                "codex", "running", false, None, &at,
            )
            .unwrap();
        }
        tx.commit().unwrap();

        stop_instance_sessions(dir, "codex", &provider_run::CodexPool::default()).unwrap();

        let status = |run: &str| -> String {
            db.query_row(
                "SELECT status FROM orchestration_v2_projection_runs WHERE run_id=?1",
                [run],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(status("changed-run"), "interrupted");
        assert_eq!(status("other-run"), "running");
    }

    #[test]
    fn send_now_starts_nothing_on_a_moving_or_moved_thread() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        crate::migrations::startup::standalone(&dir.join("statev2.sqlite"), |_| Ok(())).unwrap();
        let _workers = worker::prepare(dir, None).unwrap();
        let mut db = open(dir).unwrap();
        let at = now();
        let tx = db.transaction().unwrap();
        tx.execute("INSERT INTO projection_projects(project_id,title,workspace_root,scripts_json,created_at,updated_at,tracked_folders_json)
            VALUES('project','Project',?1,'[]',?2,?2,'[]')", params![dir.to_str(), at]).unwrap();
        let selection = json!({"instanceId":"codex","model":"gpt-5","options":[]});
        for state in ["pending", "departing", "departed", "failed"] {
            projection::create_thread(
                &tx, state, "project", "Thread", &selection, "codex", "approval-required",
                "default", "web", None, None, None, None, &at,
            )
            .unwrap();
            let run = format!("{state}-run");
            projection::create_run(
                &tx, state, &run, &format!("{state}-message"), &selection, "codex", "queued",
                false, None, &at,
            )
            .unwrap();
            tx.execute(
                "INSERT INTO native_provider_jobs(run_id,thread_id,project_id,selection,mode,prompt,state)
                 VALUES(?1,?2,'project','{}','default','go','queued')",
                params![run, state],
            )
            .unwrap();
            tx.execute(
                "UPDATE orchestration_v2_projection_threads
                 SET payload_json=json_set(payload_json,'$.handoff',json_object('state',?1,'label','Laptop'))
                 WHERE thread_id=?1",
                [state],
            )
            .unwrap();
        }
        tx.commit().unwrap();

        for state in ["pending", "departing", "departed", "failed"] {
            let run = format!("{state}-run");
            let input = json!({"type":"queued-run.start","commandId":format!("start-{state}"),
                "threadId":state,"runId":run});
            dispatch(dir, &input, || true).unwrap();
            let status: String = db
                .query_row("SELECT status FROM orchestration_v2_projection_runs WHERE run_id=?1", [&run], |row| row.get(0))
                .unwrap();
            assert_eq!(status, if state == "failed" { "preparing" } else { "queued" }, "{state}");
        }
    }

    #[test]
    fn stop_ends_watches_and_delegated_tasks_and_a_retry_reports_the_same_run() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        crate::migrations::startup::standalone(&dir.join("statev2.sqlite"), |_| Ok(())).unwrap();
        let _workers = worker::prepare(dir, None).unwrap();
        let mut db = open(dir).unwrap();
        let at = now();
        let tx = db.transaction().unwrap();
        tx.execute("INSERT INTO projection_projects(project_id,title,workspace_root,scripts_json,created_at,updated_at,tracked_folders_json)
            VALUES('project','Project',?1,'[]',?2,?2,'[]')", params![dir.to_str(), at]).unwrap();
        let selection = json!({"instanceId":"codex","model":"gpt-5","options":[]});
        for thread in ["parent", "child"] {
            projection::create_thread(
                &tx, thread, "project", "Thread", &selection, "codex", "approval-required",
                "default", "web", None, None, None, None, &at,
            )
            .unwrap();
            let run = format!("{thread}-run");
            projection::create_run(
                &tx, thread, &run, &format!("{thread}-message"), &selection, "codex", "running",
                false, None, &at,
            )
            .unwrap();
            tx.execute(
                "INSERT INTO native_provider_jobs(run_id,thread_id,project_id,selection,mode,prompt,state)
                 VALUES(?1,?2,'project','{}','default','go','running')",
                params![run, thread],
            )
            .unwrap();
        }
        tx.execute(
            "UPDATE orchestration_v2_projection_threads
             SET payload_json=json_set(payload_json,'$.pullRequests',json('[{\"number\":1,\"watch\":{\"since\":\"x\"}}]'))
             WHERE thread_id='parent'",
            [],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO orchestration_v2_projection_subagents(subagent_id,thread_id,parent_node_id,provider,
               child_thread_id,origin,status,updated_at,payload_json)
             VALUES('task','parent','node','codex','child','app_owned','completed',?1,'{}')",
            [&at],
        )
        .unwrap();
        tx.commit().unwrap();

        assert_eq!(stop_thread(dir, "stop-1", "parent", "Stopped by an agent: done", || true).unwrap().as_deref(), Some("parent-run"));

        let status = |run: &str| -> String {
            db.query_row("SELECT status FROM orchestration_v2_projection_runs WHERE run_id=?1", [run], |row| row.get(0))
                .unwrap()
        };
        assert_eq!(status("parent-run"), "interrupted");
        assert_eq!(status("child-run"), "interrupted");
        let link: String = db
            .query_row(
                "SELECT json_extract(payload_json,'$.pullRequests[0]') FROM orchestration_v2_projection_threads WHERE thread_id='parent'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(link, r#"{"number":1,"endedWatch":{"since":"x"}}"#);
        let stops: Vec<(String, String)> = db
            .prepare(
                "SELECT turn_item_id,json_extract(payload_json,'$.message') FROM orchestration_v2_projection_turn_items
                 WHERE type='run_interrupt_request' ORDER BY turn_item_id",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            stops,
            [
                ("turn-item:run:child-run:signal:interrupt-request".into(), "Stopped by an agent: done".into()),
                ("turn-item:run:parent-run:signal:interrupt-request".into(), "Stopped by an agent: done".into()),
            ]
        );
        // The turn has ended, so only a retry of the same stop still names the run.
        assert_eq!(stop_thread(dir, "stop-1", "parent", "Stopped by an agent: done", || true).unwrap().as_deref(), Some("parent-run"));
        assert_eq!(stop_thread(dir, "stop-2", "parent", "Stopped by an agent", || true).unwrap(), None);
    }
}
