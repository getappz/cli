use axum::http::StatusCode;
use chrono::{SecondsFormat, Utc};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{ffi::OsString, io::Read, path::Path, process::ExitCode, time::Duration};
use uuid::Uuid;

pub(crate) const PATH: &str = "/api/projects/coordinate";
pub(crate) const MAX_REQUEST: usize = 256 * 1024;
type Result<T> = std::result::Result<T, StatusCode>;
mod dispatch;

#[derive(Deserialize)]
#[serde(
    tag = "operation",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum Operation {
    Overview,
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
    },
    UpdateTask {
        task_id: String,
        status: TaskStatus,
        thread_id: Option<String>,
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
    thread_id: Option<String>,
    created_at: String,
    updated_at: String,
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

pub(crate) fn is_overview(input: &Value) -> bool {
    input.get("operation").and_then(Value::as_str) == Some("overview")
}

pub(crate) fn apply(dir: &Path, main: &Transaction<'_>, mut input: Value) -> Result<Value> {
    let fields = input.as_object_mut().ok_or(StatusCode::BAD_REQUEST)?;
    let project = fields
        .remove("projectId")
        .and_then(|id| id.as_str().map(str::to_owned))
        .ok_or(StatusCode::BAD_REQUEST)?;
    nonblank(&project)?;
    let expected = fields.remove("expectedRevision");
    let operation: Operation =
        serde_json::from_value(input).map_err(|_| StatusCode::BAD_REQUEST)?;
    let read = matches!(operation, Operation::Overview);
    let expected = match (read, expected) {
        (true, None) => None,
        (false, Some(revision)) => Some(revision.as_u64().ok_or(StatusCode::BAD_REQUEST)?),
        _ => return Err(StatusCode::BAD_REQUEST),
    };
    if !internal(crate::project_cli::exists(main, &project))? {
        return Err(StatusCode::NOT_FOUND);
    }

    let path = dir.join("project-coordination.sqlite");
    if read && !internal(path.try_exists())? {
        return internal(serde_json::to_value(ProjectState::default()));
    }
    let flags = if read {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    } else {
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE
    };
    let mut db = internal(Connection::open_with_flags(path, flags))?;
    internal(db.busy_timeout(Duration::from_secs(5)))?;
    let behavior = if read {
        TransactionBehavior::Deferred
    } else {
        TransactionBehavior::Immediate
    };
    let tx = internal(db.transaction_with_behavior(behavior))?;
    let version =
        internal(tx.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0)))?;
    match version {
        0 if read => return internal(serde_json::to_value(ProjectState::default())),
        0 => internal(tx.execute_batch(include_str!("project_coordination/schema.sql")))?,
        1 | 2 => (),
        _ => return Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
    if !read && version < 2 {
        internal(tx.execute_batch(include_str!("project_coordination/dispatch.sql")))?;
    }
    let stored = internal(
        tx.query_row(
            "SELECT state_json FROM project_coordination WHERE project_id=?1",
            [&project],
            |row| row.get::<_, String>(0),
        )
        .optional(),
    )?;
    let mut state: ProjectState = match stored {
        Some(raw) => internal(serde_json::from_str(&raw))?,
        None => ProjectState::default(),
    };
    let Some(expected) = expected else {
        return dispatch::overview(dir, main, &project, state);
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
            );
        }
        Operation::Launch {
            idempotency_key,
            provider_instance_id,
            model,
            task_id,
        } => {
            return dispatch::run(
                dir,
                main,
                tx,
                &project,
                state,
                expected,
                dispatch::Request::launch(idempotency_key, provider_instance_id, model, task_id),
            );
        }
        other => other,
    };
    if state.revision != expected {
        return Err(StatusCode::CONFLICT);
    }

    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    match operation {
        Operation::Overview | Operation::Send { .. } | Operation::Launch { .. } => unreachable!(),
        Operation::Instructions { text } => state.instructions = text,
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
        Operation::CreateTask { text } => {
            nonblank(&text)?;
            state.tasks.push(Task {
                id: Uuid::new_v4().to_string(),
                text,
                status: TaskStatus::Pending,
                thread_id: None,
                created_at: now.clone(),
                updated_at: now.clone(),
            });
        }
        Operation::UpdateTask {
            task_id,
            status,
            thread_id,
        } => {
            let task = state
                .tasks
                .iter_mut()
                .find(|task| task.id == task_id)
                .ok_or(StatusCode::NOT_FOUND)?;
            if let Some(thread_id) = thread_id {
                check_thread(main, &project, &thread_id)?;
                task.thread_id = Some(thread_id);
            }
            task.status = status;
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
    persist(tx, &project, state, now)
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
    let output = internal(serde_json::to_value(state))?;
    internal(tx.execute(
        "INSERT INTO project_coordination(project_id,state_json) VALUES(?1,?2)
         ON CONFLICT(project_id) DO UPDATE SET state_json=excluded.state_json",
        params![project, output.to_string()],
    ))?;
    internal(tx.commit())?;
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
                if matches!(request["operation"].as_str(), Some("send" | "launch")) {
                    return Err("Start the Rust T3 server to dispatch project work.".into());
                }
                let mut db = Connection::open_with_flags(
                    dir.join("statev2.sqlite"),
                    OpenFlags::SQLITE_OPEN_READ_ONLY,
                )?;
                let tx = db.transaction()?;
                apply(&dir, &tx, request)
                    .map_err(|status| format!("Project coordination failed ({status}).").into())
            }
            Err(error) if error.is::<crate::serve::StateDirOwned>() => {
                let scope = if is_overview(&request) {
                    "orchestration:read"
                } else {
                    "orchestration:operate"
                };
                let session =
                    crate::serve::auth::cli_session(&dir, &[scope]).map_err(|e| e.to_string())?;
                let response =
                    crate::project_cli::post(&session.origin, &session.token, PATH, &request)?;
                Ok(serde_json::from_reader(response.into_reader())?)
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
