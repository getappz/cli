use chrono::{DateTime, NaiveDateTime, SecondsFormat, Utc};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Row, Transaction, TransactionBehavior, params,
};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn time(value: &str, fallback: &str) -> String {
    DateTime::parse_from_rfc3339(value)
        .map(|date| date.to_utc())
        .or_else(|_| {
            NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S%.f").map(|date| date.and_utc())
        })
        .map(|date| date.to_rfc3339_opts(SecondsFormat::Millis, true))
        .unwrap_or_else(|_| fallback.to_owned())
}

fn json_column(row: &Row<'_>, column: &str) -> rusqlite::Result<Value> {
    Ok(row
        .get::<_, Option<String>>(column)?
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or(Value::Null))
}

fn text_column(row: &Row<'_>, column: &str) -> rusqlite::Result<Option<String>> {
    Ok(row
        .get::<_, Option<String>>(column)?
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty()))
}

fn shell(row: &Row<'_>, now: &str) -> rusqlite::Result<Value> {
    let id: String = row.get("thread_id")?;
    let title: String = row.get("title")?;
    let updated: String = row.get("updated_at")?;
    let created = time(&row.get::<_, String>("created_at")?, &time(&updated, now));
    let updated = time(&updated, &created);
    let model = crate::model_selection::normalize(&json_column(row, "model_selection_json")?)
        .unwrap_or_else(|| json!({"instanceId":"codex","model":"gpt-6-astra"}));
    let mode: String = row.get("runtime_mode")?;
    let mode = match mode.as_str() {
        "approval-required" | "auto-accept-edits" | "auto" => mode.as_str(),
        _ => "full-access",
    };
    let settled = row.get::<_, Option<String>>("settled_override")?;
    let linked = json_column(row, "linked_pull_request_json")?;
    let mut prs: Vec<Value> =
        serde_json::from_value(json_column(row, "pull_requests_json")?).unwrap_or_default();
    // Fall back to the old single link if it wasn't copied to the multi-link projection.
    let legacy = crate::migrations::legacy_pull_request_links(
        &linked.to_string(),
        "1970-01-01T00:00:00.000Z",
    )
    .ok()
    .and_then(|raw| serde_json::from_str::<Vec<Value>>(&raw).ok())
    .and_then(|mut links| links.pop());
    let linked = if let Some(legacy) = legacy {
        if !prs.iter().any(|pr| {
            ["host", "repository", "number"]
                .iter()
                .all(|key| pr[*key] == legacy[*key])
        }) {
            prs.push(legacy);
        }
        linked
    } else {
        Value::Null
    };
    let mut payload = json!({
        "id":id,"projectId":row.get::<_, String>("project_id")?,
        "title":if title.trim().is_empty() {"Untitled thread"} else {&title},
        "createdBy":"system","creationSource":"server","historyOrigin":"v1_import",
        "providerInstanceId":model["instanceId"],"modelSelection":model,
        "runtimeMode":mode,
        "interactionMode":if row.get::<_,String>("interaction_mode")? == "plan" {"plan"} else {"default"},
        "branch":text_column(row,"branch")?,"worktreePath":text_column(row,"worktree_path")?,
        "linkedPullRequest":linked,"pullRequests":prs,"branchPullRequest":json_column(row,"branch_pull_request_json")?,
        "activeOrderKey":text_column(row,"active_order_key")?,"activeProviderThreadId":null,
        "lineage":{"parentThreadId":null,"relationshipToParent":null,"rootThreadId":id},
        "forkedFrom":null,"createdAt":created,"updatedAt":updated,
        "settledOverride":settled.filter(|value| matches!(value.as_str(),"settled" | "active")),
        "pinOrderKey":text_column(row,"pin_order_key")?,"lastVisitedAt":null,
    });
    for (column, field) in [
        ("archived_at", "archivedAt"),
        ("deleted_at", "deletedAt"),
        ("settled_at", "settledAt"),
        ("unsettled_at", "unsettledAt"),
        ("snoozed_until", "snoozedUntil"),
        ("snoozed_at", "snoozedAt"),
        ("pinned_at", "pinnedAt"),
        ("auto_settle_disabled_at", "autoSettleDisabledAt"),
    ] {
        payload[field] = json!(
            row.get::<_, Option<String>>(column)?
                .map(|value| time(&value, &updated))
        );
    }
    Ok(payload)
}

