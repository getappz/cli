use super::*;
use serde_json::json;

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    internal(tx.execute_batch(
        "CREATE TABLE project_scheduled_tasks (
            id TEXT PRIMARY KEY,
            project_id TEXT NOT NULL,
            text TEXT NOT NULL,
            due_at TEXT NOT NULL,
            due_ms INTEGER NOT NULL,
            status TEXT NOT NULL CHECK (status IN ('scheduled','enqueued','canceled','skipped'))
        );
        CREATE INDEX project_scheduled_due ON project_scheduled_tasks(due_ms,id) WHERE status='scheduled';
        CREATE INDEX project_scheduled_project ON project_scheduled_tasks(project_id,due_ms,id);
        PRAGMA user_version=4;",
    ))
}

fn active(main: &Connection, project: &str) -> Result<bool> {
    internal(main.query_row(
        "SELECT EXISTS(SELECT 1 FROM projection_projects
         WHERE project_id=?1 AND deleted_at IS NULL AND archived_at IS NULL)",
        [project],
        |row| row.get(0),
    ))
}

pub(super) fn create(
    main: &Connection,
    side: &Connection,
    project: &str,
    text: &str,
    due_at: &str,
) -> Result<()> {
    if !active(main, project)? {
        return Err(StatusCode::NOT_FOUND);
    }
    nonblank(text)?;
    let due = parse_due_at(due_at)?;
    internal(side.execute(
        "INSERT INTO project_scheduled_tasks VALUES(?1,?2,?3,?4,?5,'scheduled')",
        params![
            Uuid::new_v4().to_string(),
            project,
            text,
            due_at_string(due),
            due.timestamp_millis()
        ],
    ))?;
    Ok(())
}

pub(super) fn cancel(side: &Connection, project: &str, id: &str) -> Result<()> {
    let status: String = internal(
        side.query_row(
            "SELECT status FROM project_scheduled_tasks WHERE id=?1 AND project_id=?2",
            params![id, project],
            |row| row.get(0),
        )
        .optional(),
    )?
    .ok_or(StatusCode::NOT_FOUND)?;
    if status != "scheduled" {
        return Err(StatusCode::CONFLICT);
    }
    internal(side.execute(
        "UPDATE project_scheduled_tasks SET status='canceled' WHERE id=?1",
        [id],
    ))?;
    Ok(())
}

pub(super) fn list(side: &Connection, project: &str) -> Result<Vec<Value>> {
    let mut statement = internal(side.prepare(
        "SELECT id,text,due_at,status FROM project_scheduled_tasks WHERE project_id=?1 ORDER BY due_ms,id",
    ))?;
    let rows = internal(statement.query_map([project], |row| {
        Ok(
            json!({"id":row.get::<_, String>(0)?,"text":row.get::<_, String>(1)?,
            "dueAt":row.get::<_, String>(2)?,"status":row.get::<_, String>(3)?}),
        )
    }))?;
    internal(rows.collect())
}

fn tick(dir: &Path, now: chrono::DateTime<Utc>) -> Result<()> {
    if !internal(store_path(dir).try_exists())? {
        return Ok(());
    }
    let db = open_store(dir, true)?;
    let version: u32 = internal(db.pragma_query_value(None, "user_version", |row| row.get(0)))?;
    if version != SCHEMA_VERSION {
        return Ok(());
    }
    let pending: Vec<String> = {
        let mut query = internal(db.prepare(
            "SELECT id FROM project_scheduled_tasks
             WHERE status='scheduled' AND due_ms<=?1 ORDER BY due_ms,id LIMIT 32",
        ))?;
        let rows = internal(query.query_map([now.timestamp_millis()], |row| row.get(0)))?;
        internal(rows.collect())?
    };
    if pending.is_empty() {
        return Ok(());
    }
    let mut main = internal(Connection::open_with_flags(
        dir.join("statev2.sqlite"),
        OpenFlags::SQLITE_OPEN_READ_WRITE,
    ))?;
    internal(main.busy_timeout(Duration::from_secs(5)))?;
    let mut side = open_store(dir, false)?;
    for id in pending {
        let main = internal(main.transaction_with_behavior(TransactionBehavior::Immediate))?;
        let tx = internal(side.transaction_with_behavior(TransactionBehavior::Immediate))?;
        let entry: Option<(String, String, String)> = internal(tx.query_row(
            "SELECT project_id,text,due_at FROM project_scheduled_tasks WHERE id=?1 AND status='scheduled'",
            [&id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).optional())?;
        let Some((project, text, due_at)) = entry else {
            continue;
        };
        if !active(&main, &project)? {
            internal(tx.execute(
                "UPDATE project_scheduled_tasks SET status='skipped' WHERE id=?1",
                [&id],
            ))?;
            internal(tx.commit())?;
            continue;
        }
        let mut state = load_state(&tx, &project)?;
        let timestamp = now.to_rfc3339_opts(SecondsFormat::Millis, true);
        state.tasks.push(Task {
            id: id.clone(),
            text,
            status: TaskStatus::Pending,
            priority: None,
            due_at: None,
            dependency_ids: vec![],
            scheduled_for: Some(due_at),
            thread_id: None,
            linked_worker: None,
            worker_review: None,
            created_at: timestamp.clone(),
            updated_at: timestamp.clone(),
        });
        // Delivery and the task share one commit, so a restarted timer cannot enqueue the occurrence again.
        internal(tx.execute(
            "UPDATE project_scheduled_tasks SET status='enqueued' WHERE id=?1",
            [&id],
        ))?;
        persist(tx, &project, state, timestamp)?;
    }
    Ok(())
}

pub(crate) async fn run(dir: &Path) {
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        let dir = dir.to_owned();
        match tokio::task::spawn_blocking(move || tick(&dir, Utc::now())).await {
            Ok(Ok(())) => {}
            Ok(Err(status)) => eprintln!("Project scheduler: {status}"),
            Err(error) => eprintln!("Project scheduler: {error}"),
        }
    }
}
