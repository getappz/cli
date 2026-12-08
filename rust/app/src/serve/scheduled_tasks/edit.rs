//! Changing automations over the socket, as Node's `ScheduledTaskService` does: `upsert`,
//! `setEnabled`, `delete` and `runNow`. The table is shared with Node, so each write keeps its
//! guards: an edit never overwrites run state, and a save that leaves the schedule alone keeps
//! its pending run. Subscribers see the changes on their next poll of the table.

use super::input::{NewSchedule, RUNTIME_MODES, Upsert};
use super::schedule::{self, Schedule, iso};
use super::{Result, TaskError, read_tasks, runner, webhook, webhook_policy_block};
use crate::provider_jobs::{is_worktree_without_repositories, resolve_workspace_strategy};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use std::path::Path;
use uuid::Uuid;

const RUNTIME_MODE_LABELS: [&str; 4] = ["Supervised", "Auto-accept edits", "Auto", "Full access"];

/// What a managed policy forbids.
#[derive(Default)]
pub(super) struct Policy {
    webhook_block: Option<String>,
    /// The organization and the broadest runtime mode it allows.
    max_runtime_mode: Option<(String, String)>,
}

impl Policy {
    fn installed() -> Self {
        let document = crate::policy_cli::installed_policy()
            .ok()
            .flatten()
            .map(|(_, document)| document);
        Self {
            webhook_block: webhook_policy_block(),
            max_runtime_mode: document.and_then(|document| {
                let organization = document["organization"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                Some((
                    organization,
                    document["limits"]["maxRuntimeMode"].as_str()?.to_owned(),
                ))
            }),
        }
    }

    /// Why `mode` is unavailable under the policy, as Node's `managedRuntimeModeDenial` says.
    fn runtime_denial(&self, mode: &str) -> Option<String> {
        let (organization, ceiling) = self.max_runtime_mode.as_ref()?;
        let rank = |mode: &str| RUNTIME_MODES.iter().position(|known| *known == mode);
        (rank(mode)? > rank(ceiling)?).then(|| {
            format!(
                "{organization} limits threads to {}.",
                RUNTIME_MODE_LABELS[rank(ceiling).unwrap_or(0)]
            )
        })
    }
}

/// The columns an edit reads of the stored row.
struct Stored {
    enabled: bool,
    schedule: Value,
    project_id: String,
    thread_id: Option<String>,
    thread_mode: String,
    runtime_mode: String,
    created_by: String,
    created_at: String,
    next_run_at: Option<String>,
    last_run_at: Option<String>,
    last_run_status: String,
    last_run_error: Option<String>,
    run_count: i64,
    webhook_token: Option<String>,
    webhook_secret: Option<String>,
}

impl Stored {
    /// Rows saved before thread modes existed continue their thread.
    fn read(db: &Connection, id: &str) -> Result<Option<Self>> {
        let row = db
            .query_row(
                "SELECT enabled,schedule_json,project_id,thread_id,thread_mode,runtime_mode,created_by,created_at,
                        next_run_at,last_run_at,last_run_status,last_run_error,run_count,webhook_token,webhook_secret
                 FROM scheduled_tasks WHERE task_id=?1",
                [id],
                |row| {
                    let thread_id: Option<String> = row.get(3)?;
                    let thread_mode = row
                        .get::<_, Option<String>>(4)?
                        .unwrap_or_else(|| if thread_id.is_none() { "new_thread" } else { "continue" }.to_owned());
                    Ok(Self {
                        enabled: row.get::<_, i64>(0)? == 1,
                        schedule: row.get(1)?,
                        project_id: row.get(2)?,
                        thread_id,
                        thread_mode,
                        runtime_mode: row.get(5)?,
                        created_by: row.get(6)?,
                        created_at: row.get(7)?,
                        next_run_at: row.get(8)?,
                        last_run_at: row.get(9)?,
                        last_run_status: row.get(10)?,
                        last_run_error: row.get(11)?,
                        run_count: row.get(12)?,
                        webhook_token: row.get(13)?,
                        webhook_secret: row.get(14)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    /// The stored schedule as the runner reads it; a row Node could not decode is not editable.
    fn parsed(&self, id: &str) -> Result<Schedule> {
        Schedule::parse(&self.schedule)
            .ok_or_else(|| TaskError::new("Could not load schedule task.", id).into())
    }
}

fn task(db: &Connection, id: &str, policy: &Policy) -> Result<Value> {
    // Mutations answer operate-scoped sessions, which see webhook endpoints.
    let found = read_tasks(db, true, policy.webhook_block.as_deref(), Some(id))?.pop();
    Ok(json!({ "task": found.ok_or_else(|| TaskError::new("Schedule task not found.", id))? }))
}

pub(super) fn new_webhook_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|_| TaskError::general("Could not generate webhook token."))?;
    Ok(B64.encode(bytes))
}

/// An enabled one-time task with a past time would never run, so saving it is an error.
fn require_future_once(
    enabled: bool,
    schedule: &Schedule,
    now: DateTime<Utc>,
    zone: Tz,
    id: &str,
) -> Result<()> {
    if enabled
        && matches!(schedule, Schedule::Once(_))
        && schedule::next_run_at(true, schedule, now, zone).is_none()
    {
        return Err(
            TaskError::new("The run time has passed. Pick a time in the future.", id).into(),
        );
    }
    Ok(())
}

fn require_destination_thread(
    db: &Connection,
    thread_id: &str,
    project_id: &str,
    id: &str,
) -> Result<()> {
    let thread = db
        .query_row(
            "SELECT project_id,archived_at IS NOT NULL,deleted_at IS NOT NULL
             FROM orchestration_v2_projection_threads WHERE thread_id=?1",
            [thread_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, bool>(1)?,
                    row.get::<_, bool>(2)?,
                ))
            },
        )
        .optional()
        .map_err(|_| TaskError::new("Could not read the destination thread.", id))?;
    let message = match thread {
        None | Some((_, _, true)) => "That thread no longer exists.",
        Some((_, true, _)) => "That thread is archived. Unarchive it or pick another destination.",
        Some((project, _, _)) if project != project_id => {
            "That thread belongs to a different project."
        }
        Some(_) => return Ok(()),
    };
    Err(TaskError::new(message, id).into())
}

/// Node's `upsert`.
fn upsert(
    db: &mut Connection,
    input: &Upsert,
    now: DateTime<Utc>,
    zone: Tz,
    policy: &Policy,
) -> Result<Value> {
    // A webhook task the policy blocks can still be edited while it is off.
    if let (true, true, Some(block)) = (
        input.enabled,
        input.schedule.is_webhook(),
        &policy.webhook_block,
    ) {
        return Err(TaskError {
            message: block.clone(),
            task_id: input.id.clone(),
        }
        .into());
    }
    let id = input.id.clone().unwrap_or_else(|| {
        format!(
            "scheduled-task:{}",
            input
                .command_id
                .clone()
                .unwrap_or_else(|| Uuid::new_v4().to_string())
        )
    });
    // Node's `resolveWorkspaceStrategy`, checked before the write lock is taken: a worktree on a
    // folder that is not a Git repository is saved, and shown, as running in the folder.
    let workspace_strategy = if is_worktree_without_repositories(&input.workspace_strategy) {
        let root: Option<String> = db
            .query_row(
                "SELECT workspace_root FROM projection_projects WHERE project_id=?1",
                [&input.project_id],
                |row| row.get(0),
            )
            .optional()?;
        root.map_or_else(
            || input.workspace_strategy.clone(),
            |root| resolve_workspace_strategy(&input.workspace_strategy, &root),
        )
    } else {
        input.workspace_strategy.clone()
    };
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // Looked up by the resolved id, so a replayed create keeps its run history.
    let existing = Stored::read(&tx, &id)?;
    let existing_schedule = existing
        .as_ref()
        .map(|stored| stored.parsed(&id))
        .transpose()?;
    // An edit keeps the stored mode; binding a thread to a new-thread task continues it.
    let stored_mode = existing
        .as_ref()
        .map_or("new_thread", |stored| stored.thread_mode.as_str());
    let thread_mode = input.thread_mode.clone().unwrap_or_else(|| {
        if stored_mode == "new_thread" && input.thread_id.is_some() {
            "continue"
        } else {
            stored_mode
        }
        .to_owned()
    });
    // A run in a fresh provider session needs the provider runtime to restart its context, which
    // this server cannot do yet: say so when saving, not on every run.
    if thread_mode == "fresh_session" && input.enabled {
        return Err(TaskError::new(
            "Automations that start each run in a fresh session are not supported by this server yet.",
            &id,
        )
        .into());
    }
    let kept_thread = input.thread_id.clone().or_else(|| {
        if input.unbind_thread {
            None
        } else {
            existing
                .as_ref()
                .and_then(|stored| stored.thread_id.clone())
        }
    });
    // A bound thread belongs to its project, so moving the task leaves it for a new one.
    let moved_off = existing.as_ref().is_some_and(|stored| {
        stored.project_id != input.project_id && kept_thread == stored.thread_id
    });
    let thread_id = if thread_mode == "new_thread" || moved_off {
        None
    } else {
        kept_thread
    };
    let stored_thread = existing
        .as_ref()
        .and_then(|stored| stored.thread_id.as_ref());
    // An unchanged destination is not rechecked, so a task on an archived thread stays editable.
    if let Some(thread) = thread_id
        .as_ref()
        .filter(|thread| Some(*thread) != stored_thread)
    {
        require_destination_thread(&tx, thread, &input.project_id, &id)?;
    }
    // Refused on save rather than at run time; a task bound to a thread runs in that thread's mode.
    if input.enabled
        && thread_id.is_none()
        && let Some(denial) = policy.runtime_denial(&input.runtime_mode)
    {
        return Err(TaskError::new(denial, &id).into());
    }
    let schedule = input
        .schedule
        .stored(existing.as_ref().map(|stored| &stored.schedule));
    let parsed = Schedule::parse(&schedule)
        .ok_or_else(|| TaskError::new("Could not save schedule task.", &id))?;
    // The credentials the save keeps or replaces.
    let (token, secret, secret_changed) = match &input.schedule {
        NewSchedule::Webhook { signature, .. } => {
            let token = match existing
                .as_ref()
                .and_then(|stored| stored.webhook_token.clone())
            {
                Some(token) => token,
                None => new_webhook_token()?,
            };
            if signature
                .as_ref()
                .is_some_and(|signature| signature.secret_ref.is_some())
            {
                return Err(TaskError::new(
                    "Secret requests are not available on this server yet.",
                    &id,
                )
                .into());
            }
            let provided = signature
                .as_ref()
                .and_then(|signature| signature.secret.clone());
            let stored = existing
                .as_ref()
                .and_then(|stored| stored.webhook_secret.clone());
            let secret = signature.as_ref().and(provided.clone().or(stored));
            if signature.is_some() && secret.is_none() {
                return Err(TaskError::new(
                    "A webhook signature check needs a signing secret.",
                    &id,
                )
                .into());
            }
            (
                Some(token),
                secret,
                signature.is_none() || provided.is_some() || existing.is_none(),
            )
        }
        NewSchedule::Plain(_) => (None, None, true),
    };
    // Editing a title or prompt must not postpone (or resurrect) a due run: only schedule and
    // enabled changes restart the clock.
    let unchanged = existing_schedule
        .as_ref()
        .zip(existing.as_ref())
        .is_some_and(|(before, stored)| stored.enabled == input.enabled && before.is_same(&parsed));
    if !unchanged {
        require_future_once(input.enabled, &parsed, now, zone, &id)?;
    }
    let next_run_at = match (&existing, unchanged) {
        (Some(stored), true) => stored.next_run_at.clone(),
        _ => schedule::next_run_at(input.enabled, &parsed, now, zone),
    };
    let now_iso = iso(now);
    let kept_schedule = existing
        .as_ref()
        .filter(|_| unchanged)
        .map(|stored| stored.schedule.to_string());
    let unbound_thread = existing
        .as_ref()
        .filter(|_| thread_id.is_none() && input.unbind_thread)
        .and_then(|stored| stored.thread_id.clone());
    let saved = tx
        .query_row(
            "INSERT INTO scheduled_tasks (task_id,title,prompt,enabled,schedule_json,project_id,thread_id,thread_mode,
                workspace_strategy_json,model_selection_json,runtime_mode,interaction_mode,created_by,creation_source,
                created_at,updated_at,next_run_at,last_run_at,last_run_status,last_run_error,run_count,webhook_token,
                webhook_secret)
             SELECT ?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23
             WHERE ?24 = 1 OR EXISTS (SELECT 1 FROM scheduled_tasks WHERE task_id = ?1)
             ON CONFLICT (task_id) DO UPDATE SET
               title = excluded.title, prompt = excluded.prompt, enabled = excluded.enabled,
               schedule_json = excluded.schedule_json, project_id = excluded.project_id,
               -- A first run may bind the thread while this save is in flight, so a save without a
               -- thread keeps any thread but the one it unbinds.
               thread_id = CASE
                 WHEN excluded.thread_mode = 'new_thread' THEN NULL
                 WHEN excluded.project_id != scheduled_tasks.project_id THEN excluded.thread_id
                 ELSE COALESCE(excluded.thread_id, NULLIF(scheduled_tasks.thread_id, ?25))
               END,
               thread_mode = excluded.thread_mode,
               workspace_strategy_json = excluded.workspace_strategy_json,
               model_selection_json = excluded.model_selection_json,
               runtime_mode = excluded.runtime_mode, interaction_mode = excluded.interaction_mode,
               updated_at = excluded.updated_at,
               -- Keep a next_run_at that a finishing run moved during this save, unless another edit
               -- changed the schedule or enabled state meanwhile.
               next_run_at = CASE
                 WHEN ?26 = 1
                   AND scheduled_tasks.schedule_json IN (excluded.schedule_json, ?27)
                   AND scheduled_tasks.enabled = excluded.enabled
                 THEN scheduled_tasks.next_run_at
                 ELSE excluded.next_run_at
               END,
               -- Only rotate changes a live token, so a save racing a rotation cannot bring the old URL back.
               webhook_token = CASE
                 WHEN excluded.webhook_token IS NULL THEN NULL
                 ELSE COALESCE(scheduled_tasks.webhook_token, excluded.webhook_token)
               END,
               webhook_secret = CASE WHEN ?28 = 1 THEN excluded.webhook_secret ELSE scheduled_tasks.webhook_secret END
             RETURNING task_id",
            params![
                id, input.title, input.prompt, input.enabled, schedule.to_string(), input.project_id, thread_id,
                thread_mode, workspace_strategy.to_string(), input.model_selection.to_string(),
                input.runtime_mode, input.interaction_mode,
                existing.as_ref().map_or_else(|| input.created_by.as_deref().unwrap_or("user"), |stored| stored.created_by.as_str()),
                input.creation_source.as_deref().unwrap_or("web"),
                existing.as_ref().map_or(now_iso.as_str(), |stored| stored.created_at.as_str()), now_iso,
                next_run_at,
                existing.as_ref().and_then(|stored| stored.last_run_at.as_deref()),
                existing.as_ref().map_or("never", |stored| stored.last_run_status.as_str()),
                existing.as_ref().and_then(|stored| stored.last_run_error.as_deref()),
                existing.as_ref().map_or(0, |stored| stored.run_count),
                token, secret, !input.require_existing, unbound_thread, kept_schedule.is_some(), kept_schedule,
                secret_changed,
            ],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| {
            eprintln!("Could not save schedule task {id}: {error}");
            TaskError::new("Could not save schedule task.", &id)
        })?;
    if saved.is_none() {
        return Err(TaskError::new("Schedule task not found.", &id).into());
    }
    tx.commit()?;
    task(db, &id, policy)
}

/// Node's `setEnabled`.
fn set_enabled(
    db: &mut Connection,
    id: &str,
    enabled: bool,
    now: DateTime<Utc>,
    zone: Tz,
    policy: &Policy,
) -> Result<Value> {
    // One transaction from the read to the write, so a save that lands between them cannot have its
    // next run overwritten by one worked out from the schedule it replaced.
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let existing =
        Stored::read(&tx, id)?.ok_or_else(|| TaskError::new("Schedule task not found.", id))?;
    let parsed = existing.parsed(id)?;
    if existing.enabled == enabled {
        return task(&tx, id, policy);
    }
    if enabled
        && parsed == Schedule::Webhook
        && let Some(block) = &policy.webhook_block
    {
        return Err(TaskError::new(block.clone(), id).into());
    }
    if enabled
        && existing.thread_id.is_none()
        && let Some(denial) = policy.runtime_denial(&existing.runtime_mode)
    {
        return Err(TaskError::new(denial, id).into());
    }
    require_future_once(enabled, &parsed, now, zone, id)?;
    let next = schedule::next_run_at(enabled, &parsed, now, zone);
    // A task deleted since the read is a visible not-found, not a false success.
    let updated = tx.execute(
        "UPDATE scheduled_tasks SET enabled=?1, next_run_at=?2, updated_at=?3 WHERE task_id=?4",
        params![enabled, next, iso(now), id],
    )?;
    if updated == 0 {
        return Err(TaskError::new("Schedule task not found.", id).into());
    }
    tx.commit()?;
    task(db, id, policy)
}

/// Node's `delete`: a task that is already gone is deleted all the same.
fn delete(db: &mut Connection, id: &str) -> Result<Value> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "DELETE FROM scheduled_task_webhook_deliveries WHERE task_id=?1",
        [id],
    )?;
    tx.execute("DELETE FROM scheduled_tasks WHERE task_id=?1", [id])?;
    tx.commit()?;
    Ok(json!({ "id": id }))
}