// Stable event ids let Rust finish a transcript whose previews or earlier batches Node already committed.
fn event(
    tx: &Transaction<'_>,
    thread: &str,
    id: &str,
    kind: &str,
    at: &str,
    payload: &Value,
    metadata: &Value,
) -> Result<()> {
    tx.prepare_cached(
        "INSERT INTO orchestration_events(event_id,aggregate_kind,stream_id,stream_version,event_type,occurred_at,actor_kind,payload_json,metadata_json,application_event_version)
         VALUES (?1,'thread',?2,coalesce((
             SELECT stream_version+1 FROM orchestration_events WHERE aggregate_kind='thread' AND stream_id=?2
             ORDER BY stream_version DESC LIMIT 1
         ),0),?3,?4,'server',?5,?6,2)",
    )?.execute(params![id,thread,kind,at,payload.to_string(),metadata.to_string()])?;
    Ok(())
}

const BATCH_SIZE: i64 = 50;
const BATCH_PAUSE: Duration = Duration::from_millis(1);
const MESSAGES: &str =
    "SELECT message_id,role,text,is_streaming,created_at,updated_at,attachments_json,context_json
     FROM projection_thread_messages WHERE thread_id=?1
       AND (created_at,message_id) >= (?2,?3)
     ORDER BY created_at,message_id LIMIT ?4";
const PREVIEWS: &str = "SELECT message.*, (
    SELECT count(*) FROM projection_thread_messages earlier
    WHERE earlier.thread_id=?1 AND earlier.role IN ('user','assistant')
    AND (earlier.created_at,earlier.message_id)<=(message.created_at,message.message_id)
    ) AS ordinal FROM projection_thread_messages message
    WHERE message_id IN (
        (SELECT message_id FROM projection_thread_messages WHERE thread_id=?1 AND role='user'
         ORDER BY created_at DESC,message_id DESC LIMIT 1),
        (SELECT message_id FROM projection_thread_messages WHERE thread_id=?1 AND role IN ('user','assistant')
         ORDER BY created_at DESC,message_id DESC LIMIT 1)
    ) ORDER BY CASE role WHEN 'user' THEN 0 ELSE 1 END";

