//! Firing automations on their schedule, as Node's `ScheduledTaskService` does for the "scheduled"
//! trigger: `runDueTasks` and `runTask`, recovery of runs a restart interrupted, and following
//! each dispatched run to its outcome. The table is shared with Node, so each write keeps its
//! guards. Subscribers see the changes on their next poll of the table.

use super::TaskError;
use super::schedule::{self, Schedule, iso, parse_iso};
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, TransactionBehavior, params};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    panic::AssertUnwindSafe,
    path::Path,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant, SystemTime},
};

static SCHEDULED_LOAD_GATE: LazyLock<Mutex<crate::auto_router::LoadGate>> =
    LazyLock::new(|| Mutex::new(crate::auto_router::LoadGate::new(Duration::from_secs(45))));

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

const HELD_OCCURRENCE_ERROR: &str = "A previous occurrence is held in the thread queue. Resume or remove it to run this task again.";
const MISSED_RUN_ERROR: &str =
    "Missed a scheduled run because the server was not running at that time.";
const INTERRUPTED_RUN_ERROR: &str = "Run was interrupted by a server restart.";
/// The run is already out when it is recorded, so a busy database gets a few more chances.
const RECORD_ATTEMPTS: u32 = 4;
/// Node waits this long for a dispatched run to finish before it stops following it.
const OUTCOME_WAIT: chrono::Duration = chrono::Duration::hours(24);
const COLUMNS: &str = "task_id,title,prompt,enabled,schedule_json,project_id,thread_id,thread_mode,
    workspace_strategy_json,model_selection_json,runtime_mode,interaction_mode,created_by,
    creation_source,created_at,next_run_at,last_run_at,last_run_status,last_run_error";

/// The columns a run reads, decoded as Node's `decodeRow` does.
#[derive(Clone)]
pub(super) struct Task {
    pub(super) id: String,
    title: String,
    pub(super) prompt: String,
    enabled: bool,
    schedule: Schedule,
    project_id: String,
    thread_id: Option<String>,
    /// Node's `scheduledTaskThreadMode`: a row saved before modes existed follows its thread.
    thread_mode: String,
    workspace_strategy: Value,
    model_selection: Value,
    runtime_mode: String,
    interaction_mode: String,
    created_by: String,
    creation_source: String,
    created_at: String,
    next_run_at: Option<String>,
    last_run_at: Option<String>,
    last_run_status: String,
    last_run_error: Option<String>,
}

impl Task {
    fn decode(row: &Row) -> Result<Self> {
        let schedule: Value = row.get(4)?;
        let thread_id: Option<String> = row.get(6)?;
        let thread_mode = row.get::<_, Option<String>>(7)?.unwrap_or_else(|| {
            if thread_id.is_none() {
                "new_thread"
            } else {
                "continue"
            }
            .to_owned()
        });
        if !matches!(
            thread_mode.as_str(),
            "new_thread" | "continue" | "fresh_session"
        ) {
            return Err(format!("Unknown thread mode {thread_mode}").into());
        }
        Ok(Self {
            id: row.get(0)?,
            title: row.get(1)?,
            prompt: row.get(2)?,
            enabled: row.get::<_, i64>(3)? == 1,
            schedule: Schedule::parse(&schedule).ok_or("Could not decode the schedule")?,
            project_id: row.get(5)?,
            thread_id,
            thread_mode,
            workspace_strategy: row.get(8)?,
            model_selection: row.get(9)?,
            runtime_mode: row.get(10)?,
            interaction_mode: row.get(11)?,
            created_by: row.get(12)?,
            creation_source: row.get(13)?,
            created_at: row.get(14)?,
            next_run_at: row.get(15)?,
            last_run_at: row.get(16)?,
            last_run_status: row.get(17)?,
            last_run_error: row.get(18)?,
        })
    }
}

/// What starts a run. A manual run ignores `enabled` and `next_run_at`, as Node's `runNow` does, and
/// is refused rather than skipped while the task already runs.
#[derive(Clone, Copy)]
enum Trigger<'a> {
    /// Due at this slot.
    Scheduled(DateTime<Utc>),
    Manual,
    /// A webhook delivery, with the prompt its request filled in.
    Webhook(&'a WebhookRun<'a>),
}

impl Trigger<'_> {
    fn name(self) -> &'static str {
        match self {
            Self::Scheduled(_) => "scheduled",
            Self::Manual => "manual",
            Self::Webhook(_) => "webhook",
        }
    }
}

/// One webhook delivery's run, as Node's `runTask` receives it. The run reports back through the
/// cells: whether the dispatch went out, and whether it failed to.
pub(super) struct WebhookRun<'a> {
    pub(super) delivery_id: &'a str,
    pub(super) prompt: &'a str,
    /// The creation time of the task the delivery was accepted for.
    pub(super) created_at: &'a str,
    pub(super) policy_block: Option<&'a str>,
    pub(super) dispatched: std::cell::Cell<bool>,
    pub(super) dispatch_failed: std::cell::Cell<bool>,
}

/// A delivery that cannot run because its task changed after it was accepted.
#[derive(Debug)]
pub(super) struct Skipped(pub(super) String);

impl std::fmt::Display for Skipped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Skipped {}

/// The ids one firing is dispatched under; a replay of the same firing finds the same run.
pub(super) struct Fire {
    pub(super) command_id: String,
    pub(super) message_id: String,
}

pub(super) struct Context<'a> {
    pub(super) zone: Tz,
    pub(super) now: &'a dyn Fn() -> DateTime<Utc>,
    /// Starts the run and returns its thread id.
    pub(super) dispatch: &'a dyn Fn(&Task, &Fire) -> Result<String>,
    /// How long to wait before the first retry of the write that records an accepted dispatch.
    pub(super) retry_delay: Duration,
    /// Whether host load lets due tasks start now; tests inject this so they don't read host load.
    pub(super) admit: &'a dyn Fn() -> bool,
}

/// Tries `attempt` up to `RECORD_ATTEMPTS` times, waiting longer each time.
fn retried<T>(delay: Duration, mut attempt: impl FnMut() -> Result<T>) -> Result<T> {
    let mut tries = 1;
    loop {
        match attempt() {
            Err(_) if tries < RECORD_ATTEMPTS => {
                std::thread::sleep(delay * tries);
                tries += 1;
            }
            result => return result,
        }
    }
}

fn now() -> DateTime<Utc> {
    SystemTime::now().into()
}

pub(super) fn open(dir: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(
        dir.join("statev2.sqlite"),
        OpenFlags::SQLITE_OPEN_READ_WRITE,
    )?;
    db.busy_timeout(Duration::from_secs(15))?;
    db.set_prepared_statement_cache_capacity(200);
    // Webhook rows follow their task out through ON DELETE CASCADE, as under Node.
    db.execute_batch(
        "PRAGMA foreign_keys = ON;
         PRAGMA synchronous = NORMAL;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -16000;",
    )?;
    Ok(db)
}

/// Fires due automations once a second until the server stops.
pub(in crate::serve) async fn run(dir: &Path) {
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut recovered = false;
    loop {
        interval.tick().await;
        let owned = dir.to_owned();
        let result = tokio::task::spawn_blocking(move || {
            step(recovered, || recover(&owned), || tick(&owned))
        })
        .await;
        match result {
            Ok((done, result)) => {
                recovered = done;
                if let Err(error) = result {
                    eprintln!("Scheduled tasks: {error}");
                }
            }
            Err(error) => eprintln!("Scheduled tasks: {error}"),
        }
    }
}

/// One tick. Runs this process starts are 'running' too, so recovery of the ones a stopped server
/// left must succeed before the first run; until it does, every tick tries it again.
fn step(
    recovered: bool,
    recover: impl FnOnce() -> Result<()>,
    tick: impl FnOnce() -> Result<()>,
) -> (bool, Result<()>) {
    if !recovered && let Err(error) = recover() {
        return (
            false,
            Err(format!("could not recover interrupted runs: {error}").into()),
        );
    }
    (true, tick())
}

fn dispatch(dir: &Path, task: &Task, fire: &Fire) -> Result<String> {
    let args = match &task.thread_id {
        None => json!({
            "projectId": task.project_id, "title": task.title, "modelSelection": task.model_selection,
            "runtimeMode": task.runtime_mode, "interactionMode": task.interaction_mode,
            "workspaceStrategy": task.workspace_strategy, "message": task.prompt,
        }),
        Some(thread) => {
            // The stored model only seeds a new thread; a bound run follows the thread's provider.
            json!({"threadId": thread, "message": task.prompt, "mode": "queue"})
        }
    };
    let origin = crate::provider_jobs::ScheduledDispatch {
        fresh_session: task.thread_mode == "fresh_session",
        task_id: &task.id,
        created_by: &task.created_by,
        creation_source: &task.creation_source,
        command_id: &fire.command_id,
        message_id: &fire.message_id,
    };
    let result = crate::provider_jobs::dispatch_scheduled(dir, &args, &origin)?;
    Ok(result["threadId"]
        .as_str()
        .ok_or("The run did not report its thread")?
        .to_owned())
}

fn recover(dir: &Path) -> Result<()> {
    let mut db = open(dir)?;
    recover_interrupted(&mut db, schedule::local_zone(), now())
}