fn run_now(dir: &Path, id: &str, policy: &Policy) -> Result<Value> {
    runner::run_now(dir, id)?;
    task(&runner::open(dir)?, id, policy)
}

/// The task id a payload names.
fn named(payload: &Value) -> Option<String> {
    payload["id"]
        .as_str()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

/// The optional flag clients send when they decode any delivery outcome; anything else is refused.
fn accept_any_outcome(payload: &Value) -> Option<bool> {
    match payload.get("acceptAnyOutcome") {
        None => Some(false),
        Some(flag) => flag.as_bool(),
    }
}

/// One `scheduledTasks.*` call. `None` is a payload the contract refuses.
pub(in crate::serve) fn call(
    dir: &Path,
    tag: &str,
    payload: &Value,
) -> Option<std::result::Result<Value, TaskError>> {
    let (now, zone, policy) = (Utc::now(), schedule::local_zone(), Policy::installed());
    let (generic, id, result): (&str, Option<String>, Result<Value>) = match tag {
        "scheduledTasks.upsert" => {
            let input = Upsert::parse(payload)?;
            let result =
                runner::open(dir).and_then(|mut db| upsert(&mut db, &input, now, zone, &policy));
            ("Could not save schedule task.", input.id, result)
        }
        "scheduledTasks.setEnabled" => {
            let (id, enabled) = (named(payload)?, payload["enabled"].as_bool()?);
            let result = runner::open(dir)
                .and_then(|mut db| set_enabled(&mut db, &id, enabled, now, zone, &policy));
            ("Could not update schedule task.", Some(id), result)
        }
        "scheduledTasks.delete" => {
            let id = named(payload)?;
            let result = runner::open(dir).and_then(|mut db| delete(&mut db, &id));
            if result.is_ok() {
                webhook::forget_task(&id);
            }
            ("Could not delete schedule task.", Some(id), result)
        }
        "scheduledTasks.rotateWebhookToken" => {
            let id = named(payload)?;
            let result = runner::open(dir)
                .and_then(|db| webhook::rotate(&db, &id, policy.webhook_block.as_deref()));
            ("Could not rotate webhook token.", Some(id), result)
        }
        "scheduledTasks.listWebhookDeliveries" => {
            let (id, any) = (named(payload)?, accept_any_outcome(payload)?);
            let result = runner::open(dir).and_then(|db| webhook::list_deliveries(&db, &id, any));
            ("Could not list webhook deliveries.", Some(id), result)
        }
        "scheduledTasks.getWebhookDelivery" => {
            let id = named(payload)?;
            let delivery = payload["deliveryId"].as_str().map(str::trim).filter(|id| !id.is_empty())?;
            let any = accept_any_outcome(payload)?;
            let result =
                runner::open(dir).and_then(|db| webhook::get_delivery(&db, &id, delivery, any));
            ("Could not load webhook delivery.", Some(id), result)
        }
        "scheduledTasks.runNow" => {
            let id = named(payload)?;
            let result = run_now(dir, &id, &policy);
            ("Could not run schedule task.", Some(id), result)
        }
        _ => return None,
    };
    Some(result.map_err(|error| match error.downcast::<TaskError>() {
        Ok(error) => *error,
        Err(error) => {
            eprintln!("{generic} {error}");
            TaskError {
                message: generic.to_owned(),
                task_id: id,
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    const UTC: Tz = chrono_tz::UTC;
    const NOW: &str = "2026-12-08T10:00:00.000Z";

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
             CREATE TABLE scheduled_task_webhook_deliveries (delivery_id TEXT PRIMARY KEY, task_id TEXT NOT NULL);
             CREATE TABLE projection_projects (project_id TEXT PRIMARY KEY, workspace_root TEXT NOT NULL);
             CREATE TABLE orchestration_v2_projection_threads (thread_id TEXT PRIMARY KEY, project_id TEXT NOT NULL,
                archived_at TEXT, deleted_at TEXT);
             INSERT INTO orchestration_v2_projection_threads VALUES ('live','project-1',NULL,NULL),
                ('elsewhere','project-2',NULL,NULL), ('archived','project-1','2026-12-01T00:00:00.000Z',NULL),
                ('deleted','project-1',NULL,'2026-12-01T00:00:00.000Z');",
        )
        .unwrap();
        db
    }

    fn at(offset: Duration) -> DateTime<Utc> {
        schedule::parse_iso(NOW).unwrap() + offset
    }

    fn input(changes: Value) -> Upsert {
        let mut payload = json!({
            "title": "Digest", "prompt": "Summarize", "enabled": true,
            "schedule": {"type": "interval", "everyMs": 300000}, "projectId": "project-1",
            "workspaceStrategy": {"type": "root"},
            "modelSelection": {"instanceId": "codex", "model": "gpt-test"},
            "runtimeMode": "full-access", "interactionMode": "default",
        });
        for (key, value) in changes.as_object().unwrap() {
            payload[key] = value.clone();
        }
        Upsert::parse(&payload).unwrap()
    }

    fn save(db: &mut Connection, changes: Value, now: DateTime<Utc>) -> Result<Value> {
        upsert(db, &input(changes), now, UTC, &Policy::default())
    }

    fn saved(db: &mut Connection, changes: Value, now: DateTime<Utc>) -> Value {
        save(db, changes, now).unwrap()["task"].take()
    }

    fn refused(result: Result<Value>) -> String {
        result.unwrap_err().downcast::<TaskError>().unwrap().message
    }

    #[test]
    fn creating_stores_the_task_in_nodes_shape_and_starts_its_clock() {
        let mut db = db();
        let task = saved(&mut db, json!({"commandId": "cmd-1"}), at(Duration::zero()));
        assert_eq!(task["id"], "scheduled-task:cmd-1");
        assert_eq!(
            task,
            json!({
                "id": "scheduled-task:cmd-1", "title": "Digest", "prompt": "Summarize", "enabled": true,
                "schedule": {"type": "interval", "everyMs": 300000}, "projectId": "project-1", "threadId": null,
                "threadMode": "new_thread", "workspaceStrategy": {"type": "root"},
                "modelSelection": {"instanceId": "codex", "model": "gpt-test"},
                "runtimeMode": "full-access", "interactionMode": "default", "createdBy": "user",
                "creationSource": "web", "createdAt": NOW, "updatedAt": NOW, "nextRunAt": "2026-12-08T10:05:00.000Z",
                "lastRunAt": null, "lastRunStatus": "never", "lastRunError": null, "runCount": 0,
            })
        );
        // No id and no command id: a fresh one.
        let other = saved(&mut db, json!({}), at(Duration::zero()));
        assert!(other["id"].as_str().unwrap().starts_with("scheduled-task:"));
        assert_ne!(other["id"], task["id"]);
        // The same command id replays the same task instead of adding one.
        saved(
            &mut db,
            json!({"commandId": "cmd-1", "title": "Renamed"}),
            at(Duration::minutes(1)),
        );
        let count: i64 = db
            .query_row("SELECT count(*) FROM scheduled_tasks", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 2);
    }

    #[test]
    fn editing_keeps_the_pending_run_unless_the_schedule_or_enabled_state_changed() {
        let mut db = db();
        let id = "scheduled-task:edit";
        saved(&mut db, json!({"id": id}), at(Duration::zero()));
        db.execute(
            "UPDATE scheduled_tasks SET last_run_at=?1, last_run_status='succeeded', run_count=3, created_by='agent'",
            [NOW],
        )
        .unwrap();
        // A later edit of the title and prompt alone leaves next_run_at and the run state where they were.
        let edited = saved(
            &mut db,
            json!({"id": id, "title": "New", "prompt": "Other", "createdBy": "system"}),
            at(Duration::minutes(2)),
        );
        assert_eq!(
            (edited["title"].as_str(), edited["prompt"].as_str()),
            (Some("New"), Some("Other"))
        );
        assert_eq!(edited["nextRunAt"], "2026-12-08T10:05:00.000Z");
        assert_eq!(edited["updatedAt"], "2026-12-08T10:02:00.000Z");
        assert_eq!(edited["createdAt"], NOW);
        assert_eq!(
            (
                edited["lastRunStatus"].as_str(),
                edited["runCount"].as_i64()
            ),
            (Some("succeeded"), Some(3))
        );
        assert_eq!(edited["createdBy"], "agent");
        // An interval of the same effective length is the same schedule.
        let same = saved(
            &mut db,
            json!({"id": id, "schedule": {"type": "interval", "everyMs": 300000}}),
            at(Duration::minutes(3)),
        );
        assert_eq!(same["nextRunAt"], "2026-12-08T10:05:00.000Z");
        // A new schedule restarts the clock from now.
        let changed = saved(
            &mut db,
            json!({"id": id, "schedule": {"type": "interval", "everyMs": 600000}}),
            at(Duration::minutes(4)),
        );
        assert_eq!(changed["nextRunAt"], "2026-12-08T10:14:00.000Z");
        // Pausing clears it and resuming restarts it.
        let paused = saved(
            &mut db,
            json!({"id": id, "enabled": false, "schedule": {"type": "interval", "everyMs": 600000}}),
            at(Duration::minutes(5)),
        );
        assert_eq!(
            (paused["enabled"].as_bool(), paused["nextRunAt"].is_null()),
            (Some(false), true)
        );
        let resumed = saved(
            &mut db,
            json!({"id": id, "schedule": {"type": "interval", "everyMs": 600000}}),
            at(Duration::minutes(6)),
        );
        assert_eq!(resumed["nextRunAt"], "2026-12-08T10:16:00.000Z");
    }

    #[test]
    fn a_past_one_time_run_is_refused_unless_it_is_left_as_it_was() {
        let mut db = db();
        let past = json!({"type": "once", "runAt": "2026-12-08T09:00:00Z"});
        assert_eq!(
            refused(save(
                &mut db,
                json!({"id": "past", "schedule": past}),
                at(Duration::zero())
            )),
            "The run time has passed. Pick a time in the future."
        );
        let count: i64 = db
            .query_row("SELECT count(*) FROM scheduled_tasks", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
        // Paused, a past time can be saved; so can an edit that leaves it alone.
        let paused = json!({"id": "past", "schedule": past, "enabled": false});
        saved(&mut db, paused.clone(), at(Duration::zero()));
        saved(
            &mut db,
            json!({"id": "past", "schedule": past, "enabled": false, "title": "Renamed"}),
            at(Duration::zero()),
        );
        // Resuming it is the schedule change that is refused.
        assert_eq!(
            refused(save(
                &mut db,
                json!({"id": "past", "schedule": past}),
                at(Duration::zero())
            )),
            "The run time has passed. Pick a time in the future."
        );
        let future = saved(
            &mut db,
            json!({"id": "soon", "schedule": {"type": "once", "runAt": "2026-12-08T13:00:00+02:00"}}),
            at(Duration::zero()),
        );
        assert_eq!(future["schedule"]["runAt"], "2026-12-08T11:00:00.000Z");
    }

    #[test]
    fn a_worktree_on_a_folder_that_is_not_a_git_repository_is_saved_and_shown_as_root() {
        let mut db = db();
        let plain = tempfile::tempdir().unwrap();
        let repository = tempfile::tempdir().unwrap();
        assert!(
            std::process::Command::new("git")
                .arg("init")
                .arg("-q")
                .arg(repository.path())
                .status()
                .unwrap()
                .success()
        );
        for (project, root) in [("plain", plain.path()), ("repo", repository.path())] {
            db.execute(
                "INSERT INTO projection_projects VALUES (?1,?2)",
                rusqlite::params![project, root.to_str().unwrap()],
            )
            .unwrap();
        }
        let worktree = json!({"type": "worktree", "baseRef": "main", "branch": "topic"});
        let strategy = |db: &mut Connection, project: &str, strategy: &Value| {
            let id = format!("scheduled-task:{project}");
            let task = saved(
                db,
                json!({"id": id, "projectId": project, "workspaceStrategy": strategy}),
                at(Duration::zero()),
            );
            let stored: String = db
                .query_row(
                    "SELECT workspace_strategy_json FROM scheduled_tasks WHERE task_id=?1",
                    [&id],
                    |row| row.get(0),
                )
                .unwrap();
            // What is answered is what is stored.
            assert_eq!(
                serde_json::from_str::<Value>(&stored).unwrap(),
                task["workspaceStrategy"]
            );
            task["workspaceStrategy"].clone()
        };
        assert_eq!(
            strategy(&mut db, "plain", &worktree),
            json!({"type": "root"})
        );
        assert_eq!(strategy(&mut db, "repo", &worktree), worktree);
        // Named repositories get worktrees whether or not the folder is a repository; other
        // strategies and projects the table does not know are left alone.
        let named =
            json!({"type": "worktree", "baseRef": "main", "repositories": [{"path": "/a"}]});
        assert_eq!(strategy(&mut db, "plain", &named), named);
        let existing = json!({"type": "existing_worktree", "worktreePath": "/w"});
        assert_eq!(strategy(&mut db, "plain", &existing), existing);
        assert_eq!(strategy(&mut db, "unknown", &worktree), worktree);
    }

    #[test]
    fn a_fresh_session_task_is_refused_when_saved_enabled_not_on_every_run() {
        let mut db = db();
        let message = "Automations that start each run in a fresh session are not supported by this server yet.";
        let fresh = json!({"id": "scheduled-task:fresh", "threadMode": "fresh_session"});
        assert_eq!(
            refused(save(&mut db, fresh.clone(), at(Duration::zero()))),
            message
        );
        let count: i64 = db
            .query_row("SELECT count(*) FROM scheduled_tasks", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
        // Paused, it can still be kept (a Node-saved one can be edited or turned off) but not resumed.
        let paused =
            json!({"id": "scheduled-task:fresh", "threadMode": "fresh_session", "enabled": false});
        let kept = saved(&mut db, paused, at(Duration::zero()));
        assert_eq!(kept["threadMode"], "fresh_session");
        assert_eq!(
            refused(save(
                &mut db,
                json!({"id": "scheduled-task:fresh"}),
                at(Duration::zero())
            )),
            message
        );
    }

    #[test]
    fn setting_enabled_reads_and_writes_under_one_write_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sqlite");
        let mut db = Connection::open(&path).unwrap();
        let schema: String = self::db()
            .query_row(
                "SELECT group_concat(sql, ';') FROM sqlite_master WHERE type='table'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        db.execute_batch(&schema).unwrap();
        saved(
            &mut db,
            json!({"id": "scheduled-task:lock"}),
            at(Duration::zero()),
        );
        // Another writer is mid-save: even a no-change toggle waits behind it instead of reading a
        // schedule the writer is about to replace.
        let mut writer = Connection::open(&path).unwrap();
        let held = writer
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        let error = set_enabled(
            &mut db,
            "scheduled-task:lock",
            true,
            at(Duration::zero()),
            UTC,
            &Policy::default(),
        )
        .unwrap_err();
        assert!(error.downcast_ref::<TaskError>().is_none(), "{error}");
        drop(held);
        set_enabled(
            &mut db,
            "scheduled-task:lock",
            false,
            at(Duration::minutes(1)),
            UTC,
            &Policy::default(),
        )
        .unwrap();
    }

    #[test]
    fn require_existing_refuses_a_task_that_is_gone() {
        let mut db = db();
        assert_eq!(
            refused(save(
                &mut db,
                json!({"id": "scheduled-task:gone", "requireExisting": true}),
                at(Duration::zero())
            )),
            "Schedule task not found."
        );
        let count: i64 = db
            .query_row("SELECT count(*) FROM scheduled_tasks", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
        saved(
            &mut db,
            json!({"id": "scheduled-task:gone"}),
            at(Duration::zero()),
        );
        saved(
            &mut db,
            json!({"id": "scheduled-task:gone", "requireExisting": true, "title": "Edited"}),
            at(Duration::zero()),
        );
    }

    #[test]
    fn threads_are_bound_checked_and_released_like_nodes_upsert() {
        let mut db = db();
        let id = "scheduled-task:thread";
        let bound = saved(
            &mut db,
            json!({"id": id, "threadId": "live"}),
            at(Duration::zero()),
        );
        // Binding a thread to a new-thread task continues it.
        assert_eq!(
            (bound["threadId"].as_str(), bound["threadMode"].as_str()),
            (Some("live"), Some("continue"))
        );
        // A form that saves no thread keeps the stored one, which a first run may have bound.
        let kept = saved(&mut db, json!({"id": id}), at(Duration::zero()));
        assert_eq!(kept["threadId"], "live");
        let kept = saved(
            &mut db,
            json!({"id": id, "threadId": null}),
            at(Duration::zero()),
        );
        assert_eq!(kept["threadId"], "live");
        // Clearing the thread is explicit, and the next run starts one.
        let cleared = saved(
            &mut db,
            json!({"id": id, "unbindThread": true}),
            at(Duration::zero()),
        );
        assert_eq!(cleared["threadId"], Value::Null);
        for (thread, message) in [
            ("missing", "That thread no longer exists."),
            ("deleted", "That thread no longer exists."),
            (
                "archived",
                "That thread is archived. Unarchive it or pick another destination.",
            ),
            ("elsewhere", "That thread belongs to a different project."),
        ] {
            assert_eq!(
                refused(save(
                    &mut db,
                    json!({"id": id, "threadId": thread}),
                    at(Duration::zero())
                )),
                message
            );
        }
        // A task already on a thread that has since been archived stays editable.
        saved(
            &mut db,
            json!({"id": id, "threadId": "live"}),
            at(Duration::zero()),
        );
        db.execute("UPDATE orchestration_v2_projection_threads SET archived_at='2026-12-02T00:00:00.000Z' WHERE thread_id='live'", []).unwrap();
        assert_eq!(
            saved(
                &mut db,
                json!({"id": id, "title": "Still editable"}),
                at(Duration::zero())
            )["threadId"],
            "live"
        );
        // A new-thread mode drops the binding; moving projects leaves a bound thread behind.
        let fresh = saved(
            &mut db,
            json!({"id": id, "threadMode": "new_thread"}),
            at(Duration::zero()),
        );
        assert_eq!(
            (fresh["threadId"].as_str(), fresh["threadMode"].as_str()),
            (None, Some("new_thread"))
        );
        db.execute("UPDATE orchestration_v2_projection_threads SET archived_at=NULL WHERE thread_id='live'", []).unwrap();
        saved(
            &mut db,
            json!({"id": id, "threadId": "live"}),
            at(Duration::zero()),
        );
        let moved = saved(
            &mut db,
            json!({"id": id, "projectId": "project-2"}),
            at(Duration::zero()),
        );
        assert_eq!(
            (moved["threadId"].as_str(), moved["projectId"].as_str()),
            (None, Some("project-2"))
        );
    }

    #[test]
    fn a_managed_policy_stops_webhook_tasks_and_over_broad_runtime_modes_on_save() {
        let mut db = db();
        let policy = Policy {
            webhook_block: Some("Example Corp's policy does not allow webhook tasks.".into()),
            max_runtime_mode: Some(("Example Corp".into(), "auto-accept-edits".into())),
        };
        let webhook = input(json!({"schedule": {"type": "webhook"}}));
        assert_eq!(
            refused(upsert(
                &mut db,
                &webhook,
                at(Duration::zero()),
                UTC,
                &policy
            )),
            "Example Corp's policy does not allow webhook tasks."
        );
        let paused_webhook = input(json!({"schedule": {"type": "webhook"}, "enabled": false}));
        upsert(&mut db, &paused_webhook, at(Duration::zero()), UTC, &policy).unwrap();
        assert_eq!(
            refused(upsert(
                &mut db,
                &input(json!({})),
                at(Duration::zero()),
                UTC,
                &policy
            )),
            "Example Corp limits threads to Auto-accept edits."
        );
        upsert(
            &mut db,
            &input(json!({"runtimeMode": "approval-required"})),
            at(Duration::zero()),
            UTC,
            &policy,
        )
        .unwrap();
        // A task bound to a thread runs in that thread's mode, so the ceiling does not apply.
        upsert(
            &mut db,
            &input(json!({"threadId": "live"})),
            at(Duration::zero()),
            UTC,
            &policy,
        )
        .unwrap();
        upsert(
            &mut db,
            &input(json!({"enabled": false})),
            at(Duration::zero()),
            UTC,
            &policy,
        )
        .unwrap();
    }

    #[test]
    fn webhook_tasks_get_a_token_once_and_keep_their_secret_unless_a_new_one_is_sent() {
        let mut db = db();
        let id = "scheduled-task:hook";
        let signed = |secret: Option<&str>| {
            let mut signature = json!({"header": "X-Sig", "encoding": "hex", "prefix": "sha256="});
            if let Some(secret) = secret {
                signature["secret"] = secret.into();
            }
            json!({"id": id, "schedule": {"type": "webhook", "signature": signature}})
        };
        assert_eq!(
            refused(save(&mut db, signed(None), at(Duration::zero()))),
            "A webhook signature check needs a signing secret."
        );
        let task = saved(&mut db, signed(Some("s3cret")), at(Duration::zero()));
        assert_eq!(task["nextRunAt"], Value::Null);
        assert_eq!(
            task["schedule"]["signature"],
            json!({"header": "x-sig", "encoding": "hex", "prefix": "sha256="})
        );
        assert_eq!(task["webhook"]["hasSecret"], true);
        let credentials = |db: &Connection| -> (String, Option<String>) {
            db.query_row(
                "SELECT webhook_token,webhook_secret FROM scheduled_tasks",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
        };
        let (token, secret) = credentials(&db);
        assert_eq!((token.len(), secret.as_deref()), (43, Some("s3cret")));
        assert_eq!(
            task["webhook"]["path"],
            format!("/api/hooks/scheduled-task%3Ahook/{token}")
        );
        // Saved again without a secret, the check keeps the stored one and the URL does not change.
        saved(&mut db, signed(None), at(Duration::minutes(1)));
        assert_eq!(credentials(&db), (token.clone(), Some("s3cret".into())));
        saved(&mut db, signed(Some("rotated")), at(Duration::minutes(2)));
        assert_eq!(credentials(&db), (token.clone(), Some("rotated".into())));
        // Dropping the signature check drops the secret; a plain task has no URL token.
        saved(
            &mut db,
            json!({"id": id, "schedule": {"type": "webhook"}}),
            at(Duration::minutes(3)),
        );
        assert_eq!(credentials(&db), (token, None));
        saved(&mut db, json!({"id": id}), at(Duration::minutes(4)));
        let plain: (Option<String>, Option<String>) = db
            .query_row(
                "SELECT webhook_token,webhook_secret FROM scheduled_tasks",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(plain, (None, None));
        let by_reference = json!({"id": id, "schedule": {"type": "webhook", "signature": {
            "header": "x", "encoding": "hex", "prefix": "", "secretRef": "ref-1"}}});
        assert_eq!(
            refused(save(&mut db, by_reference, at(Duration::zero()))),
            "Secret requests are not available on this server yet."
        );
    }

    #[test]
    fn setting_enabled_restarts_or_clears_the_clock() {
        let mut db = db();
        let id = "scheduled-task:toggle";
        saved(&mut db, json!({"id": id}), at(Duration::zero()));
        let policy = Policy::default();
        let paused = set_enabled(&mut db, id, false, at(Duration::minutes(1)), UTC, &policy)
            .unwrap()["task"]
            .take();
        assert_eq!(
            (paused["enabled"].as_bool(), paused["nextRunAt"].is_null()),
            (Some(false), true)
        );
        assert_eq!(paused["updatedAt"], "2026-12-08T10:01:00.000Z");
        let resumed = set_enabled(&mut db, id, true, at(Duration::minutes(2)), UTC, &policy)
            .unwrap()["task"]
            .take();
        assert_eq!(resumed["nextRunAt"], "2026-12-08T10:07:00.000Z");
        // Setting what it already is changes nothing, not even updated_at.
        let same = set_enabled(&mut db, id, true, at(Duration::minutes(3)), UTC, &policy).unwrap()
            ["task"]
            .take();
        assert_eq!(same["updatedAt"], "2026-12-08T10:02:00.000Z");
        assert_eq!(
            refused(set_enabled(
                &mut db,
                "scheduled-task:none",
                true,
                at(Duration::zero()),
                UTC,
                &policy
            )),
            "Schedule task not found."
        );
    }

    #[test]
    fn resuming_is_refused_for_a_past_one_time_task_and_under_a_managed_policy() {
        let mut db = db();
        let past = json!({"type": "once", "runAt": "2026-12-08T09:00:00Z"});
        saved(
            &mut db,
            json!({"id": "past", "schedule": past, "enabled": false}),
            at(Duration::zero()),
        );
        let policy = Policy::default();
        assert_eq!(
            refused(set_enabled(
                &mut db,
                "past",
                true,
                at(Duration::zero()),
                UTC,
                &policy
            )),
            "The run time has passed. Pick a time in the future."
        );
        saved(
            &mut db,
            json!({"id": "hook", "schedule": {"type": "webhook"}, "enabled": false}),
            at(Duration::zero()),
        );
        let blocked = Policy {
            webhook_block: Some("Corp's policy does not allow webhook tasks.".into()),
            ..Policy::default()
        };
        assert_eq!(
            refused(set_enabled(
                &mut db,
                "hook",
                true,
                at(Duration::zero()),
                UTC,
                &blocked
            )),
            "Corp's policy does not allow webhook tasks."
        );
        saved(
            &mut db,
            json!({"id": "full", "enabled": false}),
            at(Duration::zero()),
        );
        let capped = Policy {
            max_runtime_mode: Some(("Corp".into(), "auto".into())),
            ..Policy::default()
        };
        assert_eq!(
            refused(set_enabled(
                &mut db,
                "full",
                true,
                at(Duration::zero()),
                UTC,
                &capped
            )),
            "Corp limits threads to Auto."
        );
        // Pausing is always allowed.
        set_enabled(&mut db, "hook", false, at(Duration::zero()), UTC, &blocked).unwrap();
    }

    #[test]
    fn deleting_removes_the_task_and_its_deliveries_and_forgives_a_missing_one() {
        let mut db = db();
        let id = "scheduled-task:delete";
        saved(&mut db, json!({"id": id}), at(Duration::zero()));
        saved(
            &mut db,
            json!({"id": "scheduled-task:keep"}),
            at(Duration::zero()),
        );
        db.execute_batch(
            "INSERT INTO scheduled_task_webhook_deliveries VALUES ('d1','scheduled-task:delete'),('d2','scheduled-task:keep')",
        )
        .unwrap();
        assert_eq!(delete(&mut db, id).unwrap(), json!({"id": id}));
        assert_eq!(delete(&mut db, id).unwrap(), json!({"id": id}));
        let left: Vec<String> = db
            .prepare("SELECT task_id FROM scheduled_tasks UNION ALL SELECT delivery_id FROM scheduled_task_webhook_deliveries")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(left, ["scheduled-task:keep", "d2"]);
    }

    #[test]
    fn calls_answer_with_nodes_errors_and_refuse_payloads_the_contract_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let file = Connection::open(dir.path().join("statev2.sqlite")).unwrap();
        let schema: String = db()
            .query_row("SELECT group_concat(sql, ';') FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'", [], |row| row.get(0))
            .unwrap();
        file.execute_batch(&schema).unwrap();
        let call = |tag: &str, payload: Value| call(dir.path(), tag, &payload);
        assert!(call("scheduledTasks.setEnabled", json!({"id": "x"})).is_none());
        assert!(
            call(
                "scheduledTasks.setEnabled",
                json!({"id": " ", "enabled": true})
            )
            .is_none()
        );
        assert!(call("scheduledTasks.delete", json!({})).is_none());
        assert!(call("scheduledTasks.runNow", json!({"id": 3})).is_none());
        assert!(call("scheduledTasks.upsert", json!({"title": "x"})).is_none());
        assert!(call("scheduledTasks.rotateWebhookToken", json!({})).is_none());
        assert!(call("scheduledTasks.listWebhookDeliveries", json!({"id": "x", "acceptAnyOutcome": "yes"})).is_none());
        assert!(call("scheduledTasks.getWebhookDelivery", json!({"id": "x", "deliveryId": " "})).is_none());
        let missing = call(
            "scheduledTasks.setEnabled",
            json!({"id": " scheduled-task:none ", "enabled": true}),
        )
        .unwrap()
        .unwrap_err();
        assert_eq!(
            (missing.message.as_str(), missing.task_id.as_deref()),
            ("Schedule task not found.", Some("scheduled-task:none"))
        );
        let missing = call(
            "scheduledTasks.runNow",
            json!({"id": "scheduled-task:none"}),
        )
        .unwrap()
        .unwrap_err();
        assert_eq!(missing.message, "Schedule task not found.");
        // A database that cannot be written reports Node's generic wording, not its internals.
        file.execute_batch("DROP TABLE scheduled_tasks").unwrap();
        let broken = call("scheduledTasks.delete", json!({"id": "scheduled-task:a"}))
            .unwrap()
            .unwrap_err();
        assert_eq!(
            (broken.message.as_str(), broken.task_id.as_deref()),
            ("Could not delete schedule task.", Some("scheduled-task:a"))
        );
    }
}
