use axum::http::StatusCode;
use chrono::{SecondsFormat, Utc};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    io::Read,
    path::Path,
    process::ExitCode,
    time::Duration,
};
use uuid::Uuid;

pub(crate) const PATH: &str = "/api/projects/coordinate";
pub(crate) const MAX_REQUEST: usize = 256 * 1024;
const SCHEMA_VERSION: u32 = 4;
type Result<T> = std::result::Result<T, StatusCode>;
mod dispatch;
pub(crate) mod linked;
pub(crate) mod references;
mod review;
pub(crate) mod schedule;

#[derive(Deserialize)]
#[serde(
    tag = "operation",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum Operation {
    Overview,
    Inbox,
    ReviewTask {
        task_id: String,
        run_id: String,
        outcome: review::Outcome,
        feedback: Option<String>,
    },
    Instructions {
        text: String,
    },
    Remember {
        text: String,
        source_thread_id: String,
    },
    EditDecision {
        decision_id: String,
        text: String,
    },
    Forget {
        decision_id: String,
    },
    CreateTask {
        text: String,
        priority: Option<TaskPriority>,
        due_at: Option<String>,
        #[serde(default)]
        dependency_ids: Vec<String>,
    },
    ScheduleTask {
        text: String,
        due_at: String,
    },
    CancelSchedule {
        schedule_id: String,
    },
    UpdateTask {
        task_id: String,
        status: Option<TaskStatus>,
        thread_id: Option<String>,
        #[serde(default, deserialize_with = "present_optional")]
        priority: Option<Option<TaskPriority>>,
        #[serde(default, deserialize_with = "present_optional")]
        due_at: Option<Option<String>>,
        dependency_ids: Option<Vec<String>>,
    },
    SelectCoordinator {
        thread_id: String,
        provider_instance_id: String,
    },
    Send {
        idempotency_key: String,
        provider_instance_id: String,
        model: String,
        text: String,
        task_id: Option<String>,
    },
    Launch {
        idempotency_key: String,
        provider_instance_id: String,
        model: String,
        task_id: String,
        linked_host: Option<linked::Destination>,
    },
    AuthorizeLinked {
        peer_session_id: String,
        allowed: bool,
    },
    ReconcileLinked {
        task_id: String,
    },
    LinkedThread {
        task_id: String,
        #[serde(default)]
        offset: u32,
    },
    AddReference {
        source_thread_id: String,
        attachment_id: String,
    },
    RemoveReference {
        reference_id: String,
    },
    ReferenceLink {
        reference_id: String,
    },
}

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ProjectState {
    revision: u64,
    instructions: String,
    decisions: Vec<Decision>,
    tasks: Vec<Task>,
    coordinator: Option<Coordinator>,
    #[serde(default)]
    references: Vec<references::Reference>,
    updated_at: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Decision {
    id: String,
    text: String,
    source_thread_id: String,
    created_at: String,
    updated_at: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Task {
    id: String,
    text: String,
    status: TaskStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    priority: Option<TaskPriority>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    due_at: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    dependency_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scheduled_for: Option<String>,
    thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    linked_worker: Option<linked::Worker>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    worker_review: Option<review::Decision>,
    created_at: String,
    updated_at: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
enum TaskPriority {
    Low,
    Medium,
    High,
    Urgent,
}

fn present_optional<'de, D, T>(deserializer: D) -> std::result::Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

fn due_at_string(due_at: chrono::DateTime<Utc>) -> String {
    due_at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn parse_due_at(due_at: &str) -> Result<chrono::DateTime<Utc>> {
    chrono::DateTime::parse_from_rfc3339(due_at)
        .map(|due| due.to_utc())
        .map_err(|_| StatusCode::BAD_REQUEST)
}

fn normalize_due_at(due_at: Option<String>) -> Result<Option<String>> {
    due_at
        .as_deref()
        .map(parse_due_at)
        .transpose()
        .map(|due| due.map(|date| date.to_rfc3339_opts(SecondsFormat::AutoSi, true)))
}

impl ProjectState {
    fn validate_dependencies(&self, task_id: Option<&str>, dependencies: &[String]) -> Result<()> {
        if dependencies.is_empty() {
            return Ok(());
        }
        let tasks: HashMap<_, _> = self
            .tasks
            .iter()
            .map(|task| (task.id.as_str(), task))
            .collect();
        let mut visited = HashSet::new();
        if dependencies.iter().any(|id| !visited.insert(id.as_str())) {
            return Err(StatusCode::BAD_REQUEST);
        }
        let mut pending: Vec<_> = visited.iter().copied().collect();
        while let Some(id) = pending.pop() {
            if Some(id) == task_id {
                return Err(StatusCode::BAD_REQUEST);
            }
            let task = tasks.get(id).ok_or(StatusCode::NOT_FOUND)?;
            pending.extend(
                task.dependency_ids
                    .iter()
                    .map(String::as_str)
                    .filter(|id| visited.insert(*id)),
            );
        }
        Ok(())
    }

    fn completed_tasks(&self) -> HashSet<&str> {
        self.tasks
            .iter()
            .filter_map(|task| {
                matches!(task.status, TaskStatus::Completed).then_some(task.id.as_str())
            })
            .collect()
    }

    fn require_dependencies(&self, task: &Task, blockers: &mut Vec<String>) -> Result<()> {
        if !task.dependency_ids.is_empty() {
            blockers.extend(task.blocked_by(&self.completed_tasks()).map(str::to_owned));
        }
        if !blockers.is_empty() {
            return Err(StatusCode::FAILED_DEPENDENCY);
        }
        Ok(())
    }
}

impl Task {
    fn review_feedback(&self) -> Option<&str> {
        if matches!(self.status, TaskStatus::Completed | TaskStatus::Canceled) {
            None
        } else {
            self.worker_review.as_ref()?.feedback.as_deref()
        }
    }

    fn blocked_by<'a>(&'a self, completed: &HashSet<&str>) -> impl Iterator<Item = &'a str> {
        self.dependency_ids
            .iter()
            .map(String::as_str)
            .filter(move |id| !completed.contains(id))
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
enum TaskStatus {
    Pending,
    Running,
    Blocked,
    Completed,
    Failed,
    Canceled,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Coordinator {
    thread_id: String,
    provider_instance_id: String,
}

fn internal<T, E>(result: std::result::Result<T, E>) -> Result<T> {
    result.map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

fn check_thread(main: &Connection, project: &str, thread: &str) -> Result<()> {
    let exists = internal(main.query_row(
        "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_threads
         WHERE project_id=?1 AND thread_id=?2 AND deleted_at IS NULL)",
        params![project, thread],
        |row| row.get::<_, bool>(0),
    ))?;
    if !exists {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(())
}

fn nonblank(value: &str) -> Result<()> {
    if value.trim().is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(())
}

pub(crate) fn is_summary(input: &Value) -> bool {
    matches!(input["operation"].as_str(), Some("overview" | "inbox"))
}

pub(crate) fn is_reference_link(input: &Value) -> bool {
    input.get("operation").and_then(Value::as_str) == Some("referenceLink")
}

fn decode(mut input: Value) -> Result<(String, Option<u64>, Operation)> {
    let fields = input.as_object_mut().ok_or(StatusCode::BAD_REQUEST)?;
    let project = fields
        .remove("projectId")
        .and_then(|id| id.as_str().map(str::to_owned))
        .ok_or(StatusCode::BAD_REQUEST)?;
    nonblank(&project)?;
    let expected = fields.remove("expectedRevision");
    let operation: Operation =
        serde_json::from_value(input).map_err(|_| StatusCode::BAD_REQUEST)?;
    let read = matches!(
        operation,
        Operation::Overview
            | Operation::Inbox
            | Operation::ReconcileLinked { .. }
            | Operation::ReferenceLink { .. }
            | Operation::LinkedThread { .. }
    );
    let expected = match (read, expected) {
        (true, None) => None,
        (false, Some(revision)) => Some(revision.as_u64().ok_or(StatusCode::BAD_REQUEST)?),
        _ => return Err(StatusCode::BAD_REQUEST),
    };
    Ok((project, expected, operation))
}

fn check_project(main: &Connection, project: &str) -> Result<()> {
    if !internal(crate::project_cli::exists(main, project))? {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(())
}

fn store_path(dir: &Path) -> std::path::PathBuf {
    dir.join("project-coordination.sqlite")
}

fn open_store(dir: &Path, read: bool) -> Result<Connection> {
    let flags = if read {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    } else {
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE
    };
    let db = internal(Connection::open_with_flags(store_path(dir), flags))?;
    internal(db.busy_timeout(Duration::from_secs(5)))?;
    let pragmas = if read {
        "PRAGMA temp_store = MEMORY;"
    } else {
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA temp_store = MEMORY;"
    };
    internal(db.execute_batch(pragmas))?;
    Ok(db)
}

fn migrate(tx: &Transaction<'_>) -> Result<()> {
    let version =
        internal(tx.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0)))?;
    match version {
        0 => internal(tx.execute_batch(include_str!("project_coordination/schema.sql")))?,
        1..=SCHEMA_VERSION => (),
        _ => return Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
    if version < 2 {
        internal(tx.execute_batch(include_str!("project_coordination/dispatch.sql")))?;
    }
    if version < 3 {
        internal(tx.execute_batch(
            "CREATE TABLE project_link_grants (
                project_id TEXT NOT NULL,
                session_id TEXT NOT NULL,
                PRIMARY KEY (project_id, session_id)
            );
            PRAGMA user_version = 3;",
        ))?;
    }
    if version < 4 {
        schedule::migrate(tx)?;
    }
    Ok(())
}

fn load_state(db: &Connection, project: &str) -> Result<ProjectState> {
    let stored = internal(
        db.query_row(
            "SELECT state_json FROM project_coordination WHERE project_id=?1",
            [project],
            |row| row.get::<_, String>(0),
        )
        .optional(),
    )?;
    stored
        .map(|raw| internal(serde_json::from_str(&raw)))
        .transpose()
        .map(Option::unwrap_or_default)
}

pub(crate) fn apply(
    dir: &Path,
    main: &Transaction<'_>,
    input: Value,
    blockers: &mut Vec<String>,
) -> Result<Value> {
    let (project, expected, operation) = decode(input)?;
    check_project(main, &project)?;
    let read = matches!(
        operation,
        Operation::Overview | Operation::Inbox | Operation::ReferenceLink { .. }
    );
    if read && !internal(store_path(dir).try_exists())? {
        return initial_read(dir, main, &project, operation);
    }
    let mut db = open_store(dir, read)?;
    let behavior = if read {
        TransactionBehavior::Deferred
    } else {
        TransactionBehavior::Immediate
    };
    let tx = internal(db.transaction_with_behavior(behavior))?;
    let version = if read {
        let version =
            internal(tx.pragma_query_value::<u32, _>(None, "user_version", |row| row.get(0)))?;
        if version == 0 {
            return initial_read(dir, main, &project, operation);
        }
        if version > SCHEMA_VERSION {
            return Err(StatusCode::INTERNAL_SERVER_ERROR);
        }
        version
    } else {
        migrate(&tx)?;
        SCHEMA_VERSION
    };
    let mut state = load_state(&tx, &project)?;
    let Some(expected) = expected else {
        return match operation {
            Operation::Overview => {
                let mut output = dispatch::overview(dir, main, &project, state)?;
                if version >= 4 {
                    output["scheduledTasks"] = serde_json::json!(schedule::list(&tx, &project)?);
                }
                if version >= 3 && output["linkedDispatchEnabled"] == true {
                    output["linkedGrants"] = serde_json::json!(linked::grants(&tx, &project)?);
                }
                Ok(output)
            }
            Operation::Inbox => review::inbox(dir, main, &project, &state),
            Operation::ReferenceLink { reference_id } => {
                references::find(dir, main, &project, &state, &reference_id)?;
                Ok(serde_json::json!({"downloadPath":references::path(&project, &reference_id)}))
            }
            _ => Err(StatusCode::BAD_REQUEST),
        };
    };
    let operation = match operation {
        Operation::Send {
            idempotency_key,
            provider_instance_id,
            model,
            text,
            task_id,
        } => {
            return dispatch::run(
                dir,
                main,
                tx,
                &project,
                state,
                expected,
                dispatch::Request::send(
                    idempotency_key,
                    provider_instance_id,
                    model,
                    text,
                    task_id,
                ),
                blockers,
            );
        }
        Operation::Launch {
            idempotency_key,
            provider_instance_id,
            model,
            task_id,
            linked_host: None,
        } => {
            return dispatch::run(
                dir,
                main,
                tx,
                &project,
                state,
                expected,
                dispatch::Request::launch(idempotency_key, provider_instance_id, model, task_id),
                blockers,
            );
        }
        other => other,
    };
    if state.revision != expected {
        return Err(StatusCode::CONFLICT);
    }

    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    let show_schedules = matches!(
        operation,
        Operation::ScheduleTask { .. } | Operation::CancelSchedule { .. }
    );
    match operation {
        Operation::Overview
        | Operation::Inbox
        | Operation::Send { .. }
        | Operation::ReferenceLink { .. } => {
            unreachable!()
        }
        Operation::Launch { .. }
        | Operation::ReconcileLinked { .. }
        | Operation::LinkedThread { .. } => {
            return Err(StatusCode::BAD_REQUEST);
        }
        Operation::AuthorizeLinked {
            peer_session_id,
            allowed,
        } => {
            linked::authorize(main, &tx, &project, &peer_session_id, allowed)?;
        }
        Operation::Instructions { text } => state.instructions = text,
        Operation::AddReference {
            source_thread_id,
            attachment_id,
        } => {
            let entry = references::Reference::new(
                dir,
                main,
                &project,
                source_thread_id,
                attachment_id,
                &now,
            )?;
            if state
                .references
                .iter()
                .any(|existing| existing.same_file(&entry))
            {
                return Err(StatusCode::CONFLICT);
            }
            state.references.push(entry);
        }
        Operation::RemoveReference { reference_id } => {
            let index = state
                .references
                .iter()
                .position(|entry| entry.id == reference_id)
                .ok_or(StatusCode::NOT_FOUND)?;
            state.references.remove(index);
        }
        Operation::Remember {
            text,
            source_thread_id,
        } => {
            nonblank(&text)?;
            check_thread(main, &project, &source_thread_id)?;
            state.decisions.push(Decision {
                id: Uuid::new_v4().to_string(),
                text,
                source_thread_id,
                created_at: now.clone(),
                updated_at: now.clone(),
            });
        }
        Operation::EditDecision { decision_id, text } => {
            nonblank(&text)?;
            let decision = state
                .decisions
                .iter_mut()
                .find(|entry| entry.id == decision_id)
                .ok_or(StatusCode::NOT_FOUND)?;
            decision.text = text;
            decision.updated_at = now.clone();
        }
        Operation::Forget { decision_id } => {
            let index = state
                .decisions
                .iter()
                .position(|entry| entry.id == decision_id)
                .ok_or(StatusCode::NOT_FOUND)?;
            state.decisions.remove(index);
        }
        Operation::ReviewTask {
            task_id,
            run_id,
            outcome,
            feedback,
        } => {
            let task = state
                .tasks
                .iter_mut()
                .find(|task| task.id == task_id)
                .ok_or(StatusCode::NOT_FOUND)?;
            review::decide(main, &project, task, run_id, outcome, feedback)?;
            task.updated_at.clone_from(&now);
        }
        Operation::CreateTask {
            text,
            priority,
            due_at,
            dependency_ids,
        } => {
            nonblank(&text)?;
            state.validate_dependencies(None, &dependency_ids)?;
            state.tasks.push(Task {
                id: Uuid::new_v4().to_string(),
                text,
                status: TaskStatus::Pending,
                priority,
                due_at: normalize_due_at(due_at)?,
                dependency_ids,
                scheduled_for: None,
                thread_id: None,
                linked_worker: None,
                worker_review: None,
                created_at: now.clone(),
                updated_at: now.clone(),
            });
        }
        Operation::ScheduleTask { text, due_at } => {
            schedule::create(main, &tx, &project, &text, &due_at)?;
        }
        Operation::CancelSchedule { schedule_id } => {
            schedule::cancel(&tx, &project, &schedule_id)?;
        }
        Operation::UpdateTask {
            task_id,
            status,
            thread_id,
            priority,
            due_at,
            dependency_ids,
        } => {
            if status.is_none()
                && thread_id.is_none()
                && priority.is_none()
                && due_at.is_none()
                && dependency_ids.is_none()
            {
                return Err(StatusCode::BAD_REQUEST);
            }
            if let Some(dependencies) = &dependency_ids {
                state.validate_dependencies(Some(&task_id), dependencies)?;
            }
            let task = state
                .tasks
                .iter_mut()
                .find(|task| task.id == task_id)
                .ok_or(StatusCode::NOT_FOUND)?;
            if let Some(thread_id) = thread_id {
                if task.linked_worker.is_some() {
                    return Err(StatusCode::CONFLICT);
                }
                check_thread(main, &project, &thread_id)?;
                task.thread_id = Some(thread_id);
            }
            if let Some(status) = status {
                task.status = status;
            }
            if let Some(priority) = priority {
                task.priority = priority;
            }
            if let Some(due_at) = due_at {
                task.due_at = normalize_due_at(due_at)?;
            }
            if let Some(dependency_ids) = dependency_ids {
                task.dependency_ids = dependency_ids;
            }
            task.updated_at = now.clone();
        }
        Operation::SelectCoordinator {
            thread_id,
            provider_instance_id,
        } => {
            nonblank(&provider_instance_id)?;
            check_thread(main, &project, &thread_id)?;
            state.coordinator = Some(Coordinator {
                thread_id,
                provider_instance_id,
            });
        }
    }
    let schedules = show_schedules
        .then(|| schedule::list(&tx, &project))
        .transpose()?;
    let mut output = persist(tx, &project, state, now)?;
    if let Some(schedules) = schedules {
        output["scheduledTasks"] = serde_json::json!(schedules);
    }
    Ok(output)
}

fn initial_read(
    dir: &Path,
    main: &Connection,
    project: &str,
    operation: Operation,
) -> Result<Value> {
    match operation {
        Operation::Overview => dispatch::overview(dir, main, project, ProjectState::default()),
        Operation::Inbox => Ok(serde_json::json!({"revision": 0, "items": []})),
        _ => Err(StatusCode::NOT_FOUND),
    }
}

fn persist(
    tx: Transaction<'_>,
    project: &str,
    mut state: ProjectState,
    now: String,
) -> Result<Value> {
    state.revision = state
        .revision
        .checked_add(1)
        .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
    state.updated_at = Some(now);
    let output = save_state(&tx, project, &state)?;
    internal(tx.commit())?;
    Ok(output)
}

fn save_state(tx: &Transaction<'_>, project: &str, state: &ProjectState) -> Result<Value> {
    let output = internal(serde_json::to_value(state))?;
    internal(tx.execute(
        "INSERT INTO project_coordination(project_id,state_json) VALUES(?1,?2)
         ON CONFLICT(project_id) DO UPDATE SET state_json=excluded.state_json",
        params![project, output.to_string()],
    ))?;
    Ok(output)
}

pub(crate) fn dispatch(args: &[OsString]) -> ExitCode {
    let run = || -> std::result::Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        let base = match args {
            [] => None,
            [flag, path] if flag == "--base-dir" => {
                Some(path.to_str().ok_or("Invalid base directory.")?)
            }
            _ => {
                return Err(
                    "Usage: t3 project coordinate [--base-dir <path>] < request.json".into(),
                );
            }
        };
        let mut bytes = Vec::new();
        std::io::stdin()
            .take((MAX_REQUEST + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_REQUEST {
            return Err("Project coordination request exceeds 256 KiB.".into());
        }
        let request: Value = serde_json::from_slice(&bytes)?;
        let dir = crate::policy_cli::state_directory(base);
        match crate::serve::ownership(&dir) {
            Ok(_owner) => {
                if matches!(
                    request["operation"].as_str(),
                    Some("send" | "launch" | "reconcileLinked" | "referenceLink" | "linkedThread")
                ) {
                    return Err("Start the Rust T3 server to dispatch project work.".into());
                }
                let mut db = Connection::open_with_flags(
                    dir.join("statev2.sqlite"),
                    OpenFlags::SQLITE_OPEN_READ_ONLY,
                )?;
                let tx = db.transaction()?;
                apply(&dir, &tx, request, &mut Vec::new())
                    .map_err(|status| format!("Project coordination failed ({status}).").into())
            }
            Err(error) if error.is::<crate::serve::StateDirOwned>() => {
                let scope = if is_summary(&request)
                    || is_reference_link(&request)
                    || linked::is_transcript(&request)
                {
                    "orchestration:read"
                } else {
                    "orchestration:operate"
                };
                let session =
                    crate::serve::auth::cli_session(&dir, &[scope]).map_err(|e| e.to_string())?;
                let response =
                    crate::project_cli::post(&session.origin, &session.token, PATH, &request)?;
                let output: Value = serde_json::from_reader(response.into_reader())?;
                if is_reference_link(&request) {
                    let path = output["downloadPath"]
                        .as_str()
                        .ok_or("Missing project reference path.")?;
                    return Ok(
                        serde_json::json!({"downloadUrl":format!("{}{path}", session.origin)}),
                    );
                }
                Ok(output)
            }
            Err(error) => Err(error.to_string().into()),
        }
    };
    match run() {
        Ok(output) => {
            println!("{output}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
