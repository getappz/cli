//! The thread side of `server.importAcpRegistrySession`, as Node's `thread.create` with an
//! `importedNativeThread` and `AgentSessionImporter.importNativeHistory`.
use super::*;

/// Node's `isNativeHistoryPending` for one thread, or `None` when it is gone.
pub(crate) fn native_history_pending(db: &Connection, thread: &str) -> Result<Option<bool>> {
    Ok(db
        .query_row(
            "SELECT json_extract(t.payload_json,'$.historyOrigin') IS NOT 'v1_import'
                AND NOT EXISTS(SELECT 1 FROM orchestration_v2_projection_runs r WHERE r.thread_id=t.thread_id)
             FROM orchestration_v2_projection_threads t WHERE t.thread_id=?1 AND t.deleted_at IS NULL",
            [thread],
            |row| row.get(0),
        )
        .optional()?)
}

/// A thread bound to the native ACP session, whose next turn loads that session. Its history
/// stays pending until [`write_native_history`].
pub(crate) fn create_imported_thread(
    dir: &Path,
    project: &str,
    instance: &str,
    session: &str,
    title: Option<&str>,
    updated_at: Option<&str>,
    model: &str,
) -> Result<String> {
    let tid = id();
    let (project, instance, session, model) =
        (project.to_owned(), instance.to_owned(), session.to_owned(), model.to_owned());
    let mut metadata = json!({"itemIdentityVersion":2});
    if let Some(title) = title {
        metadata["title"] = title.into();
    }
    if let Some(updated) = updated_at {
        metadata["updatedAt"] = updated.into();
    }
    let title = title.unwrap_or("Imported ACP session").to_owned();
    let thread = tid.clone();
    SqliteWriter::for_dir(dir)?.write(move |tx| {
        let at = now();
        let driver = "acpRegistry";
        let selection = json!({"instanceId":instance,"model":model});
        projection::create_thread(
            tx, &thread, &project, &title, &selection, driver, "approval-required", "default", "web",
            Some("user"), None, None, None, &at,
        )?;
        // The id a later turn's `provider_turn::start` uses, so that turn updates this record.
        let mut provider_thread = format!("provider-thread:provider:{driver}:native-thread:{session}");
        let retained: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_provider_threads WHERE provider_thread_id=?1)",
            [&provider_thread],
            |row| row.get(0),
        )?;
        if retained {
            provider_thread = format!("{provider_thread}:app-thread:{thread}");
        }
        let payload = json!({"id":provider_thread,"driver":driver,"providerInstanceId":instance,
            "providerSessionId":null,"appThreadId":thread,"ownerNodeId":null,
            "nativeThreadRef":{"driver":driver,"nativeId":session,"strength":"strong"},
            "nativeConversationHeadRef":null,"status":"not_loaded","firstRunOrdinal":null,
            "lastRunOrdinal":null,"handoffIds":[],"forkedFrom":null,"contextUsage":null,
            "nativeMetadata":metadata,"createdAt":at,"updatedAt":at});
        tx.execute(
            "INSERT INTO orchestration_v2_projection_provider_threads(provider_thread_id,thread_id,owner_node_id,provider,
                provider_session_id,status,first_run_ordinal,last_run_ordinal,updated_at,payload_json)
             VALUES (?1,?2,NULL,?3,NULL,'not_loaded',NULL,NULL,?4,?5)",
            params![provider_thread, thread, driver, at, payload.to_string()],
        )?;
        projection::event(tx, &thread, None, "provider-thread.updated", &payload, &at)?;
        tx.execute(
            "INSERT INTO native_provider_threads(thread_id,native_session) VALUES (?1,?2)
             ON CONFLICT(thread_id) DO UPDATE SET native_session=?2",
            params![thread, session],
        )?;
        Ok(())
    })?;
    publish_projection(&tid);
    Ok(tid)
}

