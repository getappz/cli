use super::*;
use std::{
    cell::Cell,
    sync::{
        Condvar, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicUsize},
    },
    time::Instant,
};
use worktree_freshness::{RebaseProgress, RebaseWait};

static WORK_SIGNAL: OnceLock<(Mutex<u64>, Condvar)> = OnceLock::new();
static SETTLE_SIGNAL: OnceLock<(Mutex<u64>, Condvar)> = OnceLock::new();
static LOAD_GATED: AtomicBool = AtomicBool::new(false);
static ACTIVE_TURNS: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn is_load_gated() -> bool {
    LOAD_GATED.load(Ordering::Acquire)
}

pub(crate) fn active_turn_count() -> usize {
    ACTIVE_TURNS.load(Ordering::Acquire)
}

fn work_signal() -> &'static (Mutex<u64>, Condvar) {
    WORK_SIGNAL.get_or_init(|| (Mutex::new(0), Condvar::new()))
}

fn settle_signal() -> &'static (Mutex<u64>, Condvar) {
    SETTLE_SIGNAL.get_or_init(|| (Mutex::new(0), Condvar::new()))
}

pub(super) fn notify() {
    let (lock, cvar) = work_signal();
    {
        let mut epoch = lock.lock().unwrap_or_else(|e| e.into_inner());
        *epoch = epoch.wrapping_add(1);
    }
    cvar.notify_all();
}