fn tick(dir: &Path) -> Result<()> {
    with_context(dir, |db, context| {
        let due = run_due_tasks(db, context);
        // Waiting windows go out whether or not the due tasks could be listed, on threads of their
        // own so a slow dispatch cannot hold up the next due task.
        let windows = super::webhook::dispatch_pending_in_background(dir, db, context);
        follow_outcomes(db, now());
        due.and(windows)
    })
}

/// Node's `runNow`: starts the task's run now, whatever its schedule says, and records it as a
/// scheduled run is. The caller reads the task back.
pub(super) fn run_now(dir: &Path, id: &str) -> Result<Option<String>> {
    let mut db = open(dir)?;
    let task = find_task(&db, id)
        .map_err(|_| TaskError::new("Could not load schedule task.", id))?
        .ok_or_else(|| TaskError::new("Schedule task not found.", id))?;
    if task.schedule == Schedule::Webhook {
        return Err(
            TaskError::new("Webhook tasks run when their URL receives a request.", id).into(),
        );
    }
    let context = Context {
        zone: schedule::local_zone(),
        now: &now,
        dispatch: &|task, fire| dispatch(dir, task, fire),
        retry_delay: Duration::from_millis(500),
        admit: &scheduled_load_gate_allows,
    };
    run_task(&mut db, &context, &task, Trigger::Manual).map_err(
        |error| -> Box<dyn std::error::Error + Send + Sync> {
            match error.downcast::<TaskError>() {
                Ok(error) => error,
                Err(_) => TaskError::new("Could not run schedule task.", id).into(),
            }
        },
    )
}

fn find_task(db: &Connection, id: &str) -> Result<Option<Task>> {
    db.query_row(
        &format!("SELECT {COLUMNS} FROM scheduled_tasks WHERE task_id=?1"),
        [id],
        |row| Ok(Task::decode(row)),
    )
    .optional()?
    .transpose()
}

/// Enabled tasks whose time has come, soonest first. Rows that do not decode are skipped, as in Node.
fn list_due(db: &Connection, now: DateTime<Utc>) -> Result<Vec<(Task, DateTime<Utc>)>> {
    let mut query = db.prepare(&format!(
        "SELECT {COLUMNS} FROM scheduled_tasks
         WHERE enabled=1 AND next_run_at IS NOT NULL AND next_run_at<=?1 AND last_run_status<>'running'
         ORDER BY next_run_at ASC, task_id ASC"
    ))?;
    let rows = query.query_map([iso(now)], |row| {
        Ok((row.get::<_, String>(0)?, Task::decode(row)))
    })?;
    let mut due = Vec::new();
    for row in rows {
        match row? {
            (_, Ok(task)) => match task.next_run_at.as_deref().and_then(parse_iso) {
                Some(due_at) => due.push((task, due_at)),
                None => eprintln!(
                    "Skipping schedule task {} with an invalid next_run_at",
                    task.id
                ),
            },
            (id, Err(error)) => eprintln!("Skipping undecodable schedule task {id}: {error}"),
        }
    }
    Ok(due)
}

fn scheduled_load_gate_allows() -> bool {
    let scheduled_active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).len();
    let provider_active = crate::provider_jobs::active_turn_count();
    let resources = crate::auto_router::SystemResources::sample(scheduled_active + provider_active);
    let mut gate = SCHEDULED_LOAD_GATE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let was_gated = gate.is_gated();
    let allowed = gate.can_dispatch(&resources, Instant::now());
    if !allowed && gate.is_gated() && !was_gated {
        let span = crate::observability::Span::start(
            "scheduled_tasks.load_gate",
            crate::observability::Kind::Internal,
            json!({
                "gate.blocked": true,
                "resources.pressure": resources.pressure,
                "resources.activeJobs": resources.active_jobs,
                "resources.recommendedMaxWorkers": resources.recommended_max_workers(),
                "resources.freeRamMb": resources.free_ram_mb,
                "resources.cpuUsagePct": resources.cpu_usage_pct,
            }),
            None,
        );
        span.finish(crate::observability::Exit::Success);
    }
    allowed
}

fn run_due_tasks(db: &mut Connection, context: &Context) -> Result<()> {
    if !(context.admit)() {
        return Ok(());
    }
    let now = (context.now)();
    for (task, due_at) in list_due(db, now)? {
        if !(context.admit)() {
            break;
        }
        // A missed slot does not skip a later one the server is back in time for.
        let slot = if task.schedule.is_missed(due_at, now) {
            task.schedule.current_slot(now, context.zone)
        } else {
            Some(due_at)
        };
        let result = match slot {
            None => reschedule_missed_run(db, context, &task, now, Some(MISSED_RUN_ERROR)),
            Some(slot) => run_task(db, context, &task, Trigger::Scheduled(slot)).map(|_| ()),
        };
        if let Err(error) = result {
            eprintln!("Scheduled task {} failed: {error}", task.id);
        }
    }
    Ok(())
}

/// Moves a task past a run it will not make. `task` can be a stale snapshot; a run or edit since
/// then has already moved the row on, so the guards leave it alone.
fn reschedule_missed_run(
    db: &Connection,
    context: &Context,
    task: &Task,
    now: DateTime<Utc>,
    run_error: Option<&str>,
) -> Result<()> {
    let next = schedule::next_run_at(task.enabled, &task.schedule, now, context.zone);
    db.execute(
        "UPDATE scheduled_tasks SET next_run_at=?1, updated_at=?2,
            last_run_status=CASE WHEN ?3 IS NOT NULL AND last_run_status IS ?4 AND last_run_error IS ?5
                THEN 'failed' ELSE last_run_status END,
            last_run_error=CASE WHEN ?3 IS NOT NULL AND last_run_status IS ?4 AND last_run_error IS ?5
                THEN ?3 ELSE last_run_error END
         WHERE task_id=?6 AND next_run_at IS ?7 AND last_run_at IS ?8",
        params![next, iso(now), run_error, task.last_run_status, task.last_run_error, task.id, task.next_run_at, task.last_run_at],
    )?;
    Ok(())
}

/// A task a run is in flight for, as far as a test is concerned.
#[cfg(test)]
pub(super) fn reserve_for_test(id: &str) -> impl Drop {
    Reservation::new(id).expect("the task is idle")
}

/// Tasks a run is in flight for in this process.
static ACTIVE: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

struct Reservation(String);

impl Reservation {
    fn new(id: &str) -> Option<Self> {
        let mut active = ACTIVE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        active.insert(id.to_owned()).then(|| Self(id.to_owned()))
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        ACTIVE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.0);
    }
}

fn run_task(
    db: &mut Connection,
    context: &Context,
    task: &Task,
    trigger: Trigger,
) -> Result<Option<String>> {
    let started = (context.now)();
    let started_iso = iso(started);
    let Some(_reservation) = Reservation::new(&task.id) else {
        return match trigger {
            Trigger::Scheduled(_) => Ok(None),
            Trigger::Manual | Trigger::Webhook(_) => {
                Err(TaskError::new("Schedule task is already running.", &task.id).into())
            }
        };
    };
    // A panic must not leave the row 'running' either: it is released like any other failure.
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        fire(db, context, task, trigger, started, &started_iso)
    }))
    .unwrap_or_else(|panic| {
        let message = panic
            .downcast_ref::<&str>()
            .map(|message| (*message).to_owned())
            .or_else(|| panic.downcast_ref::<String>().cloned())
            .unwrap_or_default();
        Err(format!("The scheduled run stopped unexpectedly: {message}").into())
    });
    if let Err(error) = &result {
        let delivery = match trigger {
            Trigger::Webhook(hook) => Some(hook.delivery_id),
            _ => None,
        };
        release_stuck_run(
            db,
            context,
            task,
            &started_iso,
            &error.to_string(),
            delivery,
        );
    }
    result
}

/// Node's `runTask` for a webhook delivery of the task `id`. The caller records what became of
/// the delivery from `hook`.
pub(super) fn run_webhook(
    db: &mut Connection,
    context: &Context,
    id: &str,
    hook: &WebhookRun,
) -> Result<()> {
    let Some(task) = find_task(db, id)? else {
        return Err(Skipped("The task was deleted before this delivery ran.".into()).into());
    };
    run_task(db, context, &task, Trigger::Webhook(hook)).map(|_| ())
}

/// Opens the state and the context a run needs.
pub(super) fn with_context<T>(
    dir: &Path,
    run: impl FnOnce(&mut Connection, &Context) -> Result<T>,
) -> Result<T> {
    let mut db = open(dir)?;
    let context = Context {
        zone: schedule::local_zone(),
        now: &now,
        dispatch: &|task, fire| dispatch(dir, task, fire),
        retry_delay: Duration::from_millis(500),
        admit: &scheduled_load_gate_allows,
    };
    run(&mut db, &context)
}

