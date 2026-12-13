//! Opening a guest share on a thread, as Node's `thread.guest-share.open` decides it. Node
//! dispatches it through its orchestrator; this writes the same `thread.guest-share-updated`
//! event and thread projection in one transaction, as the other thread-field commands do.
use super::*;

/// Replaces the thread's guest share with a fresh one and returns it. Fails for a missing,
/// deleted or archived thread, and while the current share still has messages waiting.
pub(crate) fn open_share(
    dir: &Path,
    thread_id: &str,
    share_id: &str,
    host: &str,
    expires_at: &str,
) -> Result<Value> {
    let mut db = open(dir)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut thread = organize::read_thread(&tx, thread_id)?;
    if !thread["archivedAt"].is_null() {
        return Err("Archived threads cannot be shared.".into());
    }
    let waiting = thread["guestShare"]["messages"]
        .as_array()
        .is_some_and(|messages| {
            messages
                .iter()
                .any(|message| message["status"] == "pending")
        });
    if waiting {
        return Err("Answer or dismiss waiting guest messages before replacing this link.".into());
    }
    let at = now();
    let share = json!({
        "id": share_id, "host": host, "createdAt": at, "expiresAt": expires_at,
        "guestName": null, "messages": [],
    });
    thread["guestShare"] = share.clone();
    thread["updatedAt"] = at.clone().into();
    organize::save_thread(&tx, thread_id, "thread.guest-share-updated", &thread, &at)?;
    tx.commit()?;
    worker::notify();
    publish_projection(thread_id);
    Ok(share)
}

#[cfg(test)]
pub(crate) fn test_database(archived: bool) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    crate::migrations::startup::standalone(&dir.path().join("statev2.sqlite"), |_| Ok(())).unwrap();
    let mut db = open(dir.path()).unwrap();
    let at = now();
    let tx = db.transaction().unwrap();
    tx.execute("INSERT INTO projection_projects(project_id,title,workspace_root,scripts_json,created_at,updated_at,tracked_folders_json)
            VALUES('project','Project',?1,'[]',?2,?2,'[]')",params![dir.path().to_str(),at]).unwrap();
    projection::create_thread(
        &tx,
        "thread",
        "project",
        "Thread",
        &json!({"instanceId":"pi","model":"default"}),
        "pi",
        "approval-required",
        "default",
        "web",
        None,
        None,
        None,
        None,
        &at,
    )
    .unwrap();
    if archived {
        tx.execute(
                "UPDATE orchestration_v2_projection_threads SET payload_json=json_set(payload_json,'$.archivedAt',?1)",
                [&at],
            )
            .unwrap();
    }
    tx.commit().unwrap();
    dir
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thread(dir: &Path) -> Value {
        let db = open(dir).unwrap();
        let raw: String = db
            .query_row(
                "SELECT payload_json FROM orchestration_v2_projection_threads",
                [],
                |row| row.get(0),
            )
            .unwrap();
        serde_json::from_str(&raw).unwrap()
    }

    #[test]
    fn opens_a_share_and_replaces_it_with_a_new_one() {
        let dir = test_database(false);
        let share = open_share(
            dir.path(),
            "thread",
            "first",
            "env.t3.test",
            "2030-01-01T00:00:00.000Z",
        )
        .unwrap();
        assert_eq!(share["id"], "first");
        assert_eq!(share["guestName"], Value::Null);
        assert_eq!(share["messages"], json!([]));
        assert_eq!(thread(dir.path())["guestShare"], share);
        let db = open(dir.path()).unwrap();
        let events: i64 = db
            .query_row(
                "SELECT count(*) FROM orchestration_events WHERE event_type='thread.guest-share-updated'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(events, 1);

        open_share(
            dir.path(),
            "thread",
            "second",
            "env.t3.test",
            "2030-01-01T00:00:00.000Z",
        )
        .unwrap();
        assert_eq!(thread(dir.path())["guestShare"]["id"], "second");
    }

    #[test]
    fn keeps_a_share_with_waiting_messages_and_refuses_archived_and_unknown_threads() {
        let dir = test_database(false);
        open_share(
            dir.path(),
            "thread",
            "first",
            "env.t3.test",
            "2030-01-01T00:00:00.000Z",
        )
        .unwrap();
        let db = open(dir.path()).unwrap();
        db.execute(
            "UPDATE orchestration_v2_projection_threads SET payload_json=json_set(payload_json,'$.guestShare.messages',json('[{\"id\":\"m\",\"text\":\"hi\",\"status\":\"pending\",\"submittedAt\":\"2030-01-01T00:00:00.000Z\"}]'))",
            [],
        )
        .unwrap();
        assert!(
            open_share(
                dir.path(),
                "thread",
                "second",
                "env.t3.test",
                "2030-01-01T00:00:00.000Z"
            )
            .is_err()
        );
        assert_eq!(thread(dir.path())["guestShare"]["id"], "first");
        assert!(
            open_share(
                dir.path(),
                "missing",
                "x",
                "env.t3.test",
                "2030-01-01T00:00:00.000Z"
            )
            .is_err()
        );

        let archived = test_database(true);
        assert!(
            open_share(
                archived.path(),
                "thread",
                "x",
                "env.t3.test",
                "2030-01-01T00:00:00.000Z"
            )
            .is_err()
        );
        assert!(thread(archived.path())["guestShare"].is_null());
    }
}
