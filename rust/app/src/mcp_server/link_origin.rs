//! Node's `mcp/linkOrigin.ts`: below full access, work a link starts here (all of it carries that
//! session in `linkOrigin`) may change only work from the same link. Reads are not fenced.

use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};

use crate::serve::auth::McpPrincipal;

/// The link a caller acts for: the link that started its thread, or its own link session.
pub(crate) fn caller(db: &Connection, principal: &McpPrincipal) -> rusqlite::Result<Option<Value>> {
    if let Some(thread) = &principal.thread_id {
        let origin: Option<String> = db
            .query_row(
                "SELECT json_extract(payload_json,'$.linkOrigin') FROM orchestration_v2_projection_threads
                 WHERE thread_id=?1",
                [thread],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        if let Some(origin) = origin.and_then(|origin| serde_json::from_str(&origin).ok()) {
            return Ok(Some(origin));
        }
    }
    if !principal.peer_link {
        return Ok(None);
    }
    let label: Option<String> = db
        .query_row(
            "SELECT client_label FROM auth_sessions WHERE session_id=?1",
            [&principal.session_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    Ok(Some(json!({
        "sessionId": principal.session_id,
        "label": label.unwrap_or_default(),
        "access": principal.runtime_mode_ceiling,
    })))
}

/// The link that fences a caller: one paired below full access that its user here has not adopted.
pub(crate) fn fencing(
    db: &Connection,
    principal: &McpPrincipal,
) -> rusqlite::Result<Option<Value>> {
    Ok(caller(db, principal)?
        .filter(|origin| origin["access"] != "full-access" && origin["adopted"] != true))
}

/// Node's `assertSameLink`, as the coded refusal the MCP layer returns.
pub(crate) fn assert_same_link(
    db: &Connection,
    principal: &McpPrincipal,
    thread: &str,
) -> std::result::Result<(), String> {
    if principal.thread_id.as_deref() == Some(thread) {
        return Ok(());
    }
    let Some(origin) = fencing(db, principal).map_err(|error| error.to_string())? else {
        return Ok(());
    };
    let target: Option<Option<String>> = db
        .query_row(
            "SELECT json_extract(payload_json,'$.linkOrigin.sessionId') FROM orchestration_v2_projection_threads
             WHERE thread_id=?1 AND deleted_at IS NULL",
            [thread],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    match target {
        Some(session) if session.as_deref() != origin["sessionId"].as_str() => Err(json!({
            "code": "capability_denied",
            "message": format!(
                "This work was started from {} through a linked environment, so it may change only threads that link started. A link paired with full access is not limited this way.",
                origin["label"].as_str().unwrap_or_default()
            ),
        })
        .to_string()),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn principal(peer_link: bool, access: &str, thread: Option<&str>) -> McpPrincipal {
        McpPrincipal {
            peer_link,
            schedule_write: false,
            plan_only: false,
            link_expires_at: None,
            session_id: "link-session".into(),
            thread_id: thread.map(str::to_owned),
            scopes: vec!["orchestration:read".into(), "orchestration:operate".into()],
            runtime_mode_ceiling: access.into(),
        }
    }

    fn db() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            r#"CREATE TABLE auth_sessions(session_id TEXT, client_label TEXT);
            INSERT INTO auth_sessions VALUES ('link-session', 'Laptop');
            CREATE TABLE orchestration_v2_projection_threads(thread_id TEXT, payload_json TEXT, deleted_at TEXT);
            INSERT INTO orchestration_v2_projection_threads VALUES
              ('user-thread', '{}', NULL),
              ('link-thread', '{"linkOrigin":{"sessionId":"link-session","label":"Laptop","access":"approval-required"}}', NULL),
              ('other-link', '{"linkOrigin":{"sessionId":"other","label":"Desk","access":"approval-required"}}', NULL),
              ('deleted', '{}', '2026-12-01');"#,
        )
        .unwrap();
        db
    }

    #[test]
    fn a_link_below_full_access_changes_only_threads_it_started() {
        let db = db();
        let link = principal(true, "approval-required", None);
        assert_eq!(
            caller(&db, &link).unwrap(),
            Some(json!({"sessionId":"link-session","label":"Laptop","access":"approval-required"}))
        );
        assert!(assert_same_link(&db, &link, "link-thread").is_ok());
        let refused: Value =
            serde_json::from_str(&assert_same_link(&db, &link, "user-thread").unwrap_err())
                .unwrap();
        assert_eq!(refused["code"], "capability_denied");
        assert_eq!(
            refused["message"],
            "This work was started from Laptop through a linked environment, so it may change only threads that link started. A link paired with full access is not limited this way."
        );
        assert!(assert_same_link(&db, &link, "other-link").is_err());
        // A deleted or unknown thread is left to the tool to report.
        assert!(assert_same_link(&db, &link, "deleted").is_ok());
        assert!(assert_same_link(&db, &link, "missing").is_ok());
    }

    #[test]
    fn full_access_links_and_local_callers_are_not_fenced() {
        let db = db();
        assert!(
            assert_same_link(&db, &principal(true, "full-access", None), "user-thread").is_ok()
        );
        let local = principal(false, "approval-required", None);
        assert_eq!(caller(&db, &local).unwrap(), None);
        assert!(assert_same_link(&db, &local, "user-thread").is_ok());
    }

    #[test]
    fn an_agent_in_a_thread_a_link_started_acts_for_that_link() {
        let db = db();
        let agent = principal(false, "approval-required", Some("link-thread"));
        assert_eq!(
            caller(&db, &agent).unwrap().unwrap()["sessionId"],
            "link-session"
        );
        assert!(assert_same_link(&db, &agent, "user-thread").is_err());
        assert!(assert_same_link(&db, &agent, "link-thread").is_ok());
        let local_agent = principal(false, "approval-required", Some("user-thread"));
        assert!(assert_same_link(&db, &local_agent, "other-link").is_ok());
    }
}