pub(crate) fn settled_epoch() -> u64 {
    let (lock, _) = settle_signal();
    *lock.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn notify_settled() {
    let (lock, cvar) = settle_signal();
    {
        let mut epoch = lock.lock().unwrap_or_else(|e| e.into_inner());
        *epoch = epoch.wrapping_add(1);
    }
    cvar.notify_all();
}

pub(crate) fn wait_settled(seen: &mut u64, timeout: Duration) {
    let (lock, cvar) = settle_signal();
    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if *guard == *seen {
        let (guard, _) = cvar
            .wait_timeout(guard, timeout)
            .unwrap_or_else(|e| e.into_inner());
        *seen = *guard;
    } else {
        *seen = *guard;
    }
}

fn wait_for_work(stop: &AtomicBool, seen_epoch: &mut u64, until: Instant) {
    let (lock, cvar) = work_signal();
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    while *guard == *seen_epoch && !stop.load(Ordering::Acquire) {
        let remaining = until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let (next, _) = cvar
            .wait_timeout(guard, remaining)
            .unwrap_or_else(|e| e.into_inner());
        guard = next;
    }
    *seen_epoch = *guard;
}

pub(super) const REBASE_ABORT_NOTICE: &str = "The rebase ended without integrating the fetched base. The pending turn was stopped. Any remaining messages are held until you resume the queue.";

const SCHEMA:&str="
 CREATE TABLE IF NOT EXISTS native_title_jobs(request_id TEXT PRIMARY KEY,thread_id TEXT NOT NULL);
 CREATE TABLE IF NOT EXISTS native_provider_threads(thread_id TEXT PRIMARY KEY,native_session TEXT);
 CREATE TABLE IF NOT EXISTS native_provider_owner(thread_id TEXT PRIMARY KEY,instance TEXT NOT NULL);
 CREATE TABLE IF NOT EXISTS native_provider_context(thread_id TEXT PRIMARY KEY,session TEXT NOT NULL,tokens INTEGER NOT NULL);
 CREATE TABLE IF NOT EXISTS native_provider_boundaries(run_id TEXT PRIMARY KEY,session TEXT NOT NULL,cursor TEXT NOT NULL);
 CREATE TABLE IF NOT EXISTS native_provider_restarts(run_id TEXT PRIMARY KEY,message_id TEXT NOT NULL,prompt TEXT NOT NULL,selection TEXT NOT NULL);
 CREATE TABLE IF NOT EXISTS native_provider_steers(message_id TEXT PRIMARY KEY,run_id TEXT NOT NULL,prompt TEXT NOT NULL);
 CREATE INDEX IF NOT EXISTS native_provider_steers_run ON native_provider_steers(run_id);
 CREATE TABLE IF NOT EXISTS native_provider_resume_cursors(thread_id TEXT PRIMARY KEY,session TEXT NOT NULL,cursor TEXT NOT NULL);
 CREATE TABLE IF NOT EXISTS native_provider_jobs(run_id TEXT PRIMARY KEY,thread_id TEXT NOT NULL,project_id TEXT NOT NULL,
   selection TEXT NOT NULL,mode TEXT NOT NULL,prompt TEXT NOT NULL,state TEXT NOT NULL,error TEXT);
 CREATE INDEX IF NOT EXISTS native_provider_pending ON native_provider_jobs(state,thread_id);
 CREATE INDEX IF NOT EXISTS native_provider_project_state ON native_provider_jobs(project_id,state);
 CREATE UNIQUE INDEX IF NOT EXISTS native_provider_running ON native_provider_jobs(thread_id) WHERE state='running';
 CREATE TABLE IF NOT EXISTS native_provider_fresh_sessions(run_id TEXT PRIMARY KEY);
 CREATE TABLE IF NOT EXISTS native_provider_design(run_id TEXT PRIMARY KEY,selection TEXT NOT NULL);
 CREATE TABLE IF NOT EXISTS native_provider_rebase_waits(run_id TEXT PRIMARY KEY, details TEXT NOT NULL);
 CREATE TABLE IF NOT EXISTS native_provider_receipts(request_key TEXT PRIMARY KEY,args TEXT NOT NULL,result TEXT NOT NULL);";
pub(crate) struct Workers {
    stop: Arc<AtomicBool>,
    pub(crate) codex: Arc<provider_run::CodexPool>,
    activation: Arc<OnceLock<()>>,
    handles: Vec<thread::JoinHandle<()>>,
}
impl Workers {
    pub(crate) fn activate(&self) {
        let _ = self.activation.set(());
    }
}
impl Drop for Workers {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.activate();
        notify();
        for h in self.handles.drain(..) {
            let _ = h.join();
        }
    }
}
pub(crate) fn prepare(
    dir: &Path,
    preview: Option<Arc<crate::serve::preview::Preview>>,
) -> std::result::Result<Workers, String> {
    let mut db = open(dir).map_err(|e| e.to_string())?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    tx.execute_batch(SCHEMA).map_err(|e| e.to_string())?;
    for (column, definition) in [("after_ordinal", "INTEGER"), ("rejected", "INTEGER NOT NULL DEFAULT 0")] {
        let exists = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('native_provider_steers') WHERE name=?1)",
            [column], |row| row.get::<_, bool>(0),
        ).map_err(|e| e.to_string())?;
        if !exists {
            tx.execute_batch(&format!("ALTER TABLE native_provider_steers ADD COLUMN {column} {definition}"))
                .map_err(|e| e.to_string())?;
        }
    }
    tx.execute_batch(queue_steer::SCHEMA).map_err(|e| e.to_string())?;
    tx.execute_batch(super::setup_script::SCHEMA).map_err(|e| e.to_string())?;
    super::setup_script::recover(&tx).map_err(|e| e.to_string())?;
    let active = tx
        .prepare("SELECT run_id FROM native_provider_jobs WHERE state='running'")
        .and_then(|mut q| {
            q.query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(|e| e.to_string())?;
    for rid in active {
        end(
            &tx,
            &rid,
            "interrupted",
            Some("Server stopped while the provider was running"),
            None,
            None,
            None,
            false,
        )
        .map_err(|e| e.to_string())?;
    }
    // A run another server (such as the Node server this one replaced) left unfinished has no
    // job here and would show as working forever.
    let orphaned = tx
        .prepare("SELECT run_id FROM orchestration_v2_projection_runs r
            WHERE status IN ('preparing','starting','running','waiting')
              AND NOT EXISTS(SELECT 1 FROM native_provider_jobs j WHERE j.run_id=r.run_id AND j.state IN ('queued','running'))")
        .and_then(|mut q| {
            q.query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(|e| e.to_string())?;
    let at = now();
    for rid in orphaned {
        projection::cancel_after_restart(&tx, &rid, &at).map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    let mut workers = Workers {
        stop: Arc::new(AtomicBool::new(false)),
        codex: Arc::new(provider_run::CodexPool::default()),
        activation: Arc::new(OnceLock::new()),
        handles: vec![],
    };
    // Like the Node orchestrator, every thread may run one turn at a time with no global or
    // per-project cap: `take` claims at most one job per thread, and each claimed job gets its
    // own thread. Threads sharing a folder only queue on its lock while capturing checkpoints.
    let dir = dir.to_owned();
    let stop = workers.stop.clone();
    let activation = workers.activation.clone();
    let codex = workers.codex.clone();
    workers.handles.push(
        thread::Builder::new()
            .name("t3-provider-dispatch".into())
            .spawn(move || {
                activation.wait();
                let (completed, completion_events) = std::sync::mpsc::channel();
                let mut compactions = idle_compaction::Timers::default();
                let mut turns: Vec<thread::JoinHandle<()>> = Vec::new();
                let mut titles = Vec::new();
                let mut load_gate = crate::auto_router::LoadGate::with_dispatch_cooldown(
                    Duration::from_secs(45),
                    Duration::from_secs(3),
                );
                let mut was_gated = false;
                let mut check_rebases_at = Instant::now();
                let mut seen_epoch;
                let mut swept_tasks = 0;
                while !stop.load(Ordering::Acquire) {
                    if Instant::now() >= check_rebases_at {
                        let _ = check_rebases(&dir);
                        if let Err(error) = codex.poll_idle(|tid, ordinal, event| {
                            let projection_thread = tid.to_owned();
                            let (tid, event) = (tid.to_owned(), event.clone());
                            SqliteWriter::for_dir(&dir).and_then(|writer| writer.write(move |tx| {
                                let run: Option<(String, String, String, String)> = tx.query_row(
                                    "SELECT r.run_id,r.status,r.provider_thread_id,a.provider_turn_id
                                     FROM orchestration_v2_projection_runs r JOIN orchestration_v2_projection_run_attempts a
                                     ON a.attempt_id=json_extract(r.payload_json,'$.activeAttemptId')
                                     WHERE r.thread_id=?1 AND r.ordinal=?2",
                                    params![tid, ordinal], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))).optional()?;
                                if let Some((rid, status, thread, turn)) = run {
                                    if status != "completed" { return Err("Idle Codex run is not completed".into()); }
                                    let native = provider_turn::Native { thread, turn, driver: "codex" };
                                    if force_stopped(tx, &rid)? { return Ok(()); }
                                    match event {
                                        provider_run::Event::Subagent(change) if change["type"] == "process-exited" => {
                                            if let Some(requests) = change["requests"].as_array() {
                                                for request in requests.iter().filter_map(Value::as_str) {
                                                    interactive::expire_native_request(tx, request, &now())?;
                                                }
                                            }
                                        }
                                        provider_run::Event::Subagent(change) => native_subagent::apply(tx, &rid, &native, &change, &now())?,
                                        provider_run::Event::Request { id, kind, params } => provider_turn::request(tx, &tid, &rid, &native, &id, kind, &params, &now())?,
                                        _ => {}
                                    }
                                }
                                Ok(())
                            })).map_err(|error| error.to_string())?;
                            publish_projection(&projection_thread);
                            Ok(())
                        }, |tid, ordinal, request| {
                            let db = open(&dir).map_err(|error| error.to_string())?;
                            let rid: String = db.query_row(
                                "SELECT run_id FROM orchestration_v2_projection_runs WHERE thread_id=?1 AND ordinal=?2",
                                params![tid, ordinal], |row| row.get(0),
                            ).map_err(|error| error.to_string())?;
                            interactive::poll(&db, &rid, request).map_err(|error| error.to_string())
                        }) {
                            eprintln!("Could not service idle Codex activity: {error}");
                        }
                        codex.prune();
                        compactions.dispatch_due(&dir);
                        if let Err(error) = super::delegation::sweep_changed(&dir, &mut swept_tasks) {
                            eprintln!("Could not settle delegated tasks: {error}");
                        }
                        check_rebases_at = Instant::now() + Duration::from_secs(1);
                    }
                    {
                        let (lock, _) = work_signal();
                        seen_epoch = *lock.lock().unwrap_or_else(|e| e.into_inner());
                    }
                    for timer in completion_events.try_iter() {
                        compactions.insert(timer);
                    }
                    turns.retain(|turn| !turn.is_finished());
                    start_title_regenerations(&dir, &stop, &mut titles);
                    ACTIVE_TURNS.store(turns.len(), Ordering::Release);
                    let resources = crate::auto_router::SystemResources::sample(turns.len());
                    let allowed = load_gate.can_dispatch(&resources, Instant::now());
                    let gated = load_gate.is_gated();
                    LOAD_GATED.store(gated, Ordering::Release);
                    if !allowed {
                        let demoted = demote_preparing_to_queued(&dir).unwrap_or(0);
                        if (gated && !was_gated) || demoted > 0 {
                            emit_load_gate_span(true, demoted, &resources);
                        }
                        was_gated = gated;
                        wait_for_work(&stop, &mut seen_epoch, check_rebases_at);
                        continue;
                    }
                    if was_gated {
                        emit_load_gate_span(false, 0, &resources);
                        was_gated = false;
                    }
                    match take(&dir) {
                        Ok(Some((rid, tid, generate_title))) => {
                            load_gate.record_dispatch(Instant::now());
                            emit_dispatch_span(&tid, &rid, &resources);
                            let (dir, stop, preview) = (dir.clone(), stop.clone(), preview.clone());
                            let codex = codex.clone();
                            let completed = completed.clone();
                            let spawned = thread::Builder::new()
                                .name("t3-provider-turn".into())
                                .spawn(move || thread::scope(|scope| {
                                    let title = generate_title.then(|| scope.spawn(|| {
                                        if !stop.load(Ordering::Acquire)
                                            && let Err(error) = title::run(&dir, &tid, &rid, &stop)
                                        {
                                            eprintln!("Could not update the title for {tid}: {error}");
                                        }
                                    }));
                                    run_turn(&dir, &rid, &tid, &stop, preview.as_ref(), &codex, &completed);
                                    if let Some(title) = title {
                                        let _ = title.join();
                                    }
                                }));
                            match spawned {
                                Ok(turn) => {
                                    turns.push(turn);
                                    ACTIVE_TURNS.store(turns.len(), Ordering::Release);
                                }
                                // The claimed job stays running; the next start marks it interrupted.
                                Err(_) => thread::sleep(Duration::from_millis(500)),
                            }
                        }
                        Ok(None) => wait_for_work(&stop, &mut seen_epoch, check_rebases_at),
                        Err(_) => thread::sleep(Duration::from_millis(500)),
                    }
                }
                ACTIVE_TURNS.store(0, Ordering::Release);
                LOAD_GATED.store(false, Ordering::Release);
                for turn in turns {
                    let _ = turn.join();
                }
                for (_, title) in titles {
                    let _ = title.join();
                }
            })
            .map_err(|e| e.to_string())?,
    );
    Ok(workers)
}

fn demote_preparing_to_queued(dir: &Path) -> Result<usize> {
    let mut db = open(dir)?;
    let has_preparing: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM native_provider_jobs j
             JOIN orchestration_v2_projection_runs r ON r.run_id=j.run_id
             WHERE j.state='queued' AND r.status='preparing')",
            [],
            |row| row.get(0),
        )
        .unwrap_or(false);
    if !has_preparing {
        return Ok(0);
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let rows: Vec<(String, String)> = tx
        .prepare(
            "SELECT j.run_id, j.thread_id FROM native_provider_jobs j
             JOIN orchestration_v2_projection_runs r ON r.run_id=j.run_id
             WHERE j.state='queued' AND r.status='preparing'",
        )?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if rows.is_empty() {
        return Ok(0);
    }
    let at = now();
    let mut threads = Vec::with_capacity(rows.len());
    for (rid, tid) in &rows {
        projection::status(&tx, rid, "queued", &at)?;
        threads.push(tid.clone());
    }
    tx.commit()?;
    for tid in threads {
        publish_projection(&tid);
    }
    notify();
    Ok(rows.len())
}

fn emit_load_gate_span(
    blocked: bool,
    demoted_runs: usize,
    resources: &crate::auto_router::SystemResources,
) {
    use crate::observability::{Exit, Kind, Span};
    let span = Span::start(
        "provider_jobs.load_gate",
        Kind::Internal,
        json!({
            "gate.blocked": blocked,
            "gate.demotedRuns": demoted_runs,
            "resources.pressure": resources.pressure,
            "resources.activeJobs": resources.active_jobs,
            "resources.recommendedMaxWorkers": resources.recommended_max_workers(),
            "resources.freeRamMb": resources.free_ram_mb,
            "resources.totalRamMb": resources.total_ram_mb,
            "resources.cpuUsagePct": resources.cpu_usage_pct,
        }),
        None,
    );
    span.finish(Exit::Success);
}

fn emit_dispatch_span(
    thread_id: &str,
    run_id: &str,
    resources: &crate::auto_router::SystemResources,
) {
    use crate::observability::{Exit, Kind, Span};
    let span = Span::start(
        "provider_jobs.dispatch",
        Kind::Internal,
        json!({
            "threadId": thread_id,
            "runId": run_id,
            "resources.pressure": resources.pressure,
            "resources.activeJobs": resources.active_jobs,
            "resources.recommendedMaxWorkers": resources.recommended_max_workers(),
            "resources.freeRamMb": resources.free_ram_mb,
            "resources.cpuUsagePct": resources.cpu_usage_pct,
        }),
        None,
    );
    span.finish(Exit::Success);
}

fn is_rate_limit_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("429")
        || lower.contains("rate limit")
        || lower.contains("rate_limit")
        || lower.contains("too many requests")
        || lower.contains("usage limit")
        || lower.contains("credit balance is too low")
        || lower.contains("out of credits")
        || lower.contains("out of extra usage")
        || lower.contains("hit your limit")
        || lower.contains("insufficient_quota")
        || lower.contains("quota")
}

fn try_failover_same_turn(dir: &Path, rid: &str, reason: &str) -> Option<String> {
    let db = open(dir).ok()?;
    let (raw_selection, project_id): (String, String) = db
        .query_row(
            "SELECT selection, project_id FROM native_provider_jobs WHERE run_id=?1",
            [rid],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .ok()?;
    let selection: Value = serde_json::from_str(&raw_selection).ok()?;
    let failed_instance = selection["instanceId"].as_str()?;
    let policy = ExecutionPolicy::read(dir).ok()?;
    let overrides = &policy.settings["projectSettingsOverrides"][&project_id];
    let plan = crate::auto_router::plan_for_settings(
        dir,
        &policy,
        Some(overrides),
        "",
        false,
        Some(failed_instance),
        &std::collections::HashMap::new(),
    );
    let next = crate::auto_router::failover_next(&plan, failed_instance, reason, None)?;
    db.execute(
        "UPDATE native_provider_jobs SET selection=?2 WHERE run_id=?1",
        params![rid, next.selection.to_string()],
    )
    .ok()?;
    Some(next.instance_id)
}

fn run_turn(
    dir: &Path,
    rid: &str,
    tid: &str,
    stop: &AtomicBool,
    preview: Option<&Arc<crate::serve::preview::Preview>>,
    codex: &provider_run::CodexPool,
    completed: &std::sync::mpsc::Sender<idle_compaction::Timer>,
) {
    const MAX_FAILOVERS: usize = 2;
    if let Err(error) = checkpoint::capture_baseline(dir, rid) {
        eprintln!("Could not capture checkpoint baseline for {rid}: {error}");
    }
    let mut result = execute(dir, rid, tid, stop, preview, codex);
    for _ in 0..MAX_FAILOVERS {
        let Err(ref err) = result else { break };
        if stop.load(Ordering::Acquire) || err.downcast_ref::<RebaseWait>().is_some() {
            break;
        }
        let msg = err.to_string();
        if !is_rate_limit_error(&msg) {
            break;
        }
        let Some(next_instance) = try_failover_same_turn(dir, rid, &msg) else {
            break;
        };
        eprintln!("Mid-turn rate limit on {rid}; failing over same turn to {next_instance}");
        result = execute(dir, rid, tid, stop, preview, codex);
    }
    let rebase = result.as_ref().err().and_then(|error| error.downcast_ref::<RebaseWait>());
    let status = if stop.load(Ordering::Acquire) {
        "interrupted"
    } else if rebase.is_some() {
        "queued"
    } else if result.is_ok() {
        "completed"
    } else {
        "failed"
    };
    let (execution, error) = match &result {
        Ok(execution) => (Some(execution), None),
        Err(error) => (None, Some(error.to_string())),
    };
    let capture = (status == "completed").then(|| {
        checkpoint::capture(dir, rid).unwrap_or_else(|error| {
            eprintln!("Could not capture checkpoint for {rid}: {error}");
            None
        })
    }).flatten();
    // Never rerun a provider to repair a failed final database write.
    loop {
        let saved = (|| -> Result<Option<idle_compaction::Timer>> {
            let mut db = open(dir)?;
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            end(&tx, rid, status, error.as_deref(), execution, capture.as_ref(), rebase,
                    !stop.load(Ordering::Acquire))?;
            let timer = execution.filter(|_| status == "completed")
                .and_then(|execution| idle_compaction::Timer::for_completion(&tx, tid, rid, &execution.result));
            tx.commit()?;
            publish_projection(tid);
            Ok(timer)
        })();
        if saved.is_ok() || stop.load(Ordering::Acquire) {
            if let Ok(timer) = saved {
                if let Some(timer) = timer {
                    let _ = completed.send(timer);
                }
                notify();
                notify_settled();
            }
            break;
        }
        thread::sleep(Duration::from_millis(250));
    }
}

fn check_rebases(dir: &Path) -> Result<()> {
    let mut db = open(dir)?;
    let waits = db
        .prepare(
            "SELECT w.run_id,w.details,j.thread_id,json_extract(t.payload_json,'$.worktreePath')
             FROM native_provider_rebase_waits w
             JOIN native_provider_jobs j ON j.run_id=w.run_id AND j.state='queued'
             JOIN orchestration_v2_projection_threads t ON t.thread_id=j.thread_id",
        )?
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (rid, details, thread_id, current_path) in waits {
        let waiting: RebaseWait = serde_json::from_str(&details)?;
        let progress = if current_path.as_deref().map(Path::new) != Some(waiting.worktree.as_path()) {
            RebaseProgress::Aborted
        } else {
            match waiting.progress() {
                Ok(progress) => progress,
                Err(_) => continue,
            }
        };
        if matches!(progress, RebaseProgress::Waiting) {
            continue;
        }
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let removed = tx.execute(
            "DELETE FROM native_provider_rebase_waits WHERE run_id=?1 AND details=?2",
            params![rid, details],
        )?;
        if removed == 1 && matches!(progress, RebaseProgress::Aborted) {
            let changed = tx.execute(
                "UPDATE native_provider_jobs SET state='interrupted',error=?2 WHERE run_id=?1 AND state='queued'",
                params![rid, REBASE_ABORT_NOTICE],
            )?;
            if changed == 1 {
                let at = now();
                projection::status(&tx, &rid, "interrupted", &at)?;
                control::set_queue_held(&tx, &thread_id, true, &at)?;
                notice(&tx, &rid, REBASE_ABORT_NOTICE, &at)?;
            }
        }
        tx.commit()?;
    }
    Ok(())
}

/// Starts waiting title regenerations, one per thread and a few at once. They run no turn, so the
/// load gate does not hold them.
fn start_title_regenerations(
    dir: &Path,
    stop: &Arc<AtomicBool>,
    running: &mut Vec<(String, thread::JoinHandle<()>)>,
) {
    running.retain(|(_, title)| !title.is_finished());
    let Ok(waiting) = title::regeneration::pending(dir) else {
        return;
    };
    for (rid, tid) in waiting {
        if running.len() >= 4 {
            break;
        }
        if running.iter().any(|(thread, _)| *thread == tid) {
            continue;
        }
        let (dir, stop, thread_id) = (dir.to_owned(), stop.clone(), tid.clone());
        let spawned = thread::Builder::new()
            .name("t3-title".into())
            .spawn(move || {
                if let Err(error) = title::regeneration::run(&dir, &thread_id, &rid, &stop) {
                    eprintln!("Could not regenerate the title for {thread_id}: {error}");
                }
            });
        if let Ok(spawned) = spawned {
            running.push((tid, spawned));
        }
    }
}

fn take(dir: &Path) -> Result<Option<(String, String, bool)>> {
    let mut db = open(dir)?;
    const NEXT_THREAD:&str="SELECT j.thread_id FROM native_provider_jobs j
        JOIN orchestration_v2_projection_runs r ON r.run_id=j.run_id
        WHERE j.state='queued' AND coalesce(json_extract(r.payload_json,'$.queueHeld'),0)=0
        AND NOT EXISTS(SELECT 1 FROM native_provider_rebase_waits w JOIN native_provider_jobs waiting USING(run_id)
                       WHERE waiting.thread_id=j.thread_id AND waiting.state='queued')
        AND NOT EXISTS(SELECT 1 FROM native_provider_setup_waits s WHERE s.thread_id=j.thread_id)
        AND NOT EXISTS(SELECT 1 FROM native_provider_jobs k WHERE k.thread_id=j.thread_id AND k.state='running')
        AND NOT (r.status='queued' AND EXISTS(SELECT 1 FROM orchestration_v2_projection_threads t
             WHERE t.thread_id=j.thread_id
               AND json_extract(t.payload_json,'$.handoff.state') IN ('pending','departing','departed')))
        ORDER BY j.rowid LIMIT 1";
    if db.query_row(NEXT_THREAD, [], |_| Ok(())).optional()?.is_none() {
        return Ok(None);
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(tid) = tx.query_row(NEXT_THREAD, [], |row| row.get::<_, String>(0)).optional()? else {
        return Ok(None);
    };
    let (rid, generate_title): (String, bool) = tx.query_row(
        "SELECT j.run_id,coalesce(json_extract(t.payload_json,'$.titleRegeneration.requestId')=j.run_id,0)
         FROM native_provider_jobs j JOIN orchestration_v2_projection_runs r ON r.run_id=j.run_id
         JOIN orchestration_v2_projection_threads t ON t.thread_id=j.thread_id
         WHERE j.thread_id=?1 AND j.state='queued' AND coalesce(json_extract(r.payload_json,'$.queueHeld'),0)=0
         ORDER BY (r.status='preparing') DESC, coalesce(json_extract(r.payload_json,'$.queuePosition'),r.ordinal),r.ordinal LIMIT 1",
        [&tid], |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    tx.execute(
        "UPDATE native_provider_jobs SET state='running',error=NULL WHERE run_id=?1",
        [&rid],
    )?;
    let at = now();
    projection::apply_job_model(&tx, &rid, &at)?;
    let fresh: bool = tx.query_row(
        "SELECT json_extract(payload_json,'$.freshContext') IS 1
         FROM orchestration_v2_projection_runs WHERE run_id=?1",
        [&rid], |row| row.get(0),
    )?;
    if fresh {
        tx.execute("UPDATE native_provider_threads SET native_session=NULL WHERE thread_id=?1", [&tid])?;
        if let Some(mut transfer) = fork::pending(&tx, &tid)? {
            transfer["status"] = "superseded".into();
            transfer["error"] = "Superseded by a fresh session.".into();
            merge_back::save(&tx, &mut transfer, &at, "context-transfer.updated")?;
        }
    }
    projection::status(&tx, &rid, "running", &at)?;
    tx.commit()?;
    publish_projection(&tid);
    Ok(Some((rid, tid, generate_title)))
}
struct Execution {
    result: provider_run::Completed,
    replacement: Option<Replacement>,
    /// Codex compacted its own session in place.
    compacted: bool,
}
struct Replacement {
    driver: &'static str,
    selection: Value,
    compacted: bool,
    show_reply: bool,
    transfers: Vec<(Value, Value)>,
    native_fork: Option<Value>,
}

fn force_stopped(db: &Connection, run_id: &str) -> rusqlite::Result<bool> {
    db.query_row("SELECT error IS ?2 FROM native_provider_jobs WHERE run_id=?1",
        params![run_id, control::FORCE_STOP_REASON], |row| row.get(0))
}

/// What starting an ACP Registry instance's agent needs, resolved as a turn resolves it: the
/// policy-adjusted instance, its environment, and its registry or local command.
pub(crate) fn acp_launch(
    dir: &Path,
    instance: &str,
) -> Result<(PathBuf, Vec<(String, String)>, provider_run::LocalAcpOptions)> {
    use crate::serve::provider_configuration;
    let _settings = provider_configuration::lock_settings();
    let policy = ExecutionPolicy::read(dir)?;
    let (provider, executable, item) = policy.driver(instance)?;
    if provider != Provider::LocalAcp {
        return Err("The provider instance is not an ACP Registry agent".into());
    }
    let environment = provider_configuration::environment(dir, instance, &item)?;
    let executable = provider_run::binary_on_instance_path(provider, executable, &environment)?;
    let options = provider_run::LocalAcpOptions::new(&item["config"], &json!({}))?
        .with_registry(dir, &item["config"]);
    Ok((executable, environment, options))
}

fn execute(
    dir: &Path,
    rid: &str,
    tid: &str,
    stop: &AtomicBool,
    preview: Option<&Arc<crate::serve::preview::Preview>>,
    codex: &provider_run::CodexPool,
) -> Result<Execution> {
    let db = open(dir)?;
    let writer = SqliteWriter::for_dir(dir)?;
    let (raw, mode, prompt, workspace, resume, check_worktree, attached, branch, design, ordinal, plan, output_schema, fresh, project_id, tool_overrides):
        (String, String, String, String, Option<String>, bool, bool, Option<String>, Option<String>, i64, bool, Option<Value>, bool, String, Option<String>) = db.query_row(
        "SELECT j.selection,j.mode,j.prompt,
                coalesce(json_extract(t.payload_json,'$.worktreePath'),p.workspace_root),
                CASE WHEN EXISTS(SELECT 1 FROM native_provider_fresh_sessions f WHERE f.run_id=j.run_id) THEN NULL ELSE n.native_session END,
                json_type(t.payload_json,'$.worktreePath') IS 'text'
                    AND (r.ordinal>1 OR n.native_session IS NOT NULL),
                json_type(t.payload_json,'$.workflowRun') IS 'object'
                    AND EXISTS (SELECT 1 FROM native_provider_receipts
                        WHERE request_key=json_array('browser.launch',j.thread_id)
                          AND json_extract(args,'$.launch.workspace.type')='existing_worktree'),
                json_extract(t.payload_json,'$.branch'), d.selection, r.ordinal, t.interaction_mode='plan',
                json_extract(r.payload_json,'$.outputSchema'),
                json_extract(r.payload_json,'$.freshContext') IS 1,
                j.project_id, json_extract(t.payload_json,'$.toolOverrides.mcpServers')
         FROM native_provider_jobs j
         LEFT JOIN native_provider_design d ON d.run_id=j.run_id
         JOIN native_provider_threads n ON n.thread_id=j.thread_id
         JOIN projection_projects p ON p.project_id=j.project_id
         JOIN orchestration_v2_projection_threads t ON t.thread_id=j.thread_id
         JOIN orchestration_v2_projection_runs r ON r.run_id=j.run_id
         WHERE j.run_id=?1 AND p.archived_at IS NULL AND p.deleted_at IS NULL
           AND t.archived_at IS NULL AND t.deleted_at IS NULL",
        [rid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?, r.get(10)?, r.get(11)?, r.get(12)?, r.get(13)?, r.get(14)?)),
    )?;
    let selection: Value = serde_json::from_str(&raw)?;
    let instance = selection["instanceId"].as_str().ok_or("Invalid provider")?;
    let (policy, provider, executable, item, environment, antigravity_config, local_acp) = {
        use crate::serve::provider_configuration;
        let _settings = provider_configuration::lock_settings();
        // Reread on every dispatch so a tightened policy fails jobs queued before it changed.
        let policy = ExecutionPolicy::read(dir)?;
        policy.check_mode(&mode)?;
        let (provider, executable, item) = policy.driver(instance)?;
        if plan && !matches!(provider, Provider::Codex | Provider::Claude | Provider::Cursor) {
            return Err("The selected provider does not support plan mode in the native server".into());
        }
        let environment = provider_configuration::environment(dir, instance, &item)?;
        let executable = if matches!(provider, Provider::Antigravity | Provider::Cursor)
            || (provider == Provider::Codex && crate::codex_managed::managed(&item))
        {
            executable
        } else {
            provider_run::binary_on_instance_path(provider, executable, &environment)?
        };
        let antigravity = (provider == Provider::Antigravity)
            .then(|| provider_configuration::launch_config(dir, instance, "antigravity", item["config"].clone()))
            .transpose()?;
        let local_acp = matches!(provider, Provider::LocalAcp | Provider::OpenCode)
            .then(|| {
                let config = if provider == Provider::OpenCode {
                    provider_configuration::launch_config(dir, instance, "opencode", item["config"].clone())?
                } else {
                    item["config"].clone()
                };
                provider_run::LocalAcpOptions::new(&config, &selection).map(|options| {
                    let options = options.with_registry(dir, &config);
                    if provider == Provider::LocalAcp { options.with_url_auth(dir, instance) } else { options }
                })
            }).transpose()?;
        (policy, provider, executable, item, environment, antigravity, local_acp)
    };
    // Claude reports API ids; the turn keeps the catalog slug, as in Node.
    let custom = custom_models(dir, instance);
    let reported_model = |model: &str| match provider {
        Provider::Claude => claude_reported_slug(&custom, model),
        _ => model.to_owned(),
    };
    let cfg = &policy.settings;
    // Waits out a removal of the folder; the turn then counts as live there until it ends.
    let _live = crate::workspace_lease::start(Path::new(&workspace));
    super::worktree_restore::restore(&db, dir, tid, rid, &|| !stop.load(Ordering::Acquire))?;
    // Node runs a No project folder as it is: there is no checkout there to bring up to date.
    let scratch = Path::new(&workspace)
        .parent()
        .is_some_and(|parent| crate::serve::managed_projects::is_scratch_project(dir, parent));
    if check_worktree && !scratch {
        worktree_freshness::ensure_fresh(Path::new(&workspace), branch.as_deref(), attached, stop)?;
    }
    let owner: String = db.query_row(
        "SELECT coalesce((SELECT instance FROM native_provider_owner WHERE thread_id=?1),
          (SELECT json_extract(selection,'$.instanceId') FROM native_provider_jobs
            WHERE thread_id=?1 AND state='completed' ORDER BY rowid DESC LIMIT 1),
          provider_instance_id) FROM orchestration_v2_projection_threads WHERE thread_id=?1",
        [tid], |row| row.get(0))?;
    let switching = !fresh && owner != instance;
    let input: Option<(Option<String>, bool)> = db.query_row(
        "SELECT json_extract(message.payload_json,'$.attachments'),
                json_extract(message.payload_json,'$.idleCompaction') IS 'beforeCacheExpires'
         FROM orchestration_v2_projection_runs AS run
         JOIN orchestration_v2_projection_messages AS message
           ON message.message_id=json_extract(run.payload_json,'$.userMessageId')
         WHERE run.run_id=?1 AND message.run_id=run.run_id AND message.role='user'",
        [rid], |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?;
    let (raw_attachments, timed_compaction) = input.unwrap_or_default();
    let attachments = raw_attachments.as_deref().map(serde_json::from_str::<Vec<Value>>)
        .transpose()?.unwrap_or_default();
    let design = design.filter(|_| !prompt.trim_start().starts_with('/'));
    let compact = attachments.is_empty() && prompt.trim().eq_ignore_ascii_case("/compact");
    if timed_compaction && (provider != Provider::Claude || switching || resume.is_none()) {
        return Err("The Claude session has changed since idle compaction was scheduled.".into());
    }
    // Codex compacts its own resumed session natively, as Node's adapter does.
    let portable_compact = compact && !timed_compaction
        && !(provider == Provider::Codex && resume.is_some() && !switching);
    let merge = (!fresh).then(|| merge_back::pending(&db, tid)).transpose()?.flatten().map(|transfer| {
        let handoff = merge_back::prepare(&db, &transfer, tid, rid)?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>((transfer, handoff))
    }).transpose()?;
    let fork = if fresh { None } else { fork::pending(&db, tid)? };
    if (merge.is_some() || fork.is_some()) && prompt.trim_start().starts_with('/') {
        return Err("Send an ordinary message to apply the pending handoff.".into());
    }
    let threshold = std::env::var("T3CODE_AUTO_COMPACT_TOKENS")
        .ok()
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(100_000);
    let idle_compaction = idle_compaction::mode(&cfg, instance);
    let automatic = !compact
        && (provider != Provider::Claude || idle_compaction != "off")
        && !prompt.trim_start().starts_with('/')
        && threshold > 0
        && db.query_row(
            "SELECT EXISTS(SELECT 1 FROM native_provider_context WHERE thread_id=?1 AND session=?2 AND tokens>=?3)",
            params![tid, resume, threshold],
            |row| row.get::<_, bool>(0),
        )?;
    let active_cache = Cell::new(None::<(Instant, bool)>);
    let active = || {
        if stop.load(Ordering::Acquire) {
            return false;
        }
        let now = Instant::now();
        if let Some((checked_at, was_active)) = active_cache.get()
            && now.duration_since(checked_at) < Duration::from_millis(250)
        {
            return was_active;
        }
        let is_active = db.query_row("SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runs r JOIN orchestration_v2_projection_threads t ON t.thread_id=r.thread_id JOIN projection_projects p ON p.project_id=t.project_id
        WHERE r.run_id=?1 AND r.status='running'
        AND NOT EXISTS(SELECT 1 FROM native_provider_restarts restart WHERE restart.run_id=r.run_id)
        AND t.archived_at IS NULL AND t.deleted_at IS NULL AND p.archived_at IS NULL AND p.deleted_at IS NULL)",[rid],|r|r.get::<_,bool>(0)).unwrap_or(false);
        active_cache.set(Some((now, is_active)));
        is_active
    };
    let excerpt = if ordinal == 1 && resume.is_none() && fork.is_none() && merge.is_none() && !switching {
        lean_ctx::compose(Path::new(&workspace), &prompt, &cfg["leanCtxWorkspaces"], &active)
    } else {
        None
    };
    let (mut prompt, images) = if portable_compact {
        (handoff::prepare(&db, tid, rid)?, Vec::new())
    } else if attachments.is_empty() {
        (prompt, Vec::new())
    } else {
        // A busy read should skip optional extraction without delaying the child deadline.
        db.busy_timeout(Duration::ZERO)?;
        let inputs = crate::serve::attachments::provider_inputs(dir, tid, prompt, &attachments, Some(&active));
        db.busy_timeout(DB_BUSY_TIMEOUT)?;
        inputs?
    };
    if let Some(schema) = output_schema {
        run_output::append_instructions(&mut prompt, &schema);
    }
    // The policy-adjusted instance, so launch arguments the policy strips stay stripped.
    let item = &item;
    let (executable, environment, launch_args, _runtime_lease) = if provider == Provider::Codex && crate::codex_managed::managed(item) {
        let launch = codex.managed.prepare(dir, instance, item, environment)?;
        (launch.executable, launch.environment, launch.launch_args, Some(launch.runtime_lease))
    } else {
        let args = provider_run::launch_args(provider, &item["config"], &environment, compact || mode != "full-access")?;
        (executable, environment, args, None)
    };
    let mut turn = Turn {
        provider,
        executable,
        local_acp,
        cursor: (provider == Provider::Cursor)
            .then(|| provider_run::cursor::Launch::new(dir, instance, tid, &selection, &environment))
            .transpose()?,
        launch_args,
        environment,
        cwd: PathBuf::from(workspace),
        model: Some(selection["model"].as_str().ok_or("Invalid model")?.into()),
        effort: match provider {
            Provider::Codex => super::model_option(&selection, "reasoningEffort"),
            Provider::Claude => super::model_option(&selection, "effort"),
            Provider::Fx => super::model_option(&selection, "effort"),
            // Not ported: Kiro's reasoning effort. Antigravity's thinking level rides in its launch.
            Provider::Pi => super::model_option(&selection, "thinking"),
            Provider::Muse => super::model_option(&selection, "reasoningEffort"),
            Provider::Kiro | Provider::Antigravity | Provider::LocalAcp | Provider::Cursor | Provider::OpenCode => None,
        }.map(str::to_owned),
        service_tier: (provider == Provider::Codex)
            .then(|| super::model_option(&selection, "serviceTier").map(str::to_owned)).flatten(),
        runtime_mode: if compact { "approval-required".into() } else { mode },
        plan,
        prompt,
        resume: None,
        fork_session: false,
        resume_cursor: None,
        images,
        preview_thread_id: (cfg!(unix) && !compact).then(|| tid.to_owned()),
        delivery_scope: (!compact).then(|| (dir.to_owned(), rid.into())),
        skill_state_dir: (!compact).then(|| dir.to_owned()),
        user_mcp_servers: if compact {
            Vec::new()
        } else {
            let overrides = tool_overrides.and_then(|raw| serde_json::from_str(&raw).ok()).unwrap_or(Value::Null);
            let servers = provider_run::user_mcp::resolve(dir, &crate::serve::rpc_config::effective_saved_settings(dir), Some(&project_id), &overrides);
            provider_run::user_mcp::expand_from_environment(servers)
        },
        preview: preview
            .filter(|_| !compact && policy.allows_preview())
            .map(|service| service.authorize()),
        instance: Some(instance.to_owned()),
        antigravity: antigravity_config.map(|config| provider_run::AntigravityLaunch {
            dir: dir.to_owned(),
            instance: instance.to_owned(),
            config,
            options: selection["options"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|option| {
                    Some((option["id"].as_str()?.to_owned(), option["value"].as_str()?.to_owned()))
                })
                .collect(),
        }),
    };
    if let Some(snapshot) = design {
        let selected: crate::design::DesignSelection = serde_json::from_str(&snapshot)?;
        let context = selected.context(&turn.cwd)?;
        turn.prompt = format!("{context}\n\nCurrent user request:\n{}", turn.prompt);
    }
    if provider == Provider::Claude && !compact && idle_compaction == "beforeCacheExpires"
        && !turn.launch_args.iter().any(|arg| arg == "--include-partial-messages")
    {
        turn.launch_args.push("--include-partial-messages".into());
    }
    let mut transfers = Vec::new();
    if let Some(excerpt) = excerpt {
        lean_ctx::append(&mut turn.prompt, &excerpt);
    }
    let mut native_fork = None;
    let mut historical_claude = None;
    if let Some(fork) = fork {
        if merge.is_none()
            && let Some(source) = fork::native_source(&db, &fork, tid, instance)?
        {
            turn.resume = match provider {
                Provider::Codex => provider_run::fork_codex(
                    &turn.executable,
                    &turn.cwd,
                    &turn.environment,
                    &turn.launch_args,
                    &source.session,
                    source.cursor.as_deref(),
                    active,
                )
                .map_err(|error| eprintln!("Codex native fork unavailable for {rid}: {error}"))
                .ok(),
                Provider::Claude => {
                    if let Some(cursor) = source.cursor {
                        turn.resume = Some(source.session.clone());
                        turn.fork_session = true;
                        turn.resume_cursor = Some(cursor);
                        match provider_run::run_exec(&turn, active, |_| Ok(())) {
                            Ok(result) => historical_claude = Some(result),
                            Err(error)
                                if matches!(
                                    error.as_str(),
                                    provider_run::FORK_CURSOR_UNAVAILABLE
                                        | provider_run::CONVERSATION_LOST
                                ) => {}
                            Err(error) => return Err(error.into()),
                        }
                        turn.resume_cursor = None;
                        historical_claude.as_ref().map(|_| source.session)
                    } else {
                        Some(source.session)
                    }
                }
                // Not ported: native forks over ACP (`session/fork` at a prompt); the fork hands
                // over the transcript instead.
                Provider::Kiro | Provider::Fx | Provider::Antigravity | Provider::LocalAcp | Provider::Cursor | Provider::OpenCode | Provider::Pi | Provider::Muse => None,
            };
        }
        if turn.resume.is_some() {
            native_fork = Some(fork);
        } else {
            let mut handoff = handoff::bootstrap_context(&db, tid, rid)?
                .ok_or("Could not prepare the pending fork handoff")?;
            handoff["transferId"] = fork["id"].clone();
            if let Some(provider_thread) = fork["sourcePoint"]["providerThreadId"].as_str() {
                handoff["fromProviderThreadIds"] = json!([provider_thread]);
            }
            let mut context = handoff["summaryText"].as_str().ok_or("Missing fork context")?.to_owned();
            transfers.push((fork, handoff));
            if let Some((transfer, handoff)) = merge {
                context.push_str("\n\n");
                context.push_str(handoff["summaryText"].as_str().ok_or("Missing merge-back context")?);
                transfers.push((transfer, handoff));
            }
            turn.prompt = format!("{context}\n\nCurrent user request:\n{}", turn.prompt);
        }
    } else if !compact && (automatic || switching || merge.is_some()) {
        let mut context = handoff::provider_context_optional(&db, tid, rid)?.unwrap_or_default();
        if let Some((transfer, handoff)) = merge {
            context.push_str("\n\n");
            context.push_str(handoff["summaryText"].as_str().ok_or("Missing merge-back context")?);
            transfers.push((transfer, handoff));
        }
        if !context.is_empty() {
            turn.prompt = format!("{context}\n\nCurrent user request:\n{}", turn.prompt);
        }
    } else if !compact && !fresh && resume.is_none() && !turn.prompt.trim_start().starts_with('/') {
        if let Some(context) = handoff::bootstrap_context(&db, tid, rid)? {
            let context = context["summaryText"].as_str().ok_or("Missing handoff context")?;
            turn.prompt = format!("{context}\n\nCurrent user request:\n{}", turn.prompt);
        }
    }
    turn.fork_session = native_fork.is_some() && provider == Provider::Claude;
    if turn.resume.is_none() && !(portable_compact || automatic || switching || !transfers.is_empty()) {
        turn.resume = resume.clone();
        if provider == Provider::Claude && turn.resume.is_some() && !timed_compaction {
            turn.resume_cursor = db.query_row(
                "SELECT cursor FROM native_provider_resume_cursors WHERE thread_id=?1 AND session=?2",
                params![tid, turn.resume],
                |row| row.get(0),
            ).optional()?;
        }
    }
    if portable_compact || automatic || switching || !transfers.is_empty() || native_fork.is_some() {
        // Keep the original session until the replacement and its run commit together.
        // Show the work while it runs; the session and the reply commit with the run.
        let mut native: Option<provider_turn::Native> = None;
        let result = match historical_claude {
            Some(result) => result,
            None => provider_run::run_exec(&turn, active, |event| {
                let mut apply = || -> Result<()> {
                    let rid_owned = rid.to_owned();
                    let instance_owned = instance.to_owned();
                    let started_native = match event {
                        provider_run::Event::Started(session) => {
                            if native.is_none() {
                                let session = session.clone();
                                writer.write(move |tx| {
                                    if force_stopped(tx, &rid_owned)? { return Ok(None); }
                                    Ok(Some(provider_turn::start(tx, &rid_owned, provider, &instance_owned, &session, &now())?))
                                })?
                            } else {
                                None
                            }
                        }
                        provider_run::Event::Model(model) => {
                            if let Some(native_ref) = native.clone() {
                                let model = reported_model(model);
                                writer.write(move |tx| {
                                    if !force_stopped(tx, &rid_owned)? {
                                        provider_turn::model(tx, &rid_owned, &native_ref, &model, &now())?;
                                    }
                                    Ok(())
                                })?;
                            }
                            None
                        }
                        provider_run::Event::Item(item) => {
                            if let Some(native_ref) = native.clone() {
                                let item = item.clone();
                                writer.write(move |tx| {
                                    if !force_stopped(tx, &rid_owned)? {
                                        provider_turn::item(tx, &rid_owned, &native_ref, &item, &now())?;
                                    }
                                    Ok(())
                                })?;
                            }
                            None
                        }
                        provider_run::Event::Subagent(change) => {
                            if let Some(native_ref) = native.clone() {
                                let change = change.clone();
                                writer.write(move |tx| {
                                    if !force_stopped(tx, &rid_owned)? {
                                        native_subagent::apply(tx, &rid_owned, &native_ref, &change, &now())?;
                                    }
                                    Ok(())
                                })?;
                            }
                            None
                        }
                        provider_run::Event::AssistantText(_) | provider_run::Event::AssistantOutput { .. }
                        | provider_run::Event::Request { .. } | provider_run::Event::SteerFinished { .. } => None,
                    };
                    if let Some(started) = started_native {
                        native = Some(started);
                    }
                    publish_projection(tid);
                    Ok(())
                };
                let is_progress = matches!(event, provider_run::Event::Item(item) if item["type"] != "run_boundary");
                // Boundaries are required for rollback; other items only show progress.
                let result = if is_progress {
                    apply()
                } else {
                    retry_busy(stop, &mut apply)
                };
                match result {
                    Err(error) if !is_progress => Err(error.to_string()),
                    _ => Ok(()),
                }
            })?,
        };
        if turn.fork_session && turn.resume.as_deref() == Some(result.session_id.as_str()) {
            return Err("Claude returned the source session instead of its fork".into());
        }
        if !switching && resume.as_deref() == Some(result.session_id.as_str()) {
            return Err("Provider returned the existing session during a portable handoff".into());
        }
        let driver = provider.driver();
        return Ok(Execution {
            result,
            replacement: Some(Replacement {
                driver,
                selection,
                compacted: compact || automatic,
                show_reply: !compact,
                transfers,
                native_fork,
            }),
            compacted: false,
        });
    }
    let mut seen = String::new();
    let mut native: Option<provider_turn::Native> = None;
    let mut assistant_messages = std::collections::HashMap::<String, String>::new();
    let response = |id: &str| interactive::poll(&db, rid, id).map_err(|error| error.to_string());
    // Direct steers and promoted queued messages share the transport's one in-flight slot.
    let steer = || -> std::result::Result<Option<provider_run::Steer>, String> {
        let next = (|| -> Result<Option<provider_run::Steer>> {
            let row: Option<(String, String, String)> = db.query_row(
                "SELECT s.message_id,s.prompt,m.payload_json FROM native_provider_steers s
                 JOIN orchestration_v2_projection_messages m USING(message_id)
                 JOIN orchestration_v2_projection_runs r ON r.run_id=s.run_id
                 WHERE s.run_id=?1 AND r.status='running' AND s.rejected=0
                   AND NOT EXISTS(SELECT 1 FROM native_provider_restarts restart WHERE restart.run_id=r.run_id)
                 ORDER BY s.rowid LIMIT 1",
                [rid], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            ).optional()?;
            let row = match row {
                Some(row) => Some(row),
                None => queue_steer::next(&db, rid)?,
            };
            let Some((id, prompt, raw)) = row else { return Ok(None) };
            let message: Value = serde_json::from_str(&raw)?;
            let attachments = message["attachments"].as_array().map_or(&[][..], Vec::as_slice);
            let (prompt, images) = provider_inputs(dir, tid, prompt, attachments, None)?;
            let mut input = Vec::new();
            if !prompt.trim().is_empty() {
                input.push(json!({"type":"text","text":prompt,"text_elements":[]}));
            }
            input.extend(images.into_iter().map(|path| json!({"type":"localImage","path":path})));
            Ok(Some((id, input)))
        })();
        next.map_err(|error| error.to_string())
    };
    let result = provider_run::run(&turn, (codex, instance, tid, ordinal), active, || {
        force_stopped(&db, rid).unwrap_or(false)
    }, response, steer, |event| {
        let mut apply = || -> Result<()> {
            let rid_owned = rid.to_owned();
            let tid_owned = tid.to_owned();
            let instance_owned = instance.to_owned();
            match event {
                provider_run::Event::Started(session) => {
                    let session = session.clone();
                    let need_native = native.is_none();
                    let started_native = writer.write(move |tx| {
                        if force_stopped(tx, &rid_owned)? { return Ok(None); }
                        tx.execute(
                            "UPDATE native_provider_threads SET native_session=?1 WHERE thread_id=?2",
                            params![session, tid_owned],
                        )?;
                        save_owner(tx, &tid_owned, &instance_owned)?;
                        if need_native {
                            Ok(Some(provider_turn::start(tx, &rid_owned, provider, &instance_owned, &session, &now())?))
                        } else {
                            Ok(None)
                        }
                    })?;
                    if let Some(started) = started_native {
                        native = Some(started);
                    }
                }
                provider_run::Event::AssistantText(text) => {
                    let text = text.clone();
                    let native_ref = native.clone();
                    writer.write(move |tx| {
                        if force_stopped(tx, &rid_owned)? { return Ok(()); }
                        if let (Some(mid), Some(native_ref)) = (save_response(tx, &tid_owned, &rid_owned, &text)?, &native_ref) {
                            provider_turn::claim(tx, native_ref, &mid, &now())?;
                        }
                        Ok(())
                    })?;
                }
                provider_run::Event::AssistantOutput { id: native_id, text, streaming } => {
                    let text = text.clone();
                    let streaming = *streaming;
                    let existing_mid = assistant_messages.get(native_id).cloned();
                    let native_ref = native.clone();
                    let inserted_mid = writer.write(move |tx| {
                        let mut inserted = None;
                        if tx.query_row("SELECT status='running' FROM orchestration_v2_projection_runs WHERE run_id=?1",
                            [&rid_owned], |row| row.get::<_, bool>(0)).optional()? == Some(true)
                        {
                            let at = now();
                            if let Some(mid) = existing_mid {
                                projection::update_assistant(tx, &tid_owned, &rid_owned, &mid, &text, streaming, &at)?;
                            } else if !text.is_empty() {
                                let mid = id();
                                projection::message_state(tx, &tid_owned, &rid_owned, &mid, "assistant", "provider", &text, &[], None, None, &at, streaming, None, None, None)?;
                                if let Some(native_ref) = &native_ref {
                                    provider_turn::claim(tx, native_ref, &mid, &at)?;
                                }
                                inserted = Some(mid);
                            }
                        }
                        Ok(inserted)
                    })?;
                    if let Some(mid) = inserted_mid {
                        assistant_messages.insert(native_id.clone(), mid);
                    }
                }
                provider_run::Event::SteerFinished { id: steer_id, error } => {
                    let steer_id = steer_id.clone();
                    let accepted = error.is_none();
                    let native_ref = native.clone();
                    writer.write(move |tx| {
                        if force_stopped(tx, &rid_owned)? { return Ok(()); }
                        let direct: bool = tx.query_row(
                            "SELECT EXISTS(SELECT 1 FROM native_provider_steers WHERE message_id=?1 AND run_id=?2)",
                            params![steer_id, rid_owned], |row| row.get(0),
                        )?;
                        if !direct {
                            return queue_steer::finish(tx, &tid_owned, &rid_owned, &steer_id, accepted);
                        }
                        let at = now();
                        if !accepted {
                            tx.execute("UPDATE native_provider_steers SET rejected=1 WHERE message_id=?1 AND run_id=?2",
                                params![steer_id, rid_owned])?;
                        } else {
                            control::steer_finished(tx, &tid_owned, &rid_owned, &steer_id, "completed", &at)?;
                            if let Some(native_ref) = &native_ref {
                                provider_turn::claim(tx, native_ref, &steer_id, &at)?;
                            }
                        }
                        Ok(())
                    })?;
                }
                provider_run::Event::Request { id: request_id, kind, params } => {
                    let native_ref = native.clone().ok_or("Codex requested input before starting")?;
                    let request_id = request_id.clone();
                    let kind = *kind;
                    let params = params.clone();
                    writer.write(move |tx| {
                        if !force_stopped(tx, &rid_owned)? {
                            provider_turn::request(tx, &tid_owned, &rid_owned, &native_ref, &request_id, kind, &params, &now())?;
                        }
                        Ok(())
                    })?;
                }
                provider_run::Event::Model(model) => {
                    if let Some(native_ref) = native.clone() {
                        let model = reported_model(model);
                        writer.write(move |tx| {
                            if !force_stopped(tx, &rid_owned)? {
                                provider_turn::model(tx, &rid_owned, &native_ref, &model, &now())?;
                            }
                            Ok(())
                        })?;
                    }
                }
                provider_run::Event::Subagent(change) => {
                    if let Some(native_ref) = native.clone() {
                        let change = change.clone();
                        writer.write(move |tx| {
                            if !force_stopped(tx, &rid_owned)? {
                                native_subagent::apply(tx, &rid_owned, &native_ref, &change, &now())?;
                            }
                            Ok(())
                        })?;
                    }
                }
                provider_run::Event::Item(item) => {
                    if let Some(native_ref) = native.clone() {
                        let item = item.clone();
                        writer.write(move |tx| {
                            if !force_stopped(tx, &rid_owned)? {
                                provider_turn::item(tx, &rid_owned, &native_ref, &item, &now())?;
                            }
                            Ok(())
                        })?;
                    }
                }
            }
            publish_projection(tid);
            Ok(())
        };
        let is_progress = matches!(event, provider_run::Event::Item(item) if item["type"] != "run_boundary")
            || matches!(event, provider_run::Event::AssistantOutput { streaming: true, .. });
        // Boundaries are required for rollback; other items and streaming output only show progress.
        let write_result = if is_progress {
            apply()
        } else {
            retry_busy(stop, &mut apply)
        };
        match write_result {
            Err(error) if !is_progress => return Err(error.to_string()),
            _ => {}
        }
        if let provider_run::Event::AssistantText(text) | provider_run::Event::AssistantOutput { text, .. } = event {
            seen = text.clone();
        }
        Ok(())
    });
    if result.as_ref().is_err_and(|error| error == provider_run::CONVERSATION_LOST) {
        if turn.resume_cursor.is_some() {
            return Err("Claude no longer has the session for the selected checkpoint".into());
        }
        let tid_owned = tid.to_owned();
        retry_busy(stop, || {
            let tid_owned = tid_owned.clone();
            writer.write(move |tx| {
                tx.execute("UPDATE native_provider_threads SET native_session=NULL WHERE thread_id=?1", [tid_owned])?;
                Ok(())
            })
        })?;
    }
    let result = result?;
    if !result.text.trim().is_empty() && seen.is_empty() && assistant_messages.is_empty() {
        let tid_owned = tid.to_owned();
        let rid_owned = rid.to_owned();
        let text = result.text.clone();
        retry_busy(stop, || {
            let tid_owned = tid_owned.clone();
            let rid_owned = rid_owned.clone();
            let text = text.clone();
            writer.write(move |tx| {
                save_response(tx, &tid_owned, &rid_owned, &text)?;
                Ok(())
            })
        })?;
        publish_projection(tid);
    }
    Ok(Execution {
        result,
        replacement: None,
        compacted: compact && provider == Provider::Codex,
    })
}

fn save_owner(tx: &Transaction, tid: &str, instance: &str) -> Result<()> {
    tx.execute("INSERT INTO native_provider_owner(thread_id,instance) VALUES (?1,?2)
      ON CONFLICT(thread_id) DO UPDATE SET instance=excluded.instance", params![tid,instance])?;
    Ok(())
}

fn save_context(tx: &Transaction, tid: &str, result: &provider_run::Completed) -> Result<()> {
    if let Some(tokens) = result.context_tokens.and_then(|value| i64::try_from(value).ok()) {
        tx.execute(
            "INSERT INTO native_provider_context(thread_id,session,tokens) VALUES (?1,?2,?3)
             ON CONFLICT(thread_id) DO UPDATE SET session=excluded.session,tokens=excluded.tokens",
            params![tid, result.session_id, tokens],
        )?;
    } else {
        tx.execute("DELETE FROM native_provider_context WHERE thread_id=?1", [tid])?;
    }
    Ok(())
}
fn save_response(tx: &Transaction, tid: &str, rid: &str, text: &str) -> Result<Option<String>> {
    if tx.query_row("SELECT status='running' FROM orchestration_v2_projection_runs WHERE run_id=?1",
        [rid], |row| row.get::<_, bool>(0)).optional()? != Some(true) {
        return Ok(None);
    }
    let mid = id();
    projection::message(tx, tid, rid, &mid, "assistant", "provider", text, &[], None, None, None, &now())?;
    Ok(Some(mid))
}

fn end(
    tx: &Transaction,
    rid: &str,
    status: &str,
    error: Option<&str>,
    execution: Option<&Execution>,
    capture: Option<&checkpoint::Capture>,
    rebase: Option<&RebaseWait>,
    allow_restart: bool,
) -> Result<()> {
    let at = now();
    let run: Option<(String, Option<String>)> = tx
        .query_row(
            "SELECT status,json_extract(payload_json,'$.startedAt') FROM orchestration_v2_projection_runs WHERE run_id=?1",
            [rid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let current = run.as_ref().map(|(status, _)| status.as_str());
    let (status, error) = if current == Some("interrupted") {
        ("interrupted", None)
    } else {
        (status, error)
    };
    let changed = tx.execute(
        "UPDATE native_provider_jobs SET state=?1,error=?2 WHERE run_id=?3 AND state='running'",
        params![status, error, rid],
    )?;
    if changed != 1 {
        return Ok(());
    }
    let open_messages = tx.prepare(
        "SELECT thread_id,message_id,json_extract(payload_json,'$.text')
         FROM orchestration_v2_projection_messages WHERE run_id=?1 AND streaming=1",
    )?.query_map([rid], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (tid, mid, text) in open_messages {
        projection::update_assistant(tx, &tid, rid, &mid, &text, false, &at)?;
    }
    let started_at = run.as_ref().and_then(|(_, start)| start.as_deref());
    let completed_at = execution.filter(|_| status == "completed")
        .and_then(|execution| execution.result.completed_at.as_deref())
        .zip(started_at)
        // Codex reports whole seconds, so a quick turn can round down before its start.
        .filter(|(end, start)| end.get(..19) >= start.get(..19) && *end <= at.as_str())
        .map(|(end, start)| end.max(start))
        .unwrap_or(&at);
    // A stopped run is already terminal; its attempt, provider turn and open items still end.
    let tid: String = tx.query_row(
        "SELECT thread_id FROM native_provider_jobs WHERE run_id=?1",
        [rid], |row| row.get(0),
    )?;
    interactive::cancel(tx, &tid, rid, completed_at)?;
    if current == Some("interrupted") {
        control::interrupt_result(tx, rid, completed_at)?;
        for text in control::cancel_steers(tx, &tid, rid, completed_at)? {
            notice(tx, rid, &format!("The agent did not confirm reading your steer before Stop. It may not have been delivered. Resend it if needed: {text:?}"), completed_at)?;
        }
    } else {
        control::recover_steers(tx, &tid, rid, completed_at)?;
    }
    let restart: Option<(String, String, String)> = tx.query_row(
        "DELETE FROM native_provider_restarts WHERE run_id=?1 RETURNING message_id,prompt,selection",
        [rid], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).optional()?;
    if allow_restart && current == Some("running") && let Some((mid, prompt, selection)) = restart {
        provider_turn::end(tx, rid, "superseded", completed_at, None)?;
        let raw: String = tx.query_row(
            "UPDATE orchestration_v2_projection_runs SET payload_json=json_set(payload_json,
                '$.userMessageId',?2,'$.activeAttemptId',NULL,'$.modelSelection',json(?3))
             WHERE run_id=?1 RETURNING payload_json",
            params![rid, mid, selection], |row| row.get(0),
        )?;
        projection::event(tx, &tid, Some(rid), "run.updated", &serde_json::from_str(&raw)?, &at)?;
        tx.execute("UPDATE native_provider_jobs SET state='queued',error=NULL,prompt=?2,selection=?3 WHERE run_id=?1",
            params![rid, prompt, selection])?;
        tx.execute("DELETE FROM native_provider_fresh_sessions WHERE run_id=?1", [rid])?;
        // Messages parked on this run wait for the replacement turn.
        return projection::status(tx, rid, "preparing", &at);
    }
    tx.execute("DELETE FROM native_queued_steers WHERE target_run_id=?1", [rid])?;
    let cache_usage = execution.filter(|_| status == "completed").and_then(|execution| {
        let result = &execution.result;
        let tokens = result.context_tokens?;
        let expires = chrono::DateTime::<chrono::Utc>::from(result.prompt_cache_expires_at?)
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        Some(json!({"usedTokens":tokens,"maxTokens":null,"promptCacheExpiresAt":expires,"updatedAt":completed_at}))
    });
    provider_turn::end(tx, rid, status, completed_at, cache_usage.as_ref())?;
    if current != Some("running") {
        return Ok(());
    }
    if status == "queued" && let Some(rebase) = rebase {
        tx.execute(
            "INSERT INTO native_provider_rebase_waits(run_id,details) VALUES(?1,?2)",
            params![rid, serde_json::to_string(rebase)?],
        )?;
    }
    if let Some(execution) = execution.filter(|_| status == "completed") {
        let result = &execution.result;
        let tid: String = tx.query_row(
            "SELECT thread_id FROM native_provider_jobs WHERE run_id=?1",
            [rid],
            |row| row.get(0),
        )?;
        tx.execute(
            "UPDATE native_provider_threads SET native_session=?1 WHERE thread_id=?2",
            params![result.session_id, tid],
        )?;
        save_context(tx, &tid, result)?;
        tx.execute("DELETE FROM native_provider_resume_cursors WHERE thread_id=?1", [&tid])?;
        checkpoint::record_boundary(tx, rid, result)?;
        if let Some(replacement) = &execution.replacement {
            let instance = replacement.selection["instanceId"].as_str().ok_or("Missing provider instance")?;
            let provider = Provider::from_driver(replacement.driver).ok_or("Unknown provider driver")?;
            projection::select_model(tx, &tid, &replacement.selection, provider, &at)?;
            save_owner(tx, &tid, instance)?;
            if replacement.compacted {
                projection::compacted(tx, &tid, rid, replacement.driver, "Started a fresh session with retained conversation history.", &at)?;
            }
            for (transfer, handoff) in &replacement.transfers {
                merge_back::consume(tx, transfer.clone(), handoff.clone(), &result.session_id, instance, &at)?;
            }
            if let Some(transfer) = &replacement.native_fork {
                fork::consume_native(tx, transfer.clone(), rid, &result.session_id, instance, replacement.driver, &at)?;
            }
            if replacement.show_reply && !result.text.trim().is_empty() {
                save_response(tx, &tid, rid, &result.text)?;
            }
        } else if execution.compacted {
            projection::compacted(tx, &tid, rid, "codex", "Context compacted", &at)?;
        }
    }
    if let Some(capture) = capture.filter(|_| status == "completed") {
        checkpoint::record(tx, rid, capture, &at)?;
    }
    projection::status(tx, rid, status, completed_at)?;
    if let Some(error) = error {
        notice(tx, rid, error, &at)?;
    }
    Ok(())
}

pub(super) fn notice(tx: &Transaction, rid: &str, error: &str, at: &str) -> Result<()> {
    let tid: String = tx.query_row(
        "SELECT thread_id FROM native_provider_jobs WHERE run_id=?1",
        [rid],
        |r| r.get(0),
    )?;
    let ordinal: i64 = tx.query_row(
        "SELECT coalesce(max(ordinal),0)+1 FROM orchestration_v2_projection_turn_items WHERE thread_id=?1",
        [&tid],
        |r| r.get(0),
    )?;
    let item = id();
    let payload = json!({"id":item,"threadId":tid,"runId":rid,"nodeId":format!("node:{rid}"),"providerThreadId":null,"providerTurnId":null,
            "nativeItemRef":null,"parentItemId":null,"ordinal":ordinal,"status":"completed","title":null,"startedAt":at,"completedAt":at,"updatedAt":at,"type":"system_notice","message":error});
    tx.execute("INSERT INTO orchestration_v2_projection_turn_items(turn_item_id,thread_id,run_id,node_id,ordinal,type,status,updated_at,payload_json) VALUES (?1,?2,?3,?4,?5,'system_notice','completed',?6,?7)",params![item,tid,rid,format!("node:{rid}"),ordinal,at,payload.to_string()])?;
    projection::event(tx, &tid, Some(rid), "turn-item.updated", &payload, at)
}

#[cfg(test)]
mod boundary_tests {
    use super::*;

    #[test]
    fn grok_boundary_write_failures_are_required_in_both_event_sinks() {
        crate::provider_run::cursor::signin::tests::fake_worker();
        for switching in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let dir = home.path();
            crate::migrations::startup::standalone(&dir.join("statev2.sqlite"), |_| Ok(())).unwrap();
            let _workers = prepare(dir, None).unwrap();
            fs::write(dir.join("environment-id"), "environment").unwrap();
            fs::write(dir.join("settings.json"), json!({"providerInstances":{
                "grok":{"driver":"cursor","enabled":true,
                    "environment":[{"name":"CURSOR_API_KEY","value":"test-key","sensitive":false}]}}}).to_string()).unwrap();
            let mut db = open(dir).unwrap();
            let tx = db.transaction().unwrap();
            let at = now();
            let selection = json!({"instanceId":"grok","model":"auto","options":[]});
            tx.execute("INSERT INTO projection_projects(project_id,title,workspace_root,scripts_json,created_at,updated_at,tracked_folders_json)
                VALUES('project','Project',?1,'[]',?2,?2,'[]')", params![dir.to_str(), at]).unwrap();
            projection::create_thread(&tx, "thread", "project", "Thread", &selection, "cursor",
                "full-access", "default", "web", None, None, None, None, &at).unwrap();
            projection::create_run(&tx, "thread", "run", "message", &selection, "cursor", "running",
                false, None, &at).unwrap();
            tx.execute("INSERT INTO native_provider_threads VALUES('thread',NULL)", []).unwrap();
            tx.execute("INSERT INTO native_provider_owner VALUES('thread',?1)",
                [if switching { "previous" } else { "grok" }]).unwrap();
            tx.execute("INSERT INTO native_provider_jobs(run_id,thread_id,project_id,selection,mode,prompt,state)
                VALUES('run','thread','project',?1,'full-access','go','running')", [selection.to_string()]).unwrap();
            tx.execute_batch("CREATE TRIGGER reject_boundary BEFORE INSERT ON native_provider_boundaries
                BEGIN SELECT RAISE(ABORT,'boundary write failed'); END;").unwrap();
            tx.commit().unwrap();
            let result = execute(dir, "run", "thread", &AtomicBool::new(false), None, &provider_run::CodexPool::default());
            let error = result.err().expect("the boundary write must fail the turn");
            assert!(error.to_string().contains("boundary write failed"), "{error}; switching={switching}");
        }
    }
}

#[cfg(test)]
mod stop_row_tests {
    use super::*;

    fn signals(db: &rusqlite::Connection, run: &str) -> Vec<(String, String, String, Option<String>, String)> {
        db.prepare(
            "SELECT type,status,json_extract(payload_json,'$.title'),json_extract(payload_json,'$.parentItemId'),
                json_extract(payload_json,'$.message')
             FROM orchestration_v2_projection_turn_items WHERE run_id=?1 AND type LIKE 'run_interrupt_%' ORDER BY ordinal",
        )
        .unwrap()
        .query_map([run], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    }

    #[test]
    fn a_stopped_run_shows_its_stop_row_with_the_reason() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        crate::migrations::startup::standalone(&dir.join("statev2.sqlite"), |_| Ok(())).unwrap();
        let _workers = prepare(dir, None).unwrap();
        let mut db = open(dir).unwrap();
        let at = now();
        let tx = db.transaction().unwrap();
        tx.execute("INSERT INTO projection_projects(project_id,title,workspace_root,scripts_json,created_at,updated_at,tracked_folders_json)
            VALUES('project','Project',?1,'[]',?2,?2,'[]')", params![dir.to_str(), at]).unwrap();
        let selection = json!({"instanceId":"codex","model":"gpt-5","options":[]});
        for (thread, status, job) in [("running", "running", "running"), ("unstarted", "preparing", "queued")] {
            projection::create_thread(
                &tx, thread, "project", "Thread", &selection, "codex", "approval-required",
                "default", "web", None, None, None, None, &at,
            )
            .unwrap();
            projection::create_run(&tx, thread, thread, &format!("{thread}-message"), &selection, "codex", status, false, None, &at)
                .unwrap();
            tx.execute(
                "INSERT INTO native_provider_jobs(run_id,thread_id,project_id,selection,mode,prompt,state)
                 VALUES(?1,?1,'project','{}','default','go',?2)",
                params![thread, job],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        for run in ["running", "unstarted"] {
            control::dispatch(
                dir,
                &json!({"type":"run.interrupt","commandId":format!("stop-{run}"),"threadId":run,"runId":run,"reason":"Not this way"}),
                || true,
            )
            .unwrap();
        }

        let request = |_run: &str| {
            ("run_interrupt_request".to_owned(), "completed".to_owned(), "Interrupt requested".to_owned(), None, "Not this way".to_owned())
        };
        let result = |run: &str| {
            (
                "run_interrupt_result".to_owned(),
                "interrupted".to_owned(),
                "Interrupted".to_owned(),
                Some(format!("turn-item:run:{run}:signal:interrupt-request")),
                "Not this way".to_owned(),
            )
        };
        // A run the provider never started ends at Stop; a running turn ends when its provider stops.
        assert_eq!(signals(&db, "unstarted"), [request("unstarted"), result("unstarted")]);
        assert_eq!(signals(&db, "running"), [request("running")]);

        let tx = db.transaction().unwrap();
        end(&tx, "running", "interrupted", None, None, None, None, false).unwrap();
        tx.commit().unwrap();
        assert_eq!(signals(&db, "running"), [request("running"), result("running")]);
    }
}

#[cfg(test)]
mod moving_tests {
    use super::*;

    #[test]
    fn a_thread_waiting_to_move_starts_no_queued_run() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        crate::migrations::startup::standalone(&dir.join("statev2.sqlite"), |_| Ok(())).unwrap();
        let _workers = prepare(dir, None).unwrap();
        let mut db = open(dir).unwrap();
        let tx = db.transaction().unwrap();
        let selection = json!({"instanceId":"codex","model":"gpt-5"});
        let at = now();
        projection::create_thread(
            &tx, "thread", "project", "Thread", &selection, "codex", "approval-required",
            "default", "web", None, None, None, None, &at,
        )
        .unwrap();
        projection::create_run(
            &tx, "thread", "run", "message", &selection, "codex", "queued", false, None, &at,
        )
        .unwrap();
        tx.execute_batch(
            "INSERT INTO native_provider_jobs(run_id,thread_id,project_id,selection,mode,prompt,state)
               VALUES('run','thread','project','{\"instanceId\":\"codex\",\"model\":\"gpt-5\"}','approval-required','p','queued');
             UPDATE orchestration_v2_projection_threads
               SET payload_json=json_set(payload_json,'$.handoff',json('{\"state\":\"pending\"}'));",
        )
        .unwrap();
        tx.commit().unwrap();
        assert!(take(dir).unwrap().is_none());
        db.execute(
            "UPDATE orchestration_v2_projection_threads SET payload_json=json_remove(payload_json,'$.handoff')",
            [],
        )
        .unwrap();
        assert_eq!(take(dir).unwrap().unwrap().0, "run");
    }
}
