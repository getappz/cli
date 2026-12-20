use super::{Arc, Connection, Duration, Path, Value, json};
use rusqlite::OpenFlags;
use std::sync::atomic::Ordering;
use std::time::Instant;

mod changes;
mod commits;
mod family;
pub(crate) mod latest;
mod trim;
pub(super) use changes::changes;
pub(crate) use commits::{Commits, commits};
pub(crate) use family::pending_work;
pub(crate) use trim::Trims;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub(super) fn open(dir: &Path) -> Result<Connection> {
    let db =
        Connection::open_with_flags(dir.join("statev2.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::from_secs(5))?;
    db.set_prepared_statement_cache_capacity(200);
    db.execute_batch(
        "PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -65536;
         PRAGMA mmap_size = 268435456;",
    )?;
    Ok(db)
}

/// Runs `f` on a reader this thread keeps open, so repeat reads find their pages and statements
/// cached. `f` must not call back into a caller of this.
pub(super) fn with_cached_reader<T>(
    dir: &Path,
    f: impl FnOnce(&Connection) -> Result<T>,
) -> Result<T> {
    use std::cell::RefCell;
    use std::path::PathBuf;
    thread_local! {
        static CACHED: RefCell<Option<(PathBuf, Connection)>> = const { RefCell::new(None) };
    }
    CACHED.with(|cell| {
        let mut slot = cell.borrow_mut();
        let needs_open = slot.as_ref().is_none_or(|(p, _)| p != dir);
        if needs_open {
            *slot = Some((dir.to_path_buf(), open(dir)?));
        }
        f(&slot.as_ref().unwrap().1)
    })
}

pub(super) fn snapshot(dir: &Path, archived: bool) -> Result<Value> {
    with_cached_reader(dir, |db| {
        let tx = db.unchecked_transaction()?;
        let snapshot = read_snapshot(&tx, archived, false)?;
        tx.commit()?;
        Ok(snapshot)
    })
}

/// The active snapshot a client asked to have trimmed, read in one transaction.
pub(super) fn trimmed_snapshot(dir: &Path, trims: Trims) -> Result<Value> {
    with_cached_reader(dir, |db| {
        let tx = db.unchecked_transaction()?;
        let mut snapshot = read_snapshot(&tx, false, false)?;
        if trims != Trims::default() {
            snapshot = trim::apply(&tx, &snapshot, trims, &now())?;
        }
        tx.commit()?;
        Ok(snapshot)
    })
}

fn now() -> String {
    chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now())
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub(super) fn family(dir: &Path, thread_id: &str) -> Result<Value> {
    with_cached_reader(dir, |db| {
        let tx = db.unchecked_transaction()?;
        let sequence = snapshot_sequence(&tx)?;
        let threads = read_threads(&tx, false, Some(thread_id), false, None)?;
        tx.commit()?;
        Ok(json!({"snapshotSequence": sequence, "threads": threads}))
    })
}

/// The active shell rows for `ids` in their order, with the snapshot sequence they were read at.
pub(super) fn rows(dir: &Path, ids: &[String]) -> Result<(i64, Vec<Value>)> {
    with_cached_reader(dir, |db| {
        let tx = db.unchecked_transaction()?;
        let sequence = snapshot_sequence(&tx)?;
        let mut threads = if ids.is_empty() {
            Vec::new()
        } else {
            read_threads(&tx, false, None, false, Some(&json!(ids).to_string()))?
        };
        threads.sort_by_key(|thread| ids.iter().position(|id| thread["id"] == *id));
        tx.commit()?;
        Ok((sequence, threads))
    })
}

/// `getThreadTitles`, `getThreadLinkMetadata` and `getWorktreeThreadIds`.
pub(super) fn lookup(dir: &Path, tag: &str, input: &Value) -> Result<Value> {
    with_cached_reader(dir, |db| {
        if tag == "orchestration.getWorktreeThreadIds" {
            return worktree_threads(db, input["worktreePath"].as_str().map_or("", str::trim));
        }
        let ids = &input["threadIds"];
        if !ids
            .as_array()
            .is_some_and(|ids| ids.iter().all(Value::is_string))
        {
            return Err("Invalid thread identifiers".into());
        }
        let titles_only = tag == "orchestration.getThreadTitles";
        let mut query = db.prepare_cached(
            "SELECT thread_id,title,project_id FROM orchestration_v2_projection_threads
             WHERE deleted_at IS NULL AND thread_id IN (SELECT value FROM json_each(?1))",
        )?;
        let mut rows = query.query([ids.to_string()])?;
        let mut found = serde_json::Map::new();
        while let Some(row) = rows.next()? {
            let title: String = row.get(1)?;
            let value = if titles_only {
                json!(title)
            } else {
                json!({"title":title,"projectId":row.get::<_, Option<String>>(2)?})
            };
            found.insert(row.get(0)?, value);
        }
        Ok(found.into())
    })
}

/// The unarchived threads on one checkout, matching paths as Node does.
fn worktree_threads(db: &Connection, path: &str) -> Result<Value> {
    if path.is_empty() {
        return Err("Invalid worktree path".into());
    }
    let key = |path: &str| {
        let path = path.trim();
        crate::project_cli::windows_key(path).unwrap_or_else(|| {
            let separators: &[char] = if path.starts_with('/') {
                &['/']
            } else {
                &['/', '\\']
            };
            path.trim_end_matches(separators).to_owned()
        })
    };
    let wanted = key(path);
    // The first comparison is the one the worktree index covers; `key` settles the exact match.
    let mut query = db.prepare_cached(
        r"SELECT thread_id,json_extract(payload_json,'$.worktreePath')
          FROM orchestration_v2_projection_threads
          WHERE deleted_at IS NULL AND archived_at IS NULL
            AND CASE WHEN json_valid(payload_json)
              THEN lower(rtrim(replace(trim(json_extract(payload_json, '$.worktreePath')), '\', '/'), '/'))
            END = lower(rtrim(replace(trim(?1), '\', '/'), '/'))
          ORDER BY updated_at ASC, thread_id ASC",
    )?;
    let mut rows = query.query([path])?;
    let mut ids = Vec::<String>::new();
    while let Some(row) = rows.next()? {
        if key(&row.get::<_, String>(1)?) == wanted {
            ids.push(row.get(0)?);
        }
    }
    Ok(json!({"threadIds":ids}))
}

/// `getOlderSettledThreads`: settled top-level threads below a cursor, newest settle first, or
/// with `limit` 0 their per-project counts. Mirrors Node's `listOlderSettledThreads`.
pub(super) fn older_settled(dir: &Path, input: &Value) -> Result<Value> {
    const INVALID: &str = "Invalid older settled threads request";
    let before = &input["before"];
    let settled_at = before["settledAt"].as_str().ok_or(INVALID)?;
    let after_id = match &before["threadId"] {
        Value::Null => None,
        id => Some(id.as_str().ok_or(INVALID)?),
    };
    let projects = match &input["projectIds"] {
        Value::Null => None,
        ids if ids.as_array().is_some_and(|ids| ids.iter().all(Value::is_string)) => {
            Some(ids.to_string())
        }
        _ => return Err(INVALID.into()),
    };
    let limit = input["limit"]
        .as_i64()
        .filter(|limit| (0..=50).contains(limit))
        .ok_or(INVALID)?;
    with_cached_reader(dir, |db| {
        let tx = db.unchecked_transaction()?;
        // ISO strings in one format, so string order is time order.
        let older = "SELECT t.thread_id, t.project_id,
                 json_extract(t.payload_json, '$.settledAt') AS settled_at
             FROM orchestration_v2_projection_threads t
             WHERE t.deleted_at IS NULL AND t.archived_at IS NULL
               AND json_extract(t.payload_json, '$.lineage.relationshipToParent') IS NOT 'subagent'
               AND json_extract(t.payload_json, '$.lineage.sideChat') IS NOT 1
               AND json_type(t.payload_json, '$.delegatedFrom') IS NOT 'object'
               AND json_extract(t.payload_json, '$.settledOverride') = 'settled'
               AND json_extract(t.payload_json, '$.settledAt') IS NOT NULL
               AND (?3 IS NULL OR t.project_id IN (SELECT value FROM json_each(?3)))";
        let below = "(older.settled_at < ?1 OR (?2 IS NOT NULL AND older.settled_at = ?1 AND older.thread_id > ?2))";
        let mut ids = Vec::<String>::new();
        let mut counts = Vec::<Value>::new();
        if limit > 0 {
            let mut query = tx.prepare_cached(&format!(
                "WITH older AS ({older}) SELECT older.thread_id FROM older WHERE {below}
                 ORDER BY older.settled_at DESC, older.thread_id ASC LIMIT ?4"
            ))?;
            let mut rows = query.query(rusqlite::params![settled_at, after_id, projects, limit])?;
            while let Some(row) = rows.next()? {
                ids.push(row.get(0)?);
            }
        } else {
            let mut query = tx.prepare_cached(&format!(
                "WITH older AS ({older}) SELECT older.project_id, COUNT(*) FROM older
                 WHERE {below} GROUP BY older.project_id"
            ))?;
            let mut rows = query.query(rusqlite::params![settled_at, after_id, projects])?;
            while let Some(row) = rows.next()? {
                counts.push(json!({"projectId":row.get::<_, String>(0)?,"count":row.get::<_, i64>(1)?}));
            }
        }
        let mut threads = if ids.is_empty() {
            Vec::new()
        } else {
            read_threads(&tx, false, None, false, Some(&json!(ids).to_string()))?
        };
        threads.sort_by_key(|thread| ids.iter().position(|id| thread["id"] == *id));
        let sequence = snapshot_sequence(&tx)?;
        tx.commit()?;
        Ok(json!({"snapshotSequence":sequence,"threads":threads,"counts":counts}))
    })
}

#[derive(Default)]
pub(super) struct Feed {
    db: Option<Connection>,
    snapshot: Option<(i64, Arc<Value>)>,
    /// When the read that last confirmed `snapshot` began.
    read_at: Option<Instant>,
    /// Each trim of the current snapshot, so an unchanged one is not sent again.
    trimmed: Vec<(Trims, Arc<Value>, Arc<Value>)>,
}

/// One read of the shell: every active row, and what a subscriber's trims leave of them.
#[derive(Clone)]
pub(super) struct View {
    pub(super) full: Arc<Value>,
    pub(super) sent: Arc<Value>,
}

impl Feed {
    /// `signal` is when the commit that prompted this was seen. Sockets woken by one signal
    /// share a read: one begun after it holds everything the signal announced.
    pub(super) fn view(&mut self, dir: &Path, trims: Trims, signal: Option<Instant>) -> Result<View> {
        let full = match &self.snapshot {
            Some((_, snapshot)) if signal.is_some() && self.read_at >= signal => snapshot.clone(),
            _ => self.read(dir)?,
        };
        let sent = self.trim(full.clone(), trims)?;
        Ok(View { full, sent })
    }

    fn trim(&mut self, full: Arc<Value>, trims: Trims) -> Result<Arc<Value>> {
        if trims == Trims::default() {
            return Ok(full);
        }
        if let Some((_, source, trimmed)) = self.trimmed.iter().find(|entry| entry.0 == trims)
            && Arc::ptr_eq(source, &full)
        {
            return Ok(trimmed.clone());
        }
        let start = Instant::now();
        let trimmed = Arc::new(trim::apply(
            self.db.as_ref().ok_or("Shell database is closed")?,
            &full,
            trims,
            &now(),
        )?);
        commits::REBUILD_MICROS.fetch_add(start.elapsed().as_micros() as u64, Ordering::Relaxed);
        self.trimmed.retain(|entry| entry.0 != trims);
        self.trimmed.push((trims, full, trimmed.clone()));
        Ok(trimmed)
    }

    pub(super) fn read(&mut self, dir: &Path) -> Result<Arc<Value>> {
        self.read_with_activity(dir, false)
    }

    pub(super) fn read_with_activity(
        &mut self,
        dir: &Path,
        for_activity: bool,
    ) -> Result<Arc<Value>> {
        if self.db.is_none() {
            self.db = Some(open(dir)?);
        }
        let start = Instant::now();
        let tx = self.db.as_ref().unwrap().unchecked_transaction()?;
        let version = tx.query_row("PRAGMA data_version", [], |row| row.get(0))?;
        if let Some((seen, snapshot)) = &self.snapshot
            && *seen == version
        {
            tx.commit()?;
            self.read_at = Some(start);
            return Ok(snapshot.clone());
        }
        let next = read_snapshot(&tx, false, for_activity)?;
        tx.commit()?;
        commits::REBUILD_MICROS.store(start.elapsed().as_micros() as u64, Ordering::Relaxed);
        let snapshot = match self.snapshot.take() {
            Some((_, previous)) if *previous == next => previous,
            _ => Arc::new(next),
        };
        self.snapshot = Some((version, snapshot.clone()));
        self.read_at = Some(start);
        Ok(snapshot)
    }
}

/// Active and archived rows for `ids`, with the background work activity reads.
pub(super) fn activity_rows(db: &Connection, ids: &[String]) -> Result<Vec<Value>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let ids = json!(ids).to_string();
    let mut threads = read_threads(db, false, None, true, Some(&ids))?;
    threads.extend(read_threads(db, true, None, true, Some(&ids))?);
    Ok(threads)
}

/// `getThreadTitles`, `getThreadLinkMetadata` and `getWorktreeThreadIds`.
fn read_snapshot(db: &Connection, archived: bool, for_activity: bool) -> Result<Value> {
    let sequence = snapshot_sequence(db)?;
    let projects = crate::project_cli::shell_projects(db)?;
    let threads = read_threads(db, archived, None, for_activity, None)?;
    let mut snapshot = json!({"schemaVersion":2,"snapshotSequence":sequence,"projects":projects,
        "threads":threads});
    if !archived {
        snapshot["archivedThreads"] = json!([]);
    }
    Ok(snapshot)
}

fn snapshot_sequence(db: &Connection) -> rusqlite::Result<i64> {
    db.query_row(
        "SELECT coalesce(max(sequence),0)
         FROM orchestration_events INDEXED BY idx_orchestration_events_application_high_water
         WHERE aggregate_kind = 'project' OR (application_event_version = 2 AND aggregate_kind = 'thread')",
        [],
        |row| row.get(0),
    )
}

fn read_threads(
    db: &Connection,
    archived: bool,
    family_of: Option<&str>,
    for_activity: bool,
    only: Option<&str>,
) -> Result<Vec<Value>> {
    let visibility = crate::thread_history::LOCAL_VISIBILITY;
    let has_legacy: bool = db
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM orchestration_v2_legacy_imports WHERE transcript_imported_at IS NULL)",
        )?
        .query_row([], |row| row.get(0))?;
    let published_message = if has_legacy {
        crate::legacy_history::published_message()
    } else {
        "1".to_owned()
    };
    let item_pub_filter = if has_legacy {
        format!(
            "(i.turn_item_id NOT GLOB 'migration:v1:turn-item:*' OR {})",
            crate::legacy_history::published_event("i.thread_id", "i.turn_item_id")
        )
    } else {
        "1".to_owned()
    };
    // Triggers keep these counts, so a long thread costs no more than a short one.
    let all_items = if has_legacy {
        format!(
            "(SELECT count(*) FROM orchestration_v2_projection_turn_items i
              WHERE i.thread_id=t.thread_id AND {item_pub_filter})"
        )
    } else {
        "(SELECT coalesce(sum(counts.item_count),0)
          FROM orchestration_v2_projection_turn_item_counts counts
          WHERE counts.thread_id=t.thread_id)"
            .to_owned()
    };
    let mut query = db.prepare_cached(&format!(
        "SELECT t.*, latest.run_id AS latest_run, latest.status AS run_status,
                latest.requested_at AS run_requested_at, latest.completed_at AS run_completed_at,
                json_extract(latest.payload_json, '$.startedAt') AS run_started_at,
                activity.status AS activity_status,
                json_extract(activity.payload_json, '$.startedAt') AS activity_started_at,
                (SELECT run_id FROM orchestration_v2_projection_runs
                 WHERE thread_id=t.thread_id AND status IN ('preparing', 'starting', 'running')
                   AND NOT {silent_run}
                 ORDER BY ordinal DESC LIMIT 1) AS active_run,
                {error_columns},
                (SELECT max(m.updated_at) FROM orchestration_v2_projection_messages m
                 WHERE m.thread_id=t.thread_id AND m.role='user' AND {published_message}) AS latest_user_at,
                (SELECT max(m.updated_at) FROM orchestration_v2_projection_messages m
                 WHERE m.thread_id=t.thread_id AND m.role='user' AND {published_message}
                   AND COALESCE(json_extract(m.payload_json, '$.createdBy'), 'user')='user') AS latest_authored_at,
                ({all_items}
                 - CASE WHEN EXISTS (
                     SELECT 1 FROM orchestration_v2_projection_runs hr
                     WHERE hr.thread_id=t.thread_id AND hr.status IN ('queued', 'cancelled', 'rolled_back')
                   ) OR EXISTS (
                     SELECT 1 FROM orchestration_v2_projection_turn_items hi
                     WHERE hi.thread_id=t.thread_id AND hi.type='run_interrupt_result'
                   ) THEN (
                     -- A rolled back run hides all its items; otherwise only these types can be
                     -- hidden, so the rest of a long thread is never read.
                     SELECT count(*) FROM orchestration_v2_projection_runs r
                     CROSS JOIN orchestration_v2_projection_turn_items i ON i.run_id=r.run_id
                     WHERE r.thread_id=t.thread_id AND r.status='rolled_back'
                       AND i.thread_id=t.thread_id AND {item_pub_filter}
                   ) + (
                     SELECT count(*) FROM orchestration_v2_projection_turn_items i
                     LEFT JOIN orchestration_v2_projection_runs r ON r.run_id=i.run_id
                     WHERE i.thread_id=t.thread_id AND {item_pub_filter}
                       AND i.type IN ('user_message', 'run_interrupt_result')
                       AND r.status IS NOT 'rolled_back' AND NOT ({visibility})
                   ) ELSE 0 END) AS item_count,
                EXISTS(SELECT 1 FROM orchestration_v2_projection_plans p
                  WHERE p.thread_id=t.thread_id AND p.kind='proposed_plan' AND p.status='active') AS proposed_plan,
                (SELECT json_object('id', q.runtime_request_id, 'kind', q.kind,
                    'createdAt', q.created_at, 'blocking', json(CASE json_extract(q.payload_json, '$.responseCapability.type')
                      WHEN 'message' THEN 'false' ELSE 'true' END))
                 FROM orchestration_v2_projection_runtime_requests q
                 WHERE q.thread_id=t.thread_id AND q.status='pending'
                 ORDER BY (q.kind='user_input'), q.created_at DESC, q.runtime_request_id DESC
                 LIMIT 1) AS pending_request,
                (SELECT json_object('id', card.turn_item_id, 'kind', 'user_input',
                    'createdAt', coalesce(json_extract(card.payload_json, '$.startedAt'), card.updated_at),
                    'blocking', json('true'), 'userOnly', json('true'))
                 FROM orchestration_v2_projection_turn_items card
                   INDEXED BY orchestration_v2_projection_turn_items_thread_type_idx
                 WHERE card.thread_id=t.thread_id AND card.type IN ('secret_request', 'link_request')
                   AND card.node_id IS NOT NULL AND card.status='waiting'
                   AND ((card.type='secret_request' AND EXISTS (
                     SELECT 1 FROM orchestration_v2_projection_runs r
                     WHERE r.run_id=card.run_id AND r.status IN ('preparing','starting','running','waiting')
                   )) OR (card.type='link_request' AND NOT EXISTS (
                     SELECT 1 FROM orchestration_v2_projection_runs r
                     WHERE r.thread_id=t.thread_id AND r.status='completed'
                       AND r.requested_at > coalesce(json_extract(card.payload_json, '$.startedAt'), card.updated_at)
                   ) AND NOT EXISTS (
                     SELECT 1 FROM orchestration_v2_projection_messages m
                     WHERE m.thread_id=t.thread_id AND m.role='user'
                       AND json_extract(m.payload_json, '$.createdBy')='user'
                       AND m.updated_at > coalesce(json_extract(card.payload_json, '$.startedAt'), card.updated_at)
                   )))
                 ORDER BY card.updated_at DESC, card.turn_item_id DESC LIMIT 1) AS waiting_card,
                CASE WHEN ?3 AND activity.run_id IS NULL
                  AND latest.status IN ('cancelled', 'completed', 'failed', 'interrupted', 'waiting') THEN
                  json_object('provider', json((SELECT json_group_array(json(task.value))
                   FROM orchestration_v2_projection_provider_threads p,
                        json_each(p.payload_json, '$.pendingBackgroundTasks') task
                   WHERE p.thread_id=t.thread_id AND
                     (t.active_provider_thread_id IS NULL OR p.provider_thread_id=t.active_provider_thread_id)
                     AND json_extract(task.value,'$.taskId') <> '')),
                  -- Mirrors Node's selectShellPendingTurnItemRows: live background items, then
                  -- finished app-owned delegates whose completion delivery is still owed.
                  'items', json((SELECT json_group_array(json_object(
                       'taskId', coalesce(nullif(json_extract(item.payload_json, '$.nativeItemRef.nativeId'), ''),
                                          item.turn_item_id),
                       'kind', CASE WHEN item.type='subagent' THEN 'subagent'
                                    WHEN item.type='dynamic_tool' THEN 'background_task'
                                    WHEN json_extract(item.payload_json, '$.monitor') IS 1 THEN 'monitor'
                                    ELSE 'command' END))
                   FROM (SELECT i.turn_item_id, i.type, i.payload_json, i.ordinal
                         FROM orchestration_v2_projection_turn_items i
                         LEFT JOIN orchestration_v2_projection_runs r ON r.run_id=i.run_id
                         WHERE i.thread_id=t.thread_id
                           AND i.type IN ('command_execution', 'dynamic_tool', 'subagent')
                           AND i.status IN ('pending', 'running', 'waiting')
                           AND (i.run_id IS NULL OR r.status <> 'rolled_back')
                           AND NOT (i.type='dynamic_tool'
                             AND json_extract(i.payload_json, '$.input.persistent') IS 1)
                         UNION ALL
                         SELECT i.turn_item_id, i.type, i.payload_json, i.ordinal
                         FROM orchestration_v2_projection_subagents task
                         JOIN orchestration_v2_projection_runs r ON r.run_id=task.run_id
                         JOIN orchestration_v2_projection_turn_items i
                           ON i.node_id=task.subagent_id AND i.thread_id=task.thread_id AND i.type='subagent'
                         WHERE task.thread_id=t.thread_id
                           AND task.status IN ('completed', 'interrupted', 'failed', 'cancelled')
                           AND r.status <> 'rolled_back'
                           AND task.completion_delivery_state IN ('claimed', 'pending')
                           AND task.origin='app_owned'
                           AND i.status IN ('completed', 'interrupted', 'failed', 'cancelled')
                           AND json_extract(r.payload_json, '$.delegatedCompletion.disposition')='open'
                           AND json_extract(r.payload_json, '$.delegatedCompletion.delivery.messageId') IS NOT NULL
                         ORDER BY 4) item)))
                END AS pending_background_tasks,
                -- Mirrors Node's isBackgroundWakeShellRun for the latest run.
                EXISTS (
                  SELECT 1 FROM orchestration_v2_projection_messages wake
                  WHERE wake.message_id = json_extract(latest.payload_json, '$.userMessageId')
                    AND json_extract(wake.payload_json, '$.notification.source.kind')
                      IN ('background_task', 'background_command', 'command', 'monitor')
                    AND json_extract(wake.payload_json, '$.notification.source.work') IS NULL
                    AND json_extract(wake.payload_json, '$.notification.outcome') = 'updated'
                    AND json_extract(wake.payload_json, '$.delegatedCompletion') IS NULL
                ) AND NOT EXISTS (
                  SELECT 1 FROM orchestration_v2_projection_messages steer
                  WHERE steer.run_id = latest.run_id
                    AND json_extract(steer.payload_json, '$.createdBy') = 'user'
                ) AS latest_background_wake,
                EXISTS (
                  SELECT 1 FROM orchestration_v2_projection_turn_items stop_request
                  WHERE stop_request.thread_id = t.thread_id AND stop_request.run_id = latest.run_id
                    AND stop_request.type = 'run_interrupt_request' AND stop_request.status <> 'cancelled'
                ) AS latest_stop_requested
         FROM orchestration_v2_projection_threads t
         LEFT JOIN orchestration_v2_projection_runs latest ON latest.run_id = {latest_run}
         LEFT JOIN orchestration_v2_projection_runs activity ON activity.run_id = (
             SELECT run_id FROM orchestration_v2_projection_runs WHERE thread_id=t.thread_id
             AND status IN ('preparing', 'starting', 'running', 'waiting') AND NOT {silent_run}
             ORDER BY ordinal DESC LIMIT 1
         )
         WHERE (t.archived_at IS NOT NULL) = ?1 AND t.deleted_at IS NULL
           AND (?2 IS NULL OR CASE WHEN json_valid(t.payload_json)
                 THEN json_extract(t.payload_json, '$.lineage.rootThreadId') END = (
                 SELECT CASE WHEN json_valid(member.payload_json)
                     THEN json_extract(member.payload_json, '$.lineage.rootThreadId') END
                 FROM orchestration_v2_projection_threads member WHERE member.thread_id=?2))
           AND (?4 IS NULL OR t.thread_id IN (SELECT value FROM json_each(?4)))
         ORDER BY CASE WHEN ?2 IS NOT NULL THEN t.updated_at END ASC,
                  t.updated_at DESC, t.thread_id ASC",
        silent_run = latest::silent("orchestration_v2_projection_runs"),
        latest_run = latest::run_id(),
        error_columns = latest::error_columns(),
        published_message = published_message,
        item_pub_filter = item_pub_filter,
    ))?;
    let mut rows = query.query(rusqlite::params![archived, family_of, for_activity, only])?;
    let mut threads = Vec::new();
    while let Some(row) = rows.next()? {
        let mut value = thread(row)?;
        value["latestRunBackgroundWake"] = json!(row.get::<_, bool>("latest_background_wake")?);
        value["latestRunStopRequested"] = json!(row.get::<_, bool>("latest_stop_requested")?);
        if for_activity {
            if let Some(tasks) = row.get::<_, Option<String>>("pending_background_tasks")? {
                let tasks: Value = serde_json::from_str(&tasks)?;
                value["pendingBackgroundTasks"] =
                    pending_background_tasks(&tasks, &value["pullRequests"]).into();
            }
        }
        if value["forkedFrom"]["type"] == "run" {
            let id: String = row.get("thread_id")?;
            value["visibleItemCount"] = json!(crate::thread_history::visible(db, &id)?.len());
        }
        let blocked = match (value["id"].as_str(), value["activeRunId"].as_str()) {
            (Some(id), Some(run)) => latest::blocked_on_thread_wait(db, id, run)?,
            _ => false,
        };
        value["blockedOnThreadWait"] = blocked.into();
        if family_of.is_some() {
            let saved: Value = serde_json::from_str(&row.get::<_, String>("payload_json")?)?;
            value["latestUserAuthoredMessageAt"] =
                row.get::<_, Option<String>>("latest_authored_at")?.into();
            value["pullRequests"] = saved
                .get("pullRequests")
                .cloned()
                .unwrap_or_else(|| json!([]));
            value["pendingGuestMessageCount"] = json!(0);
            for field in [
                "autoSettleDisabledAt",
                "lastTitleRegeneration",
                "lastVisitedAt",
                "limitRecovery",
                "opens",
                "pinOrderKey",
                "pinnedAt",
                "snoozedAt",
                "snoozedUntil",
                "titleRegeneration",
                "unsettledAt",
            ] {
                value[field] = saved[field].clone();
            }
            family::populate(db, &saved, &mut value)?;
        }
        threads.push(value);
    }
    Ok(threads)
}

fn thread(row: &rusqlite::Row<'_>) -> Result<Value> {
    let text = |key| row.get::<_, Option<String>>(key);
    let saved: Value = serde_json::from_str(&row.get::<_, String>("payload_json")?)?;
    let mut selection = saved["modelSelection"].clone();
    if selection.get("instanceId").is_none() && selection.is_object() {
        selection["instanceId"] = text("provider_instance_id")?.into();
    }
    let mut pending = text("pending_request")?
        .as_deref()
        .map(serde_json::from_str::<Value>)
        .transpose()?;
    if pending
        .as_ref()
        .is_none_or(|request| request["kind"] == "user_input")
        && let Some(card) = text("waiting_card")?
    {
        let card: Value = serde_json::from_str(&card)?;
        if pending
            .as_ref()
            .is_none_or(|request| card["createdAt"].as_str() >= request["createdAt"].as_str())
        {
            pending = Some(card);
        }
    }
    let activity_status = text("activity_status")?;
    let item_count = row.get::<_, i64>("item_count")?;
    // shortcut: the shell counts local items until attempt visibility and inherited history are ported.
    let mut thread = json!({
        "id":text("thread_id")?, "projectId":text("project_id")?, "title":text("title")?,
        "createdBy":saved["createdBy"].as_str().unwrap_or("user"),
        "creationSource":saved["creationSource"].as_str().unwrap_or("web"),
        "providerInstanceId":selection["instanceId"], "modelSelection":selection,
        "runtimeMode":text("runtime_mode")?, "interactionMode":text("interaction_mode")?,
        "lineage":saved["lineage"], "branch":saved["branch"], "worktreePath":saved["worktreePath"],
        "forkedFrom":saved["forkedFrom"], "activeProviderThreadId":text("active_provider_thread_id")?,
        "latestRunId":text("latest_run")?, "status":text("run_status")?.as_deref().unwrap_or("idle"),
        "latestRunRequestedAt":text("run_requested_at")?, "latestRunStartedAt":text("run_started_at")?,
        "latestRunCompletedAt":text("run_completed_at")?, "activeRunId":text("active_run")?,
        "activityRunStatus":activity_status, "activityRunStartedAt":text("activity_started_at")?,
        "pendingRuntimeRequest":pending, "latestVisibleMessage":null,
        "latestUserMessageAt":text("latest_user_at")?,
        "hasActionableProposedPlan":row.get::<_, bool>("proposed_plan")?,
        "itemCount":item_count, "visibleItemCount":item_count,
        "createdAt":text("created_at")?, "updatedAt":text("updated_at")?,
        "archivedAt":text("archived_at")?, "deletedAt":text("deleted_at")?,
        "settledOverride":saved["settledOverride"], "settledAt":saved["settledAt"],
    });
    for field in [
        "pullRequests",
        "linkedPullRequest",
        "branchPullRequest",
        "issues",
        "historyOrigin",
        "linkOrigin",
        "delegatedFrom",
        "workflowRun",
        "handoff",
        "snoozedUntil",
        "snoozedAt",
        "unsettledAt",
        "pinnedAt",
        "autoSettleDisabledAt",
        "pinOrderKey",
        "activeOrderKey",
        "tags",
        "toolOverrides",
        "lastVisitedAt",
        "opens",
        "titleRegeneration",
        "lastTitleRegeneration",
        "limitRecovery",
    ] {
        if let Some(value) = saved.get(field) {
            thread[field] = value.clone();
        }
    }
    let failure = text("failure_item")?;
    latest::set_error(&mut thread, failure.as_deref(), text("session_error")?);
    Ok(thread)
}

/// Node's derivePendingBackgroundWork for a settled latest run, keeping the fields activity reads.
fn pending_background_tasks(tasks: &Value, pull_requests: &Value) -> Vec<Value> {
    let mut merged: Vec<Value> = Vec::new();
    let sources = tasks["provider"]
        .as_array()
        .into_iter()
        .chain(tasks["items"].as_array());
    for task in sources.flatten() {
        let Some(id) = task["taskId"].as_str().filter(|id| !id.is_empty()) else {
            continue;
        };
        if !merged.iter().any(|seen| seen["taskId"] == id) {
            merged.push(task.clone());
        }
    }
    for link in pull_requests.as_array().into_iter().flatten() {
        let watch = &link["watch"];
        if !watch.is_object() || link["source"] == "stack-dismissed" {
            continue;
        }
        let id = format!(
            "pull-request-watch:{}/{}#{}",
            link["host"].as_str().unwrap_or_default().to_lowercase(),
            link["repository"]
                .as_str()
                .unwrap_or_default()
                .to_lowercase(),
            link["number"],
        );
        let mut task = json!({"taskId": id, "kind": "monitor",
            "description": format!("Watching pull request #{}", link["number"])});
        if watch["checksPending"] != false
            || watch["until"] == "merged"
            || link["snapshot"]["state"] == "merged"
        {
            task["awaited"] = true.into();
        }
        merged.retain(|seen| seen["taskId"] != task["taskId"]);
        merged.push(task);
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_reads_background_work_wake_and_stop_from_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("statev2.sqlite");
        drop(Connection::open(&path).unwrap());
        for id in 1..=400 {
            let code = crate::migrations::apply(&path, std::ffi::OsStr::new(&id.to_string()));
            assert!(
                code == std::process::ExitCode::SUCCESS
                    || code == std::process::ExitCode::from(3)
                    || code == std::process::ExitCode::from(4),
                "migration {id} failed"
            );
        }
        let db = Connection::open(&path).unwrap();
        let at = "2026-12-10T00:00:00.000Z";
        db.execute_batch(&format!(
            "INSERT INTO projection_projects(project_id,title,workspace_root,scripts_json,created_at,updated_at)
               VALUES ('p','Project','/tmp','[]','{at}','{at}');
             INSERT INTO orchestration_v2_projection_threads
               (thread_id,project_id,title,default_provider,runtime_mode,interaction_mode,created_at,updated_at,payload_json)
               VALUES ('t','p','Task','codex','full-access','default','{at}','{at}','{{\"modelSelection\":{{\"model\":\"m\"}}}}');
             INSERT INTO orchestration_v2_projection_messages
               (message_id,thread_id,run_id,node_id,role,streaming,created_at,updated_at,payload_json)
               VALUES ('wake','t',NULL,NULL,'user',0,'{at}','{at}',
                 '{{\"notification\":{{\"source\":{{\"kind\":\"monitor\"}},\"outcome\":\"updated\"}}}}');
             INSERT INTO orchestration_v2_projection_runs
               (run_id,thread_id,ordinal,provider,status,requested_at,completed_at,payload_json)
               VALUES ('r','t',1,'codex','completed','{at}','{at}','{{\"userMessageId\":\"wake\"}}');
             INSERT INTO orchestration_v2_projection_provider_threads
               (provider_thread_id,thread_id,provider,status,updated_at,payload_json)
               VALUES ('pt','t','codex','idle','{at}',
                 '{{\"pendingBackgroundTasks\":[{{\"taskId\":\"m\",\"kind\":\"monitor\"}}]}}');
             INSERT INTO orchestration_v2_projection_turn_items
               (turn_item_id,thread_id,run_id,node_id,ordinal,type,status,updated_at,payload_json)
               VALUES ('tool','t','r','n',1,'dynamic_tool','running','{at}','{{}}'),
                      ('stop','t','r','n',2,'run_interrupt_request','completed','{at}','{{}}');"
        ))
        .unwrap();
        drop(db);
        let snapshot = Feed::default().read_with_activity(dir.path(), true).unwrap();
        let thread = &snapshot["threads"][0];
        assert_eq!(
            thread["pendingBackgroundTasks"],
            json!([{"taskId":"m","kind":"monitor"},{"taskId":"tool","kind":"background_task"}])
        );
        assert_eq!(thread["latestRunBackgroundWake"], true);
        assert_eq!(thread["latestRunStopRequested"], true);
        let plain = Feed::default().read(dir.path()).unwrap();
        assert!(plain["threads"][0].get("pendingBackgroundTasks").is_none());
        assert_eq!(plain["threads"][0]["latestRunBackgroundWake"], true);
        assert_eq!(plain["threads"][0]["latestRunStopRequested"], true);
    }

    /// The item count spelled out: every item, less those the history would not show.
    fn assert_item_counts(db: &Connection, threads: &[Value]) {
        let sql = format!(
            "SELECT count(*) FROM orchestration_v2_projection_turn_items i
             LEFT JOIN orchestration_v2_projection_runs r ON r.run_id=i.run_id
             WHERE i.thread_id=?1 AND ?2 IS NULL
               AND NOT (r.status IS 'rolled_back' OR NOT ({}))",
            crate::thread_history::LOCAL_VISIBILITY
        );
        let mut query = db.prepare(&sql).unwrap();
        for thread in threads {
            let id = thread["id"].as_str().unwrap();
            let count: i64 = query.query_row(rusqlite::params![id, None::<String>], |row| row.get(0)).unwrap();
            assert_eq!(thread["itemCount"], count, "{id}");
        }
    }

    #[test]
    fn item_counts_leave_out_what_the_history_hides() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("statev2.sqlite");
        drop(Connection::open(&path).unwrap());
        for id in 1..=400 {
            crate::migrations::apply(&path, std::ffi::OsStr::new(&id.to_string()));
        }
        let db = Connection::open(&path).unwrap();
        let at = "2026-12-10T00:00:00.000Z";
        db.execute("INSERT INTO projection_projects(project_id,title,workspace_root,scripts_json,created_at,updated_at)
            VALUES ('p','P','/tmp','[]',?1,?1)", [at]).unwrap();
        let mut counts = Vec::new();
        for (index, status) in ["completed", "queued", "cancelled", "rolled_back", "interrupted"].iter().enumerate() {
            for started in [false, true] {
                let thread = format!("t{index}{started}");
                let run = format!("run-{thread}");
                db.execute("INSERT INTO orchestration_v2_projection_threads
                    (thread_id,project_id,title,default_provider,runtime_mode,interaction_mode,created_at,updated_at,payload_json)
                    VALUES (?1,'p','T','codex','full-access','default',?2,?2,'{}')", [thread.as_str(), at]).unwrap();
                let payload = if started {
                    json!({"userMessageId":"m","startedAt":at})
                } else {
                    json!({"userMessageId":"m"})
                };
                db.execute("INSERT INTO orchestration_v2_projection_runs
                    (run_id,thread_id,ordinal,provider,status,requested_at,payload_json)
                    VALUES (?1,?2,1,'codex',?3,?4,?5)",
                    rusqlite::params![run, thread, status, at, payload.to_string()]).unwrap();
                db.execute("INSERT INTO orchestration_v2_projection_run_attempts
                    (attempt_id,run_id,attempt_ordinal,provider,root_node_id,status,payload_json,thread_id,provider_thread_id)
                    VALUES (?1,?2,1,'codex',?3,'superseded','{}',?4,'pt')",
                    [format!("a-{thread}"), run.clone(), format!("node:{run}"), thread.clone()]).unwrap();
                let items = [
                    ("user_message", Some(&run), json!({"inputIntent":"queued_turn"})),
                    ("user_message", Some(&run), json!({"inputIntent":"steer"})),
                    ("user_message", None, json!({"inputIntent":"queued_turn"})),
                    ("run_interrupt_result", Some(&run), json!({})),
                    ("command_execution", Some(&run), json!({})),
                    ("command_execution", None, json!({})),
                ];
                for (ordinal, (kind, owner, payload)) in items.iter().enumerate() {
                    db.execute("INSERT INTO orchestration_v2_projection_turn_items
                        (turn_item_id,thread_id,run_id,node_id,ordinal,type,status,updated_at,payload_json)
                        VALUES (?1,?2,?3,?4,?5,?6,'completed',?7,?8)",
                        rusqlite::params![format!("{thread}-{ordinal}"), thread, owner, format!("node:{run}"),
                            ordinal as i64, kind, at, payload.to_string()]).unwrap();
                }
            }
        }
        let shell = snapshot(dir.path(), false).unwrap();
        let threads = shell["threads"].as_array().unwrap();
        assert_item_counts(&db, threads);
        for thread in threads {
            counts.push(thread["itemCount"].as_i64().unwrap());
        }
        counts.sort_unstable();
        assert_eq!(counts.len(), 10);
        // Rolled back runs keep only their two unowned items; a plain run hides one interrupt.
        assert_eq!((counts[0], counts[9]), (2, 5), "{counts:?}");
    }

    /// Times the read paths against a database copy: T3_BENCH_DIR names its folder.
    #[test]
    #[ignore = "benchmark; needs T3_BENCH_DIR"]
    fn bench_read_paths() {
        let dir = std::path::PathBuf::from(std::env::var_os("T3_BENCH_DIR").expect("T3_BENCH_DIR"));
        let time = |name: &str, rounds: usize, run: &mut dyn FnMut()| {
            run();
            let mut samples: Vec<_> = (0..rounds)
                .map(|_| {
                    let start = std::time::Instant::now();
                    run();
                    start.elapsed()
                })
                .collect();
            samples.sort();
            println!("{name}: median {:?} max {:?}", samples[rounds / 2], samples[rounds - 1]);
        };
        let trims = Trims { idle_subagents: true, older_settled: true };
        let mut feed = Feed::default();
        let start = std::time::Instant::now();
        let full = feed.read(&dir).unwrap();
        println!("shell first read: {:?}, {} threads, {} bytes", start.elapsed(),
            full["threads"].as_array().unwrap().len(), full.to_string().len());
        time("shell refresh after a commit", 15, &mut || {
            feed.snapshot.as_mut().unwrap().0 = -1;
            feed.read(&dir).unwrap();
        });
        time("shell refresh after a commit, trimmed", 15, &mut || {
            feed.snapshot.as_mut().unwrap().0 = -1;
            feed.trimmed.clear();
            feed.view(&dir, trims, None).unwrap();
        });
        time("shell refresh, no commit", 200, &mut || {
            feed.read(&dir).unwrap();
        });
        time("shell frame encode", 15, &mut || {
            std::hint::black_box(json!({"kind":"snapshot","snapshot":full.as_ref()}).to_string());
        });
        let db = open(&dir).unwrap();
        assert_item_counts(&db, full["threads"].as_array().unwrap());
        println!("item counts match the spelled-out query");
        let mut next = full.as_ref().clone();
        next["snapshotSequence"] = json!(full["snapshotSequence"].as_i64().unwrap() + 1);
        next["threads"][0]["title"] = "Renamed".into();
        time("shell changes frame", 50, &mut || {
            std::hint::black_box(json!(changes(&full, &next, &full, &next).unwrap()).to_string());
        });
        println!("shell changes frame: {} bytes",
            json!(changes(&full, &next, &full, &next).unwrap()).to_string().len());
        let ids: Vec<String> = db
            .prepare("SELECT thread_id FROM orchestration_v2_projection_turn_items
                      GROUP BY thread_id ORDER BY count(*) DESC LIMIT 3")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        for (index, id) in ids.iter().enumerate() {
            time(&format!("open thread #{index}, bounded"), 7, &mut || {
                crate::serve::thread_detail::snapshot(&dir, id, true).unwrap();
            });
        }
        time("open database", 50, &mut || drop(open(&dir).unwrap()));
    }
    #[test]
    fn merges_provider_turn_item_and_pull_request_background_work() {
        let tasks = json!({
            "provider": [{"taskId":"a","kind":"command"}, {"taskId":"","kind":"subagent"}],
            "items": [{"taskId":"a","kind":"subagent"}, {"taskId":"b","kind":"background_task"}],
        });
        let pulls = json!([
            {"host":"GitHub.com","repository":"O/R","number":7,"source":"agent",
             "watch":{"checksPending":false},"snapshot":{"state":"open"}},
            {"host":"github.com","repository":"o/r","number":8,"source":"stack-dismissed",
             "watch":{"checksPending":true}},
            {"host":"github.com","repository":"o/r","number":9,"source":"agent","watch":{"checksPending":true}},
            {"host":"github.com","repository":"o/r","number":10},
        ]);
        let merged = pending_background_tasks(&tasks, &pulls);
        let ids: Vec<_> = merged
            .iter()
            .map(|task| task["taskId"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            [
                "a",
                "b",
                "pull-request-watch:github.com/o/r#7",
                "pull-request-watch:github.com/o/r#9"
            ]
        );
        assert_eq!(merged[0]["kind"], "command");
        assert!(merged[2].get("awaited").is_none());
        assert_eq!(merged[3]["awaited"], true);
    }
}