fn fire(
    db: &mut Connection,
    context: &Context,
    task: &Task,
    trigger: Trigger,
    started: DateTime<Utc>,
    started_iso: &str,
) -> Result<Option<String>> {
    // Re-read the poll's snapshot so deleted, paused or postponed tasks cannot fire.
    let Some(active) = find_task(db, &task.id)? else {
        return match trigger {
            Trigger::Scheduled(_) => Ok(None),
            Trigger::Manual => Err(TaskError::new("Schedule task not found.", &task.id).into()),
            Trigger::Webhook(_) => {
                Err(Skipped("The task was deleted before this delivery ran.".into()).into())
            }
        };
    };
    if let Trigger::Webhook(hook) = trigger {
        // A restart can land between the run's record and the removal of its window.
        let state: Option<String> = db
            .query_row(
                "SELECT state FROM scheduled_task_webhook_pending WHERE delivery_id=?1",
                [hook.delivery_id],
                |row| row.get(0),
            )
            .optional()?;
        if state.as_deref() == Some("completed") {
            return Ok(None);
        }
    }
    let scheduled = matches!(trigger, Trigger::Scheduled(_));
    if let Trigger::Scheduled(slot) = trigger {
        let due = active.next_run_at.as_deref().and_then(parse_iso);
        // The clock can step back after the poll picked a later slot for a missed one.
        if !active.enabled || due.is_none_or(|due| due > started) || slot > started {
            return Ok(None);
        }
    }
    // A thread that stays busy would otherwise collect one copy of the prompt per interval.
    // A failed read falls through to the normal send.
    if scheduled
        && !matches!(active.schedule, Schedule::Once(_))
        && let Some(thread) = &active.thread_id
        && let Some(held) = queued_occurrence(db, &active.id, thread).unwrap_or(None)
    {
        return reschedule_missed_run(
            db,
            context,
            &active,
            started,
            held.then_some(HELD_OCCURRENCE_ERROR),
        )
        .map(|_| None);
    }
    // Reject queued deliveries after pause, same-id recreation or trigger changes.
    if let Trigger::Webhook(hook) = trigger {
        let reason = if active.created_at != hook.created_at {
            Some("The task was replaced before this delivery ran.")
        } else if active.schedule != Schedule::Webhook {
            Some("The task's trigger changed before this delivery ran.")
        } else if let Some(block) = hook.policy_block {
            Some(block)
        } else if !active.enabled {
            Some("The task was paused before this delivery ran.")
        } else {
            None
        };
        if let Some(reason) = reason {
            return Err(Skipped(reason.to_owned()).into());
        }
    }
    let mark = |db: &Connection, delivery: Option<&str>| -> Result<()> {
        let marked = db.execute(
            "UPDATE scheduled_tasks SET updated_at=?1, last_run_at=?1, last_run_webhook_delivery_id=?3,
                last_run_status='running', last_run_error=NULL, pending_outcome_thread_id=NULL,
                pending_outcome_message_id=NULL
             WHERE task_id=?2",
            params![started_iso, active.id, delivery],
        )?;
        if marked == 0 {
            return Err(TaskError::new("Schedule task not found.", &active.id).into());
        }
        Ok(())
    };
    match trigger {
        Trigger::Webhook(hook) => {
            // Recovery must tell this delivery from other windows waiting on the same task.
            let started = (|| -> Result<()> {
                let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
                mark(&tx, Some(hook.delivery_id))?;
                tx.execute(
                    "UPDATE scheduled_task_webhook_pending SET state='running' WHERE delivery_id=?1",
                    [hook.delivery_id],
                )?;
                tx.commit()?;
                Ok(())
            })();
            started.map_err(|error| -> Box<dyn std::error::Error + Send + Sync> {
                match error.downcast::<TaskError>() {
                    Ok(error) => error,
                    Err(_) => TaskError::new("Could not start webhook run.", &task.id).into(),
                }
            })?;
        }
        _ => mark(db, None)?,
    }
    let key = match trigger {
        Trigger::Webhook(hook) => format!("{}:webhook:{}", active.id, hook.delivery_id),
        _ => format!(
            "{}:{}:{}",
            active.id,
            started.timestamp_millis(),
            trigger.name()
        ),
    };
    let fire = Fire {
        command_id: format!("scheduled-task:{key}"),
        message_id: format!("scheduled-task-message:{key}"),
    };
    let mut sent = active.clone();
    if let Trigger::Webhook(hook) = trigger {
        sent.prompt = hook.prompt.to_owned();
    }
    let dispatched = (context.dispatch)(&sent, &fire).inspect(|thread| {
        if active.thread_id.is_none() && active.thread_mode != "new_thread" {
            bind_thread(db, &active, thread);
        }
    });
    let completed_at = (context.now)();
    if let Trigger::Webhook(hook) = trigger {
        hook.dispatched.set(dispatched.is_ok());
        hook.dispatch_failed.set(dispatched.is_err());
    }
    let (status, error, thread) = match dispatched {
        Ok(thread) => ("succeeded", None, Some(thread)),
        Err(error) => ("failed", Some(error.to_string()), None),
    };
    let message_id = thread.as_ref().map(|_| &fire.message_id);
    // One transaction, so an edit cannot land between reading the schedule and writing the next
    // run computed from it. The row is stamped only if it is still the one this run marked.
    retried(context.retry_delay, || {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(current) = find_task(&tx, &active.id)? else {
            return Ok(());
        };
        let next = schedule::next_run_after_run(
            current.enabled,
            &current.schedule,
            Some(started_iso),
            completed_at,
            context.zone,
        );
        // A window waiting on this delivery counts the run once, whichever attempt records it.
        if let Trigger::Webhook(hook) = trigger {
            let waiting = tx
                .query_row(
                    "SELECT 1 FROM scheduled_task_webhook_pending WHERE delivery_id=?1",
                    [hook.delivery_id],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if waiting {
                let counted = tx.execute(
                    "UPDATE scheduled_task_webhook_pending SET state=?1
                     WHERE delivery_id=?2 AND state NOT IN ('completed','failed')",
                    params![
                        if status == "succeeded" {
                            "completed"
                        } else {
                            "failed"
                        },
                        hook.delivery_id
                    ],
                )?;
                if counted == 0 {
                    tx.commit()?;
                    return Ok(());
                }
            }
        }
        tx.execute(
            "UPDATE scheduled_tasks SET updated_at=?1, next_run_at=?2, last_run_status=?3, last_run_error=?4,
                pending_outcome_thread_id=?5, pending_outcome_message_id=?6, run_count=run_count+1
             WHERE task_id=?7 AND last_run_status='running' AND last_run_at=?8",
            params![iso(completed_at), next, status, error, thread, message_id, active.id, started_iso],
        )?;
        tx.commit()?;
        Ok(())
    })?;
    Ok(thread)
}

/// A failure between marking a run and recording it must still leave a terminal record: due-task
/// polling skips 'running' rows forever, and the dispatch may already have gone out, so the next
/// run advances.
fn release_stuck_run(
    db: &Connection,
    context: &Context,
    task: &Task,
    started_iso: &str,
    message: &str,
    pending_delivery: Option<&str>,
) {
    let now = (context.now)();
    let reread = find_task(db, &task.id);
    let source = match &reread {
        Ok(None) => return,
        Ok(Some(current)) => current,
        Err(_) => task,
    };
    let next = schedule::next_run_after_run(
        source.enabled,
        &source.schedule,
        Some(started_iso),
        now,
        context.zone,
    );
    if let Err(error) = db.execute(
        "UPDATE scheduled_tasks SET last_run_status='failed', last_run_error=?1, next_run_at=?2,
            updated_at=?3, run_count=run_count + CASE WHEN EXISTS (
                SELECT 1 FROM scheduled_task_webhook_pending WHERE delivery_id=?5 AND state='running'
            ) THEN 0 ELSE 1 END
         WHERE task_id=?4 AND last_run_status='running'",
        params![message, next, iso(now), task.id, pending_delivery],
    ) {
        eprintln!(
            "Could not release stuck schedule task run {}: {error}",
            task.id
        );
    }
}

/// Whether an earlier occurrence of this task still waits in the thread's queue, and if it is
/// held. Only the queued runs' messages are read, so the cost tracks the queue, not the transcript.
fn queued_occurrence(db: &Connection, task_id: &str, thread_id: &str) -> Result<Option<bool>> {
    let mut query = db.prepare(
        "SELECT json_extract(run.payload_json,'$.queueHeld') FROM orchestration_v2_projection_runs run
         JOIN orchestration_v2_projection_messages message
           ON message.message_id=json_extract(run.payload_json,'$.userMessageId')
         WHERE run.thread_id=?1 AND run.status='queued'
           AND json_extract(message.payload_json,'$.scheduledTaskId')=?2",
    )?;
    let held = query.query_map(params![thread_id, task_id], |row| {
        row.get::<_, Option<i64>>(0)
    })?;
    let mut queued = None;
    for held in held {
        queued = Some(queued.unwrap_or(false) || held? == Some(1));
    }
    Ok(queued)
}

/// The run already started the thread, so a failed write only costs the binding. A thread deleted
/// before the binding landed already ran its task cleanup, so apply that cleanup here; a later
/// deletion finds the binding.
fn bind_thread(db: &mut Connection, task: &Task, thread_id: &str) {
    let mut bind = || -> Result<()> {
        db.execute(
            "UPDATE scheduled_tasks SET thread_id=?1
             WHERE task_id=?2 AND created_at=?3 AND project_id=?4 AND thread_id IS NULL AND thread_mode!='new_thread'",
            params![thread_id, task.id, task.created_at, task.project_id],
        )?;
        let deleted = db
            .query_row(
                "SELECT deleted_at IS NOT NULL FROM orchestration_v2_projection_threads WHERE thread_id=?1",
                [thread_id],
                |row| row.get::<_, bool>(0),
            )
            .optional()?
            .unwrap_or(true);
        if deleted {
            delete_for_thread(db, thread_id)?;
        }
        Ok(())
    };
    if let Err(error) = bind() {
        eprintln!("Could not bind a scheduled task to its first thread: {error}");
    }
}

/// Node's `deleteForThread`: the tasks still bound to the thread go, with their webhook deliveries
/// (which have no foreign key), in one transaction that checks the binding as it deletes.
fn delete_for_thread(db: &mut Connection, thread_id: &str) -> Result<()> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "DELETE FROM scheduled_task_webhook_deliveries
         WHERE task_id IN (SELECT task_id FROM scheduled_tasks WHERE thread_id=?1)",
        [thread_id],
    )?;
    let removed = tx
        .prepare("DELETE FROM scheduled_tasks WHERE thread_id=?1 RETURNING task_id")?
        .query_map([thread_id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    tx.commit()?;
    for id in removed {
        super::webhook::forget_task(&id);
    }
    Ok(())
}

/// Ends the 'running' state a stopped server left behind, which polling would otherwise skip
/// forever. A slot still on time that came after the interrupted run started was never sent.
fn recover_interrupted(db: &mut Connection, zone: Tz, now: DateTime<Utc>) -> Result<()> {
    let mut query = db.prepare(&format!(
        "SELECT {COLUMNS} FROM scheduled_tasks WHERE last_run_status='running'"
    ))?;
    let stuck = query
        .query_map([], |row| Ok((row.get::<_, String>(0)?, Task::decode(row))))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(query);
    for (id, decoded) in stuck {
        // A webhook delivery that was still waiting is counted with its own completion.
        let sql = |next: &str| {
            format!(
                "UPDATE scheduled_tasks SET last_run_status='failed', last_run_error=?1, {next}updated_at=?2,
                    run_count=run_count + CASE WHEN EXISTS (
                        SELECT 1 FROM scheduled_task_webhook_pending
                        WHERE task_id IS ?3 AND state='running'
                          AND delivery_id=scheduled_tasks.last_run_webhook_delivery_id
                    ) THEN 0 ELSE 1 END
                 WHERE task_id IS ?3 AND last_run_status='running'"
            )
        };
        match decoded {
            Ok(task) => {
                let slot = if task.enabled {
                    task.schedule.current_slot(now, zone)
                } else {
                    None
                };
                let started = task.last_run_at.as_deref().and_then(parse_iso);
                let next = match (slot, started) {
                    (Some(slot), Some(started)) if started < slot => Some(iso(slot)),
                    _ => schedule::next_run_after_run(
                        task.enabled,
                        &task.schedule,
                        task.last_run_at.as_deref(),
                        now,
                        zone,
                    ),
                };
                db.execute(
                    &sql("next_run_at=?4, "),
                    params![INTERRUPTED_RUN_ERROR, iso(now), id, next],
                )?;
            }
            Err(error) => {
                eprintln!(
                    "Recovering undecodable schedule task {id} without rescheduling: {error}"
                );
                db.execute(&sql(""), params![INTERRUPTED_RUN_ERROR, iso(now), id])?;
            }
        }
    }
    Ok(())
}

/// Dispatches are recorded once accepted, but the turn can still fail, so each is followed from the
/// pending-outcome columns, which also carries a watch across a restart.
fn follow_outcomes(db: &Connection, now: DateTime<Utc>) {
    let pending = || -> Result<Vec<[String; 4]>> {
        let mut query = db.prepare(
            "SELECT task_id,last_run_at,pending_outcome_thread_id,pending_outcome_message_id FROM scheduled_tasks
             WHERE pending_outcome_message_id IS NOT NULL AND last_run_at IS NOT NULL",
        )?;
        let rows = query.query_map([], |row| {
            Ok([
                row.get(0)?,
                row.get(1)?,
                row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                row.get(3)?,
            ])
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    };
    match pending() {
        Ok(rows) => {
            for [task, started, thread, message] in rows {
                if let Err(error) = record_run_outcome(db, now, &task, &started, &thread, &message)
                {
                    eprintln!("Could not record scheduled run outcome for {task}: {error}");
                }
            }
        }
        Err(error) => eprintln!("Could not read scheduled run outcomes: {error}"),
    }
}

/// A one-time task whose turn completed at or after its time is spent, so it is removed; its thread
/// stays. A paused task always has a NULL next_run_at, so that alone proves nothing. A run that is
/// not finished yet is looked at again on the next poll.
fn record_run_outcome(
    db: &Connection,
    now: DateTime<Utc>,
    task_id: &str,
    started: &str,
    thread_id: &str,
    message_id: &str,
) -> Result<()> {
    let finished = || {
        db.execute(
            "UPDATE scheduled_tasks SET pending_outcome_thread_id=NULL, pending_outcome_message_id=NULL
             WHERE task_id=?1 AND pending_outcome_message_id=?2",
            params![task_id, message_id],
        )
    };
    let thread_exists: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_threads WHERE thread_id=?1)",
        [thread_id],
        |row| row.get(0),
    )?;
    let run: Option<(String, String, Option<String>)> = db
        .query_row(
            "SELECT run_id,status,json_extract(payload_json,'$.rootNodeId') FROM orchestration_v2_projection_runs
             WHERE thread_id=?1 AND json_extract(payload_json,'$.userMessageId')=?2 ORDER BY ordinal DESC LIMIT 1",
            params![thread_id, message_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let (run_id, status, root_node) = match run {
        Some(run) if thread_exists => run,
        _ => {
            finished()?;
            return Ok(());
        }
    };
    if !matches!(
        status.as_str(),
        "completed" | "failed" | "cancelled" | "interrupted" | "rolled_back"
    ) {
        // Node stops waiting after a day, so a run that never ends is not followed forever.
        if parse_iso(started).is_some_and(|started| now - started > OUTCOME_WAIT) {
            finished()?;
        }
        return Ok(());
    }
    let clear_held_warning = || {
        db.execute(
            "UPDATE scheduled_tasks SET last_run_status='succeeded', last_run_error=NULL
             WHERE task_id=?1 AND last_run_at=?2 AND last_run_status='failed' AND last_run_error=?3",
            params![task_id, started, HELD_OCCURRENCE_ERROR],
        )
    };
    if status == "completed" {
        clear_held_warning()?;
        db.execute(
            "DELETE FROM scheduled_tasks
             WHERE task_id=?1 AND last_run_at=?2 AND last_run_status='succeeded' AND next_run_at IS NULL
               AND json_extract(schedule_json,'$.type')='once'
               AND julianday(last_run_at)>=julianday(json_extract(schedule_json,'$.runAt'))",
            params![task_id, started],
        )?;
        finished()?;
        return Ok(());
    }
    // A queued message promoted to a steer cancels its run and joins the active one. As in Node,
    // a cancelled run is only a failure when the stored message belongs to that very run.
    if status == "cancelled" {
        let message_run: Option<Option<String>> = db
            .query_row(
                "SELECT run_id FROM orchestration_v2_projection_messages WHERE message_id=?1",
                [message_id],
                |row| row.get(0),
            )
            .optional()?;
        let own = message_run.as_ref().and_then(Option::as_deref) == Some(run_id.as_str());
        if !own {
            if message_run.is_some_and(|run| run.is_some()) {
                clear_held_warning()?;
            }
            finished()?;
            return Ok(());
        }
    }
    let failure: Option<String> = if status == "failed" {
        db.query_row(
            "SELECT json_extract(payload_json,'$.failure.message') FROM orchestration_v2_projection_turn_items
             WHERE thread_id=?1 AND run_id=?2 AND type='error' AND status='failed' AND node_id IS ?3
             ORDER BY updated_at DESC, ordinal DESC, turn_item_id DESC LIMIT 1",
            params![thread_id, run_id, root_node],
            |row| row.get(0),
        )
        .optional()?
        .flatten()
        // This server's provider keeps the reason with the job rather than as an error item.
        .or_else(|| {
            db.query_row("SELECT error FROM native_provider_jobs WHERE run_id=?1", [&run_id], |row| row.get(0))
                .optional()
                .ok()
                .flatten()
                .flatten()
        })
    } else {
        None
    };
    let error = failure.unwrap_or_else(|| {
        match status.as_str() {
            "failed" => "The run failed.",
            "interrupted" => "The run was stopped.",
            "cancelled" => "The run was cancelled.",
            _ => "The run was rolled back.",
        }
        .to_owned()
    });
    db.execute(
        "UPDATE scheduled_tasks SET last_run_status='failed', last_run_error=?1
         WHERE task_id=?2 AND last_run_at=?3
           AND (last_run_status='succeeded' OR (last_run_status='failed' AND last_run_error=?4))",
        params![error, task_id, started, HELD_OCCURRENCE_ERROR],
    )?;
    finished()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const UTC: Tz = chrono_tz::UTC;
    const START: &str = "2026-12-05T10:00:00.000Z";

    fn db() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE scheduled_tasks (task_id TEXT PRIMARY KEY, title TEXT NOT NULL,
                prompt TEXT NOT NULL, enabled INTEGER NOT NULL, schedule_json TEXT NOT NULL,
                project_id TEXT NOT NULL, thread_id TEXT, workspace_strategy_json TEXT NOT NULL,
                model_selection_json TEXT NOT NULL, runtime_mode TEXT NOT NULL, interaction_mode TEXT NOT NULL,
                created_by TEXT NOT NULL, creation_source TEXT NOT NULL, created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL, next_run_at TEXT, last_run_at TEXT, last_run_status TEXT NOT NULL,
                last_run_error TEXT, run_count INTEGER NOT NULL, webhook_token TEXT, webhook_secret TEXT,
                last_run_webhook_delivery_id TEXT, thread_mode TEXT, pending_outcome_thread_id TEXT,
                pending_outcome_message_id TEXT);
             CREATE TABLE scheduled_task_webhook_pending (delivery_id TEXT PRIMARY KEY, task_id TEXT, state TEXT);
             CREATE TABLE scheduled_task_webhook_deliveries (delivery_id TEXT PRIMARY KEY, task_id TEXT NOT NULL);
             CREATE TABLE orchestration_v2_projection_threads (thread_id TEXT PRIMARY KEY, project_id TEXT, deleted_at TEXT);
             CREATE TABLE orchestration_v2_projection_runs (run_id TEXT PRIMARY KEY, thread_id TEXT, ordinal INTEGER,
                status TEXT, payload_json TEXT);
             CREATE TABLE orchestration_v2_projection_messages (message_id TEXT PRIMARY KEY, thread_id TEXT, run_id TEXT,
                payload_json TEXT);
             CREATE TABLE native_provider_jobs (run_id TEXT PRIMARY KEY, error TEXT);
             CREATE TABLE orchestration_v2_projection_turn_items (turn_item_id TEXT PRIMARY KEY, thread_id TEXT,
                run_id TEXT, node_id TEXT, ordinal INTEGER, type TEXT, status TEXT, updated_at TEXT, payload_json TEXT);",
        )
        .unwrap();
        db
    }

    fn insert(
        db: &Connection,
        id: &str,
        schedule: &str,
        next: Option<&str>,
        thread: Option<&str>,
        mode: &str,
    ) {
        db.execute(
            "INSERT INTO scheduled_tasks VALUES (?1,'Title','Prompt',1,?2,'project-1',?3,
             '{\"type\":\"root\"}','{\"instanceId\":\"codex\",\"model\":\"m\"}','full-access','default',
             'agent','mcp','2026-12-01T00:00:00.000Z','2026-12-01T00:00:00.000Z',?4,NULL,'never',NULL,0,NULL,NULL,NULL,?5,NULL,NULL)",
            params![id, schedule, thread, next, mode],
        )
        .unwrap();
    }

    const EVERY_MINUTE: &str = r#"{"type":"interval","everyMs":60000}"#;

    fn row(db: &Connection, id: &str) -> Value {
        db.query_row(
            "SELECT next_run_at,last_run_at,last_run_status,last_run_error,run_count,thread_id,
                    pending_outcome_thread_id,pending_outcome_message_id,updated_at
             FROM scheduled_tasks WHERE task_id=?1",
            [id],
            |row| {
                Ok(json!({"next":row.get::<_, Option<String>>(0)?,"last":row.get::<_, Option<String>>(1)?,
                    "status":row.get::<_, String>(2)?,"error":row.get::<_, Option<String>>(3)?,
                    "runs":row.get::<_, i64>(4)?,"thread":row.get::<_, Option<String>>(5)?,
                    "pendingThread":row.get::<_, Option<String>>(6)?,"pendingMessage":row.get::<_, Option<String>>(7)?,
                    "updated":row.get::<_, String>(8)?}))
            },
        )
        .unwrap()
    }

    /// Runs every due task at `at` with a dispatcher that answers `outcome` and records its calls.
    fn fire_at(
        db: &mut Connection,
        at: &str,
        outcome: Result<&str>,
    ) -> Vec<(String, Option<String>, String)> {
        let calls = RefCell::new(Vec::new());
        let outcome = outcome
            .map(str::to_owned)
            .map_err(|error| error.to_string());
        let clock = parse_iso(at).unwrap();
        let context = Context {
            zone: UTC,
            retry_delay: Duration::ZERO,
            admit: &|| true,
            now: &|| clock,
            dispatch: &|task, fire| {
                calls.borrow_mut().push((
                    task.id.clone(),
                    task.thread_id.clone(),
                    fire.message_id.clone(),
                ));
                outcome.clone().map_err(Into::into)
            },
        };
        run_due_tasks(db, &context).unwrap();
        calls.into_inner()
    }

    #[test]
    fn a_due_interval_task_is_dispatched_once_and_recorded_with_its_next_run() {
        let mut db = db();
        insert(
            &db,
            "due-interval",
            EVERY_MINUTE,
            Some("2026-12-05T09:59:00.000Z"),
            None,
            "new_thread",
        );
        insert(
            &db,
            "later",
            EVERY_MINUTE,
            Some("2026-12-05T11:00:00.000Z"),
            None,
            "new_thread",
        );
        let calls = fire_at(&mut db, START, Ok("thread-1"));
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "due-interval");
        assert_eq!(
            calls[0].2,
            "scheduled-task-message:due-interval:1796464800000:scheduled"
        );
        assert_eq!(
            row(&db, "due-interval"),
            json!({"next":"2026-12-05T10:01:00.000Z","last":START,"status":"succeeded","error":null,"runs":1,
                "thread":null,"pendingThread":"thread-1","pendingMessage":calls[0].2,"updated":START})
        );
        assert_eq!(row(&db, "later")["status"], "never");
        // Not due again until its next run.
        assert!(fire_at(&mut db, "2026-12-05T10:00:30.000Z", Ok("thread-2")).is_empty());
    }

    #[test]
    fn a_failed_dispatch_is_recorded_and_the_next_run_still_advances() {
        let mut db = db();
        insert(
            &db,
            "due-failed",
            EVERY_MINUTE,
            Some("2026-12-05T09:59:00.000Z"),
            None,
            "new_thread",
        );
        fire_at(&mut db, START, Err("Worktree checkout failed".into()));
        assert_eq!(
            row(&db, "due-failed"),
            json!({"next":"2026-12-05T10:01:00.000Z","last":START,"status":"failed",
                "error":"Worktree checkout failed","runs":1,
                "thread":null,"pendingThread":null,"pendingMessage":null,"updated":START})
        );
    }

    #[test]
    fn paused_postponed_and_running_tasks_do_not_fire() {
        let mut db = db();
        insert(
            &db,
            "paused",
            EVERY_MINUTE,
            Some("2026-12-05T09:00:00.000Z"),
            None,
            "new_thread",
        );
        db.execute(
            "UPDATE scheduled_tasks SET enabled=0 WHERE task_id='paused'",
            [],
        )
        .unwrap();
        insert(&db, "no-time", EVERY_MINUTE, None, None, "new_thread");
        insert(
            &db,
            "running",
            EVERY_MINUTE,
            Some("2026-12-05T09:00:00.000Z"),
            None,
            "new_thread",
        );
        db.execute(
            "UPDATE scheduled_tasks SET last_run_status='running' WHERE task_id='running'",
            [],
        )
        .unwrap();
        insert(
            &db,
            "broken",
            r#"{"type":"cron"}"#,
            Some("2026-12-05T09:00:00.000Z"),
            None,
            "new_thread",
        );
        assert!(fire_at(&mut db, START, Ok("thread-1")).is_empty());
    }

    #[test]
    fn a_stale_snapshot_cannot_fire_a_task_that_was_postponed_since() {
        let mut db = db();
        insert(
            &db,
            "due-stale",
            EVERY_MINUTE,
            Some("2026-12-05T09:59:00.000Z"),
            None,
            "new_thread",
        );
        let stale = find_task(&db, "due-stale").unwrap().unwrap();
        db.execute(
            "UPDATE scheduled_tasks SET next_run_at='2026-12-05T11:00:00.000Z'",
            [],
        )
        .unwrap();
        let fired = RefCell::new(0);
        let clock = parse_iso(START).unwrap();
        let context = Context {
            zone: UTC,
            retry_delay: Duration::ZERO,
            admit: &|| true,
            now: &|| clock,
            dispatch: &|_, _| {
                *fired.borrow_mut() += 1;
                Ok("t".into())
            },
        };
        run_task(&mut db, &context, &stale, Trigger::Scheduled(clock)).unwrap();
        assert_eq!(*fired.borrow(), 0);
        assert_eq!(row(&db, "due-stale")["status"], "never");
    }

    #[test]
    fn a_missed_fixed_time_run_is_rescheduled_with_nodes_error_and_a_later_slot_still_runs() {
        let mut db = db();
        let daily = r#"{"type":"fixed_time","timeOfDay":"09:00"}"#;
        insert(
            &db,
            "missed",
            daily,
            Some("2026-12-04T09:00:00.000Z"),
            None,
            "new_thread",
        );
        // 2026-12-05T10:00 is an hour past the day's slot, so that one is missed too.
        assert!(fire_at(&mut db, START, Ok("thread-1")).is_empty());
        assert_eq!(
            row(&db, "missed"),
            json!({"next":"2026-12-06T09:00:00.000Z","last":null,"status":"failed",
                "error":"Missed a scheduled run because the server was not running at that time.","runs":0,
                "thread":null,"pendingThread":null,"pendingMessage":null,"updated":START})
        );
        // Back within ten minutes of the next slot: the slot after the missed one still runs.
        insert(
            &db,
            "on-time",
            daily,
            Some("2026-12-04T09:00:00.000Z"),
            None,
            "new_thread",
        );
        let calls = fire_at(&mut db, "2026-12-05T09:05:00.000Z", Ok("thread-2"));
        assert_eq!(
            calls.iter().map(|call| call.0.as_str()).collect::<Vec<_>>(),
            ["on-time"]
        );
        assert_eq!(row(&db, "on-time")["next"], "2026-12-06T09:00:00.000Z");
    }

    #[test]
    fn a_first_run_binds_the_thread_unless_the_task_starts_a_new_thread_each_time() {
        let mut db = db();
        insert(
            &db,
            "continue",
            EVERY_MINUTE,
            Some("2026-12-05T09:59:00.000Z"),
            None,
            "continue",
        );
        insert(
            &db,
            "fresh",
            EVERY_MINUTE,
            Some("2026-12-05T09:59:00.000Z"),
            None,
            "new_thread",
        );
        db.execute(
            "INSERT INTO orchestration_v2_projection_threads VALUES ('thread-1','project-1',NULL)",
            [],
        )
        .unwrap();
        fire_at(&mut db, START, Ok("thread-1"));
        assert_eq!(row(&db, "continue")["thread"], "thread-1");
        assert_eq!(row(&db, "fresh")["thread"], Value::Null);
        // The bound thread now receives the prompt.
        let calls = fire_at(&mut db, "2026-12-05T10:01:00.000Z", Ok("thread-1"));
        assert!(calls.contains(&(
            "continue".into(),
            Some("thread-1".into()),
            "scheduled-task-message:continue:1796464860000:scheduled".into()
        )));
    }

    #[test]
    fn a_thread_deleted_before_it_was_bound_takes_its_automation_with_it() {
        let mut db = db();
        insert(
            &db,
            "gone-continue",
            EVERY_MINUTE,
            Some("2026-12-05T09:59:00.000Z"),
            None,
            "continue",
        );
        db.execute_batch(
            "INSERT INTO scheduled_task_webhook_deliveries VALUES ('d-1','gone-continue'),('d-2','other')",
        )
        .unwrap();
        fire_at(&mut db, START, Ok("gone"));
        let deliveries: Vec<String> = db
            .prepare("SELECT delivery_id FROM scheduled_task_webhook_deliveries")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(deliveries, ["d-2"]);
        assert_eq!(
            db.query_row("SELECT count(*) FROM scheduled_tasks", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    fn queue_message(db: &Connection, task: &str, held: bool) {
        db.execute(
            "INSERT INTO orchestration_v2_projection_runs VALUES ('run-q','thread-1',2,'queued',?1)",
            [json!({"userMessageId":"message-q","queueHeld":held}).to_string()],
        ).unwrap();
        db.execute(
            "INSERT INTO orchestration_v2_projection_messages VALUES ('message-q','thread-1','run-q',?1)",
            [json!({"scheduledTaskId":task}).to_string()],
        ).unwrap();
    }

    #[test]
    fn a_bound_task_waits_while_its_previous_occurrence_is_queued() {
        let mut db = db();
        insert(
            &db,
            "bound",
            EVERY_MINUTE,
            Some("2026-12-05T09:59:00.000Z"),
            Some("thread-1"),
            "continue",
        );
        queue_message(&db, "bound", false);
        assert!(fire_at(&mut db, START, Ok("thread-1")).is_empty());
        let queued = row(&db, "bound");
        assert_eq!(
            (queued["next"].as_str(), queued["status"].as_str()),
            (Some("2026-12-05T10:01:00.000Z"), Some("never"))
        );

        db.execute("UPDATE orchestration_v2_projection_runs SET payload_json=json_set(payload_json,'$.queueHeld',json('true'))", []).unwrap();
        assert!(fire_at(&mut db, "2026-12-05T10:01:00.000Z", Ok("thread-1")).is_empty());
        let held = row(&db, "bound");
        assert_eq!(
            (held["status"].as_str(), held["error"].as_str()),
            (Some("failed"), Some(HELD_OCCURRENCE_ERROR))
        );
        assert_eq!(held["runs"], 0);

        // Someone else's queued message does not hold this task.
        db.execute("UPDATE orchestration_v2_projection_messages SET payload_json='{\"scheduledTaskId\":\"other\"}'", []).unwrap();
        assert_eq!(
            fire_at(&mut db, "2026-12-05T10:02:00.000Z", Ok("thread-1")).len(),
            1
        );
    }

    #[test]
    fn a_one_time_task_does_not_wait_for_a_queued_occurrence() {
        let mut db = db();
        insert(
            &db,
            "once",
            r#"{"type":"once","runAt":"2026-12-05T09:59:00.000Z"}"#,
            Some("2026-12-05T09:59:00.000Z"),
            Some("thread-1"),
            "continue",
        );
        queue_message(&db, "once", true);
        assert_eq!(fire_at(&mut db, START, Ok("thread-1")).len(), 1);
        assert_eq!(row(&db, "once")["next"], Value::Null);
    }

    /// Runs `id` by hand at `at`, as `runNow` does; returns the outcome and the messages dispatched.
    fn run_manually(db: &mut Connection, id: &str, at: &str) -> (Result<()>, Vec<String>) {
        let calls = RefCell::new(Vec::new());
        let clock = parse_iso(at).unwrap();
        let context = Context {
            zone: UTC,
            retry_delay: Duration::ZERO,
            admit: &|| true,
            now: &|| clock,
            dispatch: &|_, fire| {
                calls.borrow_mut().push(fire.message_id.clone());
                Ok("thread-manual".into())
            },
        };
        let task = find_task(db, id).unwrap().unwrap();
        let result = run_task(db, &context, &task, Trigger::Manual).map(|_| ());
        (result, calls.into_inner())
    }

    #[test]
    fn a_manual_run_ignores_pause_and_schedule_and_advances_the_next_run_from_now() {
        let mut db = db();
        insert(
            &db,
            "later",
            EVERY_MINUTE,
            Some("2026-12-05T11:00:00.000Z"),
            None,
            "new_thread",
        );
        insert(&db, "paused", EVERY_MINUTE, None, None, "new_thread");
        db.execute(
            "UPDATE scheduled_tasks SET enabled=0 WHERE task_id='paused'",
            [],
        )
        .unwrap();
        for id in ["later", "paused"] {
            let (result, calls) = run_manually(&mut db, id, START);
            result.unwrap();
            // The manual trigger is part of the idempotency key, so it never replays a scheduled run.
            assert_eq!(
                calls,
                [format!("scheduled-task-message:{id}:1796464800000:manual")]
            );
        }
        let later = row(&db, "later");
        assert_eq!(
            (later["status"].as_str(), later["runs"].as_i64()),
            (Some("succeeded"), Some(1))
        );
        assert_eq!(later["next"], "2026-12-05T10:01:00.000Z");
        // A paused task stays paused: no next run.
        let paused = row(&db, "paused");
        assert_eq!(
            (paused["status"].as_str(), paused["next"].is_null()),
            (Some("succeeded"), true)
        );
    }

    #[test]
    fn a_manual_run_does_not_wait_for_a_queued_occurrence_and_keeps_a_new_thread_unbound() {
        let mut db = db();
        insert(
            &db,
            "manual-queued",
            EVERY_MINUTE,
            Some("2026-12-05T11:00:00.000Z"),
            Some("thread-1"),
            "continue",
        );
        queue_message(&db, "manual-queued", true);
        let (result, calls) = run_manually(&mut db, "manual-queued", START);
        result.unwrap();
        assert_eq!(calls.len(), 1);
        insert(&db, "manual-fresh", EVERY_MINUTE, None, None, "new_thread");
        run_manually(&mut db, "manual-fresh", START).0.unwrap();
        assert_eq!(row(&db, "manual-fresh")["thread"], Value::Null);
        // A continuing task binds the first thread it starts, as a scheduled run does.
        insert(&db, "manual-first", EVERY_MINUTE, None, None, "continue");
        db.execute("INSERT INTO orchestration_v2_projection_threads VALUES ('thread-manual','project-1',NULL)", []).unwrap();
        run_manually(&mut db, "manual-first", START).0.unwrap();
        assert_eq!(row(&db, "manual-first")["thread"], "thread-manual");
    }

    #[test]
    fn a_manual_run_is_refused_while_the_task_runs_and_when_it_is_gone() {
        let mut db = db();
        insert(&db, "running", EVERY_MINUTE, None, None, "new_thread");
        let reservation = Reservation::new("running").unwrap();
        let (result, calls) = run_manually(&mut db, "running", START);
        let refused = result.unwrap_err().downcast::<TaskError>().unwrap();
        assert_eq!(refused.to_string(), "Schedule task is already running.");
        assert!(calls.is_empty());
        assert_eq!(row(&db, "running")["status"], "never");
        drop(reservation);
        insert(&db, "gone", EVERY_MINUTE, None, None, "new_thread");
        let task = find_task(&db, "gone").unwrap().unwrap();
        db.execute("DELETE FROM scheduled_tasks", []).unwrap();
        let clock = parse_iso(START).unwrap();
        let context = Context {
            zone: UTC,
            retry_delay: Duration::ZERO,
            admit: &|| true,
            now: &|| clock,
            dispatch: &|_, _| panic!("a deleted task must not run"),
        };
        let error = run_task(&mut db, &context, &task, Trigger::Manual).unwrap_err();
        assert_eq!(error.to_string(), "Schedule task not found.");
    }

    #[test]
    fn running_now_refuses_what_node_refuses_before_starting_anything() {
        let dir = tempfile::tempdir().unwrap();
        let file = Connection::open(dir.path().join("statev2.sqlite")).unwrap();
        let schema: String = db()
            .query_row(
                "SELECT group_concat(sql, ';') FROM sqlite_master WHERE type='table'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        file.execute_batch(&schema).unwrap();
        insert(
            &file,
            "run-now-hook",
            r#"{"type":"webhook","signature":null}"#,
            None,
            None,
            "new_thread",
        );
        insert(
            &file,
            "run-now-busy",
            EVERY_MINUTE,
            None,
            None,
            "new_thread",
        );
        let refusal = |id: &str| run_now(dir.path(), id).unwrap_err().to_string();
        assert_eq!(refusal("missing"), "Schedule task not found.");
        assert_eq!(
            refusal("run-now-hook"),
            "Webhook tasks run when their URL receives a request."
        );
        let _running = Reservation::new("run-now-busy").unwrap();
        assert_eq!(refusal("run-now-busy"), "Schedule task is already running.");
        assert_eq!(row(&file, "run-now-busy")["status"], "never");
    }

    #[test]
    fn an_error_after_marking_a_run_releases_the_row() {
        let db = db();
        insert(
            &db,
            "stuck",
            EVERY_MINUTE,
            Some("2026-12-05T09:59:00.000Z"),
            None,
            "new_thread",
        );
        db.execute(
            "UPDATE scheduled_tasks SET last_run_status='running', last_run_at=?1",
            [START],
        )
        .unwrap();
        let clock = parse_iso("2026-12-05T10:00:05.000Z").unwrap();
        let context = Context {
            zone: UTC,
            retry_delay: Duration::ZERO,
            admit: &|| true,
            now: &|| clock,
            dispatch: &|_, _| unreachable!(),
        };
        let task = find_task(&db, "stuck").unwrap().unwrap();
        release_stuck_run(&db, &context, &task, START, "boom", None);
        assert_eq!(
            row(&db, "stuck"),
            json!({"next":"2026-12-05T10:01:05.000Z","last":START,"status":"failed","error":"boom","runs":1,
                "thread":null,"pendingThread":null,"pendingMessage":null,"updated":"2026-12-05T10:00:05.000Z"})
        );
        db.execute("DELETE FROM scheduled_tasks", []).unwrap();
        release_stuck_run(&db, &context, &task, START, "gone", None);
    }

    #[test]
    fn a_task_is_not_run_twice_at_once_in_this_process() {
        let first = Reservation::new("guarded-task").unwrap();
        assert!(Reservation::new("guarded-task").is_none());
        drop(first);
        assert!(Reservation::new("guarded-task").is_some());
    }

    #[test]
    fn startup_ends_runs_a_restart_interrupted_and_picks_the_next_slot() {
        let mut db = db();
        let daily = r#"{"type":"fixed_time","timeOfDay":"09:00"}"#;
        for (id, schedule, started) in [
            ("interval", EVERY_MINUTE, "2026-12-05T09:04:00.000Z"),
            // Started before today's slot, which was never sent and is still on time.
            ("unsent", daily, "2026-12-05T08:00:00.000Z"),
            // Started after the slot: today's was sent, so the next is tomorrow.
            ("sent", daily, "2026-12-05T09:01:00.000Z"),
            ("broken", r#"{"type":"cron"}"#, "2026-12-05T09:30:00.000Z"),
        ] {
            insert(&db, id, schedule, None, None, "new_thread");
            db.execute("UPDATE scheduled_tasks SET last_run_status='running', last_run_at=?2, run_count=4 WHERE task_id=?1", params![id, started]).unwrap();
        }
        insert(
            &db,
            "idle",
            EVERY_MINUTE,
            Some("2026-12-05T09:59:00.000Z"),
            None,
            "new_thread",
        );
        let clock = parse_iso("2026-12-05T09:05:00.000Z").unwrap();
        recover_interrupted(&mut db, UTC, clock).unwrap();
        let recovered = |id: &str| {
            let task = row(&db, id);
            (
                task["status"].clone(),
                task["error"].clone(),
                task["next"].clone(),
                task["runs"].clone(),
            )
        };
        let interrupted = json!("Run was interrupted by a server restart.");
        assert_eq!(
            recovered("interval"),
            (
                json!("failed"),
                interrupted.clone(),
                json!("2026-12-05T09:06:00.000Z"),
                json!(5)
            )
        );
        assert_eq!(
            recovered("unsent"),
            (
                json!("failed"),
                interrupted.clone(),
                json!("2026-12-05T09:00:00.000Z"),
                json!(5)
            )
        );
        assert_eq!(
            recovered("sent"),
            (
                json!("failed"),
                interrupted.clone(),
                json!("2026-12-06T09:00:00.000Z"),
                json!(5)
            )
        );
        assert_eq!(
            recovered("broken"),
            (json!("failed"), interrupted, Value::Null, json!(5))
        );
        assert_eq!(recovered("idle").0, json!("never"));
        // The recovered row is due again and no longer held back by its 'running' status.
        assert_eq!(
            list_due(&db, parse_iso("2026-12-05T09:06:00.000Z").unwrap())
                .unwrap()
                .len(),
            2
        );
    }

    fn pending_run(db: &Connection, schedule: &str, next: Option<&str>, status: &str) {
        insert(db, "task", schedule, next, Some("thread-1"), "continue");
        db.execute(
            "UPDATE scheduled_tasks SET last_run_status='succeeded', last_run_at=?1, run_count=1,
                pending_outcome_thread_id='thread-1', pending_outcome_message_id='message-1'",
            [START],
        )
        .unwrap();
        db.execute(
            "INSERT INTO orchestration_v2_projection_threads VALUES ('thread-1','project-1',NULL)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO orchestration_v2_projection_runs VALUES ('run-1','thread-1',1,?1,'{\"userMessageId\":\"message-1\",\"rootNodeId\":\"node:run-1\"}')",
            [status],
        ).unwrap();
        db.execute("INSERT INTO orchestration_v2_projection_messages VALUES ('message-1','thread-1','run-1','{}')", []).unwrap();
    }

    #[test]
    fn a_run_still_in_progress_is_followed_until_it_ends() {
        let db = db();
        pending_run(
            &db,
            EVERY_MINUTE,
            Some("2026-12-05T10:01:00.000Z"),
            "running",
        );
        follow_outcomes(&db, parse_iso("2026-12-05T10:05:00.000Z").unwrap());
        assert_eq!(row(&db, "task")["pendingMessage"], "message-1");
        db.execute(
            "UPDATE orchestration_v2_projection_runs SET status='completed'",
            [],
        )
        .unwrap();
        follow_outcomes(&db, parse_iso("2026-12-05T10:05:00.000Z").unwrap());
        let done = row(&db, "task");
        assert_eq!(
            (done["status"].as_str(), done["pendingMessage"].clone()),
            (Some("succeeded"), Value::Null)
        );
    }

    #[test]
    fn a_failed_turn_turns_the_dispatch_into_a_failed_run_with_the_providers_error() {
        let db = db();
        pending_run(
            &db,
            EVERY_MINUTE,
            Some("2026-12-05T10:01:00.000Z"),
            "failed",
        );
        for (id, node, at, message) in [
            (
                "item-1",
                "node:run-1",
                "2026-12-05T10:00:02.000Z",
                "Older failure",
            ),
            (
                "item-2",
                "node:run-1",
                "2026-12-05T10:00:03.000Z",
                "Rate limit reached",
            ),
            (
                "item-3",
                "node:child",
                "2026-12-05T10:00:04.000Z",
                "A sub-agent failed",
            ),
        ] {
            db.execute(
                "INSERT INTO orchestration_v2_projection_turn_items VALUES (?1,'thread-1','run-1',?2,1,'error','failed',?3,?4)",
                params![id, node, at, json!({"failure": {"message": message}}).to_string()],
            ).unwrap();
        }
        follow_outcomes(&db, parse_iso("2026-12-05T10:05:00.000Z").unwrap());
        let failed = row(&db, "task");
        assert_eq!(
            (failed["status"].as_str(), failed["error"].as_str()),
            (Some("failed"), Some("Rate limit reached"))
        );
        assert_eq!(failed["pendingMessage"], Value::Null);
    }

    #[test]
    fn a_failed_run_reports_the_reason_this_servers_provider_kept_with_the_job() {
        let db = db();
        pending_run(
            &db,
            EVERY_MINUTE,
            Some("2026-12-05T10:01:00.000Z"),
            "failed",
        );
        db.execute(
            "INSERT INTO native_provider_jobs VALUES ('run-1','Could not find the codex binary')",
            [],
        )
        .unwrap();
        follow_outcomes(&db, parse_iso("2026-12-05T10:05:00.000Z").unwrap());
        assert_eq!(row(&db, "task")["error"], "Could not find the codex binary");
    }

    #[test]
    fn an_unsuccessful_run_without_a_provider_error_gets_nodes_wording() {
        for (status, expected) in [
            ("failed", "The run failed."),
            ("interrupted", "The run was stopped."),
            ("cancelled", "The run was cancelled."),
            ("rolled_back", "The run was rolled back."),
        ] {
            let db = db();
            pending_run(&db, EVERY_MINUTE, Some("2026-12-05T10:01:00.000Z"), status);
            follow_outcomes(&db, parse_iso("2026-12-05T10:05:00.000Z").unwrap());
            assert_eq!(row(&db, "task")["error"], expected);
        }
    }

    #[test]
    fn recovery_is_retried_each_tick_and_no_run_starts_before_it_succeeds() {
        let calls = RefCell::new(Vec::new());
        let recover = |ok: bool| {
            let calls = &calls;
            move || {
                calls.borrow_mut().push("recover");
                if ok {
                    Ok(())
                } else {
                    Err("database is locked".into())
                }
            }
        };
        let tick = || {
            calls.borrow_mut().push("tick");
            Ok(())
        };
        let (recovered, result) = step(false, recover(false), tick);
        assert!(!recovered && result.is_err());
        assert_eq!(*calls.borrow(), ["recover"]);
        let (recovered, result) = step(false, recover(true), tick);
        assert!(recovered && result.is_ok());
        let (recovered, _) = step(true, recover(false), tick);
        assert!(recovered);
        assert_eq!(*calls.borrow(), ["recover", "recover", "tick", "tick"]);
    }

    #[test]
    fn a_panic_while_firing_releases_the_row() {
        let mut db = db();
        insert(
            &db,
            "panics",
            EVERY_MINUTE,
            Some("2026-12-05T09:59:00.000Z"),
            None,
            "new_thread",
        );
        let clock = parse_iso(START).unwrap();
        let context = Context {
            zone: UTC,
            retry_delay: Duration::ZERO,
            admit: &|| true,
            now: &|| clock,
            dispatch: &|_, _| panic!("provider exploded"),
        };
        let task = find_task(&db, "panics").unwrap().unwrap();
        let result = run_task(&mut db, &context, &task, Trigger::Scheduled(clock));
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("provider exploded")
        );
        let released = row(&db, "panics");
        assert_eq!(released["status"], "failed");
        assert_eq!(released["next"], "2026-12-05T10:01:00.000Z");
        assert_eq!(released["runs"], 1);
        assert!(
            released["error"]
                .as_str()
                .unwrap()
                .contains("provider exploded")
        );
        assert!(Reservation::new("panics").is_some());
    }

    #[test]
    fn recording_an_accepted_dispatch_is_retried_before_giving_up() {
        let tries = RefCell::new(0);
        let delay = Duration::ZERO;
        let recorded = retried(delay, || {
            *tries.borrow_mut() += 1;
            if *tries.borrow() < RECORD_ATTEMPTS {
                Err("database is locked".into())
            } else {
                Ok("recorded")
            }
        });
        assert_eq!(recorded.unwrap(), "recorded");
        *tries.borrow_mut() = 0;
        let failed: Result<()> = retried(delay, || {
            *tries.borrow_mut() += 1;
            Err("database is locked".into())
        });
        assert!(failed.is_err());
        assert_eq!(*tries.borrow(), RECORD_ATTEMPTS);
    }

    #[test]
    fn a_dispatch_that_cannot_be_recorded_is_a_failed_run_not_an_interruption() {
        let mut db = db();
        insert(
            &db,
            "unrecordable",
            EVERY_MINUTE,
            Some("2026-12-05T09:59:00.000Z"),
            None,
            "new_thread",
        );
        db.execute_batch(
            "CREATE TRIGGER locked BEFORE UPDATE ON scheduled_tasks
             WHEN NEW.last_run_status='succeeded' BEGIN SELECT RAISE(ABORT,'database is locked'); END;",
        )
        .unwrap();
        let calls = fire_at(&mut db, START, Ok("thread-1"));
        assert_eq!(calls.len(), 1);
        let released = row(&db, "unrecordable");
        assert_eq!(released["status"], "failed");
        assert!(
            released["error"]
                .as_str()
                .unwrap()
                .contains("database is locked")
        );
        assert_ne!(released["error"], INTERRUPTED_RUN_ERROR);
        assert_eq!(released["runs"], 1);
    }

    #[test]
    fn a_run_that_never_ends_is_followed_for_a_day() {
        let db = db();
        pending_run(
            &db,
            EVERY_MINUTE,
            Some("2026-12-05T10:01:00.000Z"),
            "running",
        );
        follow_outcomes(&db, parse_iso("2026-12-06T09:59:59.000Z").unwrap());
        assert_eq!(row(&db, "task")["pendingMessage"], "message-1");
        follow_outcomes(&db, parse_iso("2026-12-06T10:00:01.000Z").unwrap());
        let abandoned = row(&db, "task");
        assert_eq!(abandoned["pendingMessage"], Value::Null);
        assert_eq!(abandoned["status"], "succeeded");
    }

    #[test]
    fn a_cancelled_run_whose_message_is_gone_is_left_alone() {
        let db = db();
        pending_run(
            &db,
            EVERY_MINUTE,
            Some("2026-12-05T10:01:00.000Z"),
            "cancelled",
        );
        db.execute("DELETE FROM orchestration_v2_projection_messages", [])
            .unwrap();
        follow_outcomes(&db, parse_iso("2026-12-05T10:05:00.000Z").unwrap());
        let task = row(&db, "task");
        assert_eq!(task["status"], "succeeded");
        assert_eq!(task["pendingMessage"], Value::Null);
    }

    #[test]
    fn a_cancelled_run_whose_message_joined_another_run_is_not_a_failure() {
        let db = db();
        pending_run(
            &db,
            EVERY_MINUTE,
            Some("2026-12-05T10:01:00.000Z"),
            "cancelled",
        );
        db.execute(
            "UPDATE orchestration_v2_projection_messages SET run_id='run-2'",
            [],
        )
        .unwrap();
        follow_outcomes(&db, parse_iso("2026-12-05T10:05:00.000Z").unwrap());
        let task = row(&db, "task");
        assert_eq!(
            (task["status"].as_str(), task["pendingMessage"].clone()),
            (Some("succeeded"), Value::Null)
        );
    }

    #[test]
    fn a_completed_run_clears_the_held_warning_and_a_spent_one_time_task_is_removed() {
        let db = db();
        pending_run(
            &db,
            EVERY_MINUTE,
            Some("2026-12-05T10:01:00.000Z"),
            "completed",
        );
        db.execute(
            "UPDATE scheduled_tasks SET last_run_status='failed', last_run_error=?1",
            [HELD_OCCURRENCE_ERROR],
        )
        .unwrap();
        follow_outcomes(&db, parse_iso("2026-12-05T10:05:00.000Z").unwrap());
        assert_eq!(row(&db, "task")["status"], "succeeded");

        let db = self::db();
        pending_run(
            &db,
            r#"{"type":"once","runAt":"2026-12-05T09:59:00.000Z"}"#,
            None,
            "completed",
        );
        follow_outcomes(&db, parse_iso("2026-12-05T10:05:00.000Z").unwrap());
        assert_eq!(
            db.query_row("SELECT count(*) FROM scheduled_tasks", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );

        // A paused task keeps no next run either, but its time has not come, so it stays.
        let db = self::db();
        pending_run(
            &db,
            r#"{"type":"once","runAt":"2026-12-06T09:59:00.000Z"}"#,
            None,
            "completed",
        );
        follow_outcomes(&db, parse_iso("2026-12-05T10:05:00.000Z").unwrap());
        assert_eq!(
            db.query_row("SELECT count(*) FROM scheduled_tasks", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn a_dispatch_whose_run_or_thread_is_gone_stops_being_followed() {
        let db = db();
        pending_run(
            &db,
            EVERY_MINUTE,
            Some("2026-12-05T10:01:00.000Z"),
            "running",
        );
        db.execute("DELETE FROM orchestration_v2_projection_runs", [])
            .unwrap();
        follow_outcomes(&db, parse_iso("2026-12-05T10:05:00.000Z").unwrap());
        assert_eq!(row(&db, "task")["pendingMessage"], Value::Null);
        assert_eq!(row(&db, "task")["status"], "succeeded");
    }
}