fn import_message(
    tx: &Transaction<'_>,
    thread: &str,
    now: &str,
    row: &Row<'_>,
    ordinal: i64,
    role: &str,
) -> Result<()> {
    let id: String = row.get("message_id")?;
    let event_id = format!("migration:v1:message:{id}");
    if tx
        .prepare_cached("SELECT 1 FROM orchestration_events WHERE event_id=?1")?
        .exists([&event_id])?
    {
        return Ok(());
    }
    let item_id = format!("migration:v1:turn-item:{id}");
    let text: String = row.get("text")?;
    let updated: String = row.get("updated_at")?;
    let created = time(&row.get::<_, String>("created_at")?, &time(&updated, now));
    let updated = time(&updated, &created);
    let attachments = json_column(row, "attachments_json")?;
    let attachments = attachments
        .as_array()
        .filter(|items| {
            items.iter().all(|item| {
                ["id", "type", "name", "mimeType"].iter().all(|key| {
                    item[*key]
                        .as_str()
                        .is_some_and(|value| !value.trim().is_empty())
                }) && item["sizeBytes"].as_u64().is_some()
            })
        })
        .map(Vec::as_slice)
        .unwrap_or_default();
    let user = role == "user";
    let mut message = json!({
        "id":id,"threadId":thread,"runId":null,"nodeId":null,"role":role,"text":text,"attachments":attachments,
        "createdBy":if user {"user"} else {"agent"},"creationSource":"server","streaming":false,
        "createdAt":created,"updatedAt":updated
    });
    let status = if row.get::<_, i64>("is_streaming")? == 1 {
        "interrupted"
    } else {
        "completed"
    };
    let kind = if user {
        "user_message"
    } else {
        "assistant_message"
    };
    let mut item = json!({
        "id":item_id,"threadId":thread,"runId":null,"nodeId":null,"providerThreadId":null,"providerTurnId":null,
        "nativeItemRef":null,"parentItemId":null,"ordinal":ordinal,"status":status,"title":null,
        "startedAt":created,"completedAt":updated,"updatedAt":updated,"type":kind,"messageId":id,"text":text
    });
    if user {
        item["createdBy"] = json!("user");
        item["creationSource"] = json!("server");
        item["inputIntent"] = json!("turn_start");
        item["attachments"] = json!(attachments);
    } else {
        item["streaming"] = json!(false);
    }
    let context = json_column(row, "context_json")?;
    if context["version"] == 1 && context["records"].is_array() {
        message["context"] = context.clone();
        item["context"] = context;
    }
    tx.execute(
        "INSERT INTO orchestration_v2_turn_item_positions(thread_id,turn_item_id,ordinal)
        VALUES (?1,?2,?3) ON CONFLICT(thread_id,turn_item_id) DO NOTHING",
        params![thread, item_id, ordinal],
    )?;
    tx.execute("INSERT INTO orchestration_v2_projection_messages(message_id,thread_id,role,streaming,created_at,updated_at,payload_json)
        VALUES (?1,?2,?3,0,?4,?5,?6)", params![id,thread,role,created,updated,message.to_string()])?;
    tx.execute("INSERT INTO orchestration_v2_projection_turn_items(turn_item_id,thread_id,ordinal,type,status,updated_at,payload_json)
        VALUES (?1,?2,?3,?4,?5,?6,?7)", params![item_id,thread,ordinal,kind,status,updated,item.to_string()])?;
    event(
        tx,
        thread,
        &event_id,
        "message.updated",
        &updated,
        &message,
        &json!({}),
    )?;
    event(
        tx,
        thread,
        &item_id,
        "turn-item.updated",
        &updated,
        &item,
        &json!({}),
    )?;
    Ok(())
}

fn writer(path: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    db.busy_timeout(Duration::from_secs(5))?;
    Ok(db)
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub(crate) fn pending_thread_count(path: &Path) -> Result<i64> {
    Ok(writer(path)?.query_row(
        "SELECT count(*) FROM (
            SELECT t.thread_id FROM projection_threads t
            WHERE NOT EXISTS (
                SELECT 1 FROM orchestration_events e INDEXED BY orchestration_events_v2_created_threads_idx
                WHERE e.application_event_version=2 AND e.aggregate_kind='thread'
                  AND e.event_type='thread.created' AND e.stream_id=t.thread_id
            )
            UNION
            SELECT thread_id FROM orchestration_v2_legacy_imports WHERE transcript_imported_at IS NULL
        )",
        [],
        |row| row.get(0),
    )?)
}

pub(crate) fn reconcile_shells(path: &Path) -> Result<()> {
    let mut db = writer(path)?;
    let ids = db.prepare(
        "SELECT t.thread_id FROM projection_threads t
         WHERE NOT EXISTS (SELECT 1 FROM orchestration_v2_projection_threads v2 WHERE v2.thread_id=t.thread_id)
           AND NOT EXISTS (
             SELECT 1 FROM orchestration_events e INDEXED BY orchestration_events_v2_created_threads_idx
             WHERE e.application_event_version=2 AND e.aggregate_kind='thread'
               AND e.event_type='thread.created' AND e.stream_id=t.thread_id
           )
         ORDER BY t.created_at,t.thread_id",
    )?.query_map([], |row| row.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    let now = now();
    for id in ids {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (thread, source_updated) = tx.query_row(
            "SELECT t.*, (SELECT json_group_array(json_object(
                'host',pr.host,'repository',pr.repository,'number',pr.number,'url',pr.url,
                'source',pr.source,'linkedAt',pr.linked_at,'snapshot',json(pr.snapshot_json),'stack',json(pr.stack_json)
              )) FROM projection_thread_pull_requests pr WHERE pr.thread_id=t.thread_id) AS pull_requests_json
             FROM projection_threads t WHERE t.thread_id=?1",
            [&id], |row| Ok((shell(row, &now)?,row.get::<_, String>("updated_at")?)),
        )?;
        let provider = thread["providerInstanceId"].as_str();
        tx.execute(
            "INSERT INTO orchestration_v2_projection_threads
             (thread_id,project_id,title,default_provider,provider_instance_id,runtime_mode,interaction_mode,created_at,updated_at,archived_at,deleted_at,payload_json)
             VALUES (?1,?2,?3,?4,?4,?5,?6,?7,?8,?9,?10,?11)",
            params![id,thread["projectId"].as_str(),thread["title"].as_str(),provider,
                thread["runtimeMode"].as_str(),thread["interactionMode"].as_str(),
                thread["createdAt"].as_str(),thread["updatedAt"].as_str(),thread["archivedAt"].as_str(),
                thread["deletedAt"].as_str(),thread.to_string()],
        )?;
        let meta = json!({"providerInstanceId":provider});
        event(
            &tx,
            &id,
            &format!("migration:v1:thread:{id}:created"),
            "thread.created",
            thread["createdAt"].as_str().unwrap(),
            &thread,
            &meta,
        )?;
        let previews = {
            let mut query = tx.prepare_cached(PREVIEWS)?;
            let mut rows = query.query([&id])?;
            let mut count = 0;
            while let Some(row) = rows.next()? {
                import_message(
                    &tx,
                    &id,
                    &now,
                    row,
                    row.get("ordinal")?,
                    &row.get::<_, String>("role")?,
                )?;
                count += 1;
            }
            count
        };
        event(
            &tx,
            &id,
            &format!("migration:v1:thread:{id}:shell"),
            "thread.metadata-updated",
            thread["updatedAt"].as_str().unwrap(),
            &thread,
            &meta,
        )?;
        tx.execute("INSERT INTO orchestration_v2_legacy_imports(thread_id,source_updated_at,shell_imported_at,imported_message_count)
            VALUES (?1,?2,?3,?4)", params![id,source_updated,now,previews])?;
        tx.commit()?;
    }
    Ok(())
}

const PENDING: &str = "SELECT 1 FROM orchestration_v2_legacy_imports
    WHERE thread_id=?1 AND transcript_imported_at IS NULL";

// Until completion, only the migration events written before the shell are public.
pub(crate) fn published_event(thread: &str, event_id: &str) -> String {
    format!(
        "NOT EXISTS (
            SELECT 1 FROM orchestration_v2_legacy_imports pending
            JOIN orchestration_events imported ON imported.event_id=({event_id})
            WHERE pending.thread_id={thread} AND pending.transcript_imported_at IS NULL
              AND imported.sequence>coalesce((
                SELECT sequence FROM orchestration_events
                WHERE event_id='migration:v1:thread:' || pending.thread_id || ':shell'
              ),0)
        )"
    )
}