/// Node's `importNativeHistory` commit: the loaded messages as run-less history, then the
/// `v1_import` origin, once. Returns how many messages were written; none when the thread
/// stopped being pending meanwhile.
pub(crate) fn write_native_history(
    dir: &Path,
    thread: &str,
    messages: Vec<(&'static str, String)>,
) -> Result<usize> {
    let tid = thread.to_owned();
    let written = SqliteWriter::for_dir(dir)?.write(move |tx| {
        if native_history_pending(tx, &tid)? != Some(true) {
            return Ok(0);
        }
        let at = now();
        let messages: Vec<_> =
            messages.into_iter().filter(|(_, text)| !text.trim().is_empty()).collect();
        for (index, (role, text)) in messages.iter().enumerate() {
            history_message(tx, &tid, index, role, text, &at)?;
        }
        let raw: String = tx.query_row(
            "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?1",
            [&tid],
            |row| row.get(0),
        )?;
        let mut payload: Value = serde_json::from_str(&raw)?;
        payload["historyOrigin"] = "v1_import".into();
        payload["updatedAt"] = at.clone().into();
        tx.execute(
            "UPDATE orchestration_v2_projection_threads SET payload_json=?2,updated_at=?3 WHERE thread_id=?1",
            params![tid, payload.to_string(), at],
        )?;
        projection::event(tx, &tid, None, "thread.metadata-updated", &payload, &at)?;
        Ok(messages.len())
    })?;
    publish_projection(thread);
    Ok(written)
}

/// Node's `importedMessageEvents` with the `agent-session-import:v2` prefix.
fn history_message(
    tx: &Transaction,
    thread: &str,
    index: usize,
    role: &str,
    text: &str,
    at: &str,
) -> Result<()> {
    let ordinal = index as i64 + 1;
    let message_id = format!("{thread}:{index:06}");
    let item_id = format!("agent-session-import:v2:turn-item:{thread}:{index:06}");
    let mut item = json!({"id":item_id,"threadId":thread,"runId":null,"nodeId":null,"providerThreadId":null,
        "providerTurnId":null,"nativeItemRef":null,"parentItemId":null,"ordinal":ordinal,"status":"completed",
        "title":null,"startedAt":at,"completedAt":at,"updatedAt":at});
    let kind = match role {
        "reasoning" => "reasoning",
        "user" => "user_message",
        _ => "assistant_message",
    };
    item["type"] = kind.into();
    item["text"] = text.into();
    if role == "reasoning" {
        item["streaming"] = false.into();
    } else {
        let user = role == "user";
        let message = json!({"createdBy":if user {"user"} else {"agent"},"creationSource":"server",
            "id":message_id,"threadId":thread,"runId":null,"nodeId":null,"role":role,"text":text,
            "attachments":[],"streaming":false,"createdAt":at,"updatedAt":at});
        item["messageId"] = message_id.clone().into();
        if user {
            item["createdBy"] = "user".into();
            item["creationSource"] = "server".into();
            item["inputIntent"] = "turn_start".into();
            item["attachments"] = json!([]);
        } else {
            item["streaming"] = false.into();
        }
        tx.execute(
            "INSERT INTO orchestration_v2_projection_messages(message_id,thread_id,role,streaming,created_at,updated_at,payload_json)
             VALUES (?1,?2,?3,0,?4,?4,?5)",
            params![message_id, thread, role, at, message.to_string()],
        )?;
        projection::event(tx, thread, None, "message.updated", &message, at)?;
    }
    tx.execute(
        "INSERT INTO orchestration_v2_turn_item_positions(thread_id,turn_item_id,ordinal)
         VALUES (?1,?2,?3) ON CONFLICT(thread_id,turn_item_id) DO NOTHING",
        params![thread, item_id, ordinal],
    )?;
    tx.execute(
        "INSERT INTO orchestration_v2_projection_turn_items(turn_item_id,thread_id,ordinal,type,status,updated_at,payload_json)
         VALUES (?1,?2,?3,?4,'completed',?5,?6)",
        params![item_id, thread, ordinal, kind, at, item.to_string()],
    )?;
    projection::event(tx, thread, None, "turn-item.updated", &item, at)
}