pub(crate) fn published_message() -> String {
    published_event("m.thread_id", "'migration:v1:message:' || m.message_id")
}

pub(crate) fn ensure_transcript(dir: &Path, reader: &Connection, thread: &str) -> Result<()> {
    if !reader.prepare_cached(PENDING)?.exists([thread])? {
        return Ok(());
    }
    let mut db = writer(&dir.join("statev2.sqlite"))?;
    let mut cursor = MessageCursor::default();
    let imported_at = now();
    while !hydrate_batch(&mut db, thread, &imported_at, &mut cursor)? {
        std::thread::sleep(BATCH_PAUSE);
    }
    Ok(())
}

#[derive(Default)]
struct MessageCursor {
    created: String,
    id: String,
    count: i64,
}

fn hydrate_batch(
    db: &mut Connection,
    thread: &str,
    imported_at: &str,
    cursor: &mut MessageCursor,
) -> Result<bool> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // Completion or purge by another connection is authoritative at each batch boundary.
    if !tx.prepare_cached(PENDING)?.exists([thread])? {
        return Ok(true);
    }
    let done = {
        let mut query = tx.prepare_cached(MESSAGES)?;
        let mut rows = query.query(params![thread, cursor.created, cursor.id, BATCH_SIZE + 1])?;
        let mut count = 0;
        loop {
            let Some(row) = rows.next()? else { break true };
            if count == BATCH_SIZE {
                cursor.created = row.get("created_at")?;
                cursor.id = row.get("message_id")?;
                break false;
            }
            count += 1;
            let role = row.get::<_, String>("role")?;
            if matches!(role.as_str(), "user" | "assistant") {
                cursor.count += 1;
                import_message(&tx, thread, imported_at, row, cursor.count, &role)?;
            }
        }
    };
    if done {
        tx.execute(
            "UPDATE orchestration_v2_legacy_imports SET transcript_imported_at=?2,imported_message_count=?3,last_error=NULL WHERE thread_id=?1",
            params![thread, now(), cursor.count],
        )?;
    }
    tx.commit()?;
    Ok(done)
}

pub(crate) async fn import_pending_transcripts(dir: &Path) -> Result<usize> {
    let mut db = tokio::task::block_in_place(|| writer(&dir.join("statev2.sqlite")))?;
    let mut cursor = (String::new(), String::new());
    let mut attempted = 0;
    loop {
        let next = tokio::task::block_in_place(|| -> Result<Option<(String, String)>> {
            Ok(db
                .prepare_cached(
                    "SELECT shell_imported_at, thread_id FROM orchestration_v2_legacy_imports
                     WHERE transcript_imported_at IS NULL AND (shell_imported_at, thread_id) > (?1, ?2)
                     ORDER BY shell_imported_at, thread_id LIMIT 1",
                )?
                .query_row(params![cursor.0, cursor.1], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .optional()?)
        })?;
        let Some(next) = next else {
            return Ok(attempted);
        };
        let thread = &next.1;
        let mut messages = MessageCursor::default();
        let imported_at = now();
        loop {
            // Keep each transaction inside the server's ownership scope during shutdown.
            match tokio::task::block_in_place(|| {
                hydrate_batch(&mut db, thread, &imported_at, &mut messages)
            }) {
                Ok(true) => break,
                Ok(false) => tokio::time::sleep(BATCH_PAUSE).await,
                Err(error) => {
                    eprintln!("Failed to hydrate legacy v1 transcript for {thread}: {error}");
                    if let Err(error) = tokio::task::block_in_place(|| {
                        db.execute(
                            "UPDATE orchestration_v2_legacy_imports
                         SET last_error='Transcript hydration failed; retry on next open.'
                         WHERE thread_id=?1 AND transcript_imported_at IS NULL",
                            [thread],
                        )
                    }) {
                        eprintln!(
                            "Failed to record legacy v1 transcript failure for {thread}: {error}"
                        );
                    }
                    break;
                }
            }
        }
        cursor = next;
        attempted += 1;
        tokio::task::yield_now().await;
    }
}
