//! RPCs Node answers through a provider's live session: `provider.mcpSignIn.*` and
//! `provider.uploadFeedback`. Rust keeps no provider session open between turns, so these give
//! the answers Node gives once that session has ended.
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};

/// The thread's active provider thread id and its provider threads, oldest first; `None` when
/// the thread is missing or deleted.
fn records(
    db: &Connection,
    thread: &str,
) -> rusqlite::Result<Option<(Option<String>, Vec<Value>)>> {
    let Some(active) = db
        .query_row(
            "SELECT active_provider_thread_id FROM orchestration_v2_projection_threads
             WHERE thread_id=?1 AND deleted_at IS NULL",
            [thread],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
    else {
        return Ok(None);
    };
    let mut statement = db.prepare(
        "SELECT payload_json FROM orchestration_v2_projection_provider_threads
         WHERE thread_id=?1 ORDER BY updated_at, provider_thread_id",
    )?;
    let threads = statement
        .query_map([thread], |row| row.get::<_, String>(0))?
        .filter_map(|row| row.ok().and_then(|raw| serde_json::from_str(&raw).ok()))
        .collect();
    Ok(Some((active, threads)))
}

fn has_session(provider_thread: &Value) -> bool {
    provider_thread["providerSessionId"].as_str().is_some()
}

/// Node's `McpSignIn.start`/`complete` answer when the agent session cannot be reached.
pub(super) fn mcp_sign_in(db: &Connection, payload: &Value, complete: bool) -> Value {
    let server = payload["server"].as_str().unwrap_or_default();
    let thread = payload["threadId"].as_str().unwrap_or_default();
    let detail = match records(db, thread) {
        Ok(Some(_)) => {
            "The agent session has ended. Send a message, then sign in again.".to_owned()
        }
        // Node hides lookup failures behind a generic line.
        _ if complete => format!("Couldn't finish the sign-in to {server}."),
        _ => format!("Couldn't start the sign-in to {server}."),
    };
    json!({"_tag":"ProviderMcpSignInError","server":server,"detail":detail})
}

/// Node's `provider.uploadFeedback` answer when no live provider session holds the thread.
pub(super) fn upload_feedback(db: &Connection, payload: &Value) -> Value {
    let thread = payload["threadId"].as_str().unwrap_or_default();
    let cause = match records(db, thread) {
        Ok(Some((active, threads))) => {
            let provider_thread = threads
                .iter()
                .find(|candidate| active.is_some() && candidate["id"].as_str() == active.as_deref())
                .or(threads.last());
            if provider_thread.is_some_and(has_session) {
                json!("The provider session is no longer running. Send a message first.")
            } else {
                json!("No provider session has run in this thread yet.")
            }
        }
        // Node sends its projection lookup failure as the cause.
        Ok(None) => json!({
            "name": "OrchestratorProjectionError",
            "message": format!("Failed to load orchestration projection for thread {thread}."),
            "cause": {
                "name": "ProjectionStoreThreadNotFoundError",
                "message": format!("No orchestration projection exists for thread {thread}."),
            },
        }),
        Err(error) => json!(error.to_string()),
    };
    json!({"_tag":"ProviderUploadFeedbackError","threadId":thread,"cause":cause})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE orchestration_v2_projection_threads (thread_id TEXT, active_provider_thread_id TEXT, deleted_at TEXT);
             CREATE TABLE orchestration_v2_projection_provider_threads (thread_id TEXT, provider_thread_id TEXT, updated_at TEXT, payload_json TEXT);
             INSERT INTO orchestration_v2_projection_threads VALUES ('fresh', NULL, NULL), ('ran', 'pt-1', NULL), ('gone', NULL, '2026-01-01');
             INSERT INTO orchestration_v2_projection_provider_threads VALUES
               ('ran', 'pt-1', '1', '{\"id\":\"pt-1\",\"providerSessionId\":\"ps-1\"}'),
               ('ran', 'pt-2', '2', '{\"id\":\"pt-2\",\"providerSessionId\":null}');",
        )
        .unwrap();
        db
    }

    #[test]
    fn upload_feedback_reports_the_ended_session_like_node() {
        let db = db();
        let cause =
            |thread: &str| upload_feedback(&db, &json!({"threadId":thread}))["cause"].clone();
        // The active provider thread wins over the newest one, as in Node.
        assert_eq!(
            cause("ran"),
            "The provider session is no longer running. Send a message first."
        );
        assert_eq!(
            cause("fresh"),
            "No provider session has run in this thread yet."
        );
        assert_eq!(
            cause("gone")["message"],
            "Failed to load orchestration projection for thread gone."
        );
        assert_eq!(
            upload_feedback(&db, &json!({"threadId":"ran"}))["_tag"],
            "ProviderUploadFeedbackError"
        );
    }

    #[test]
    fn mcp_sign_in_reports_the_ended_session_like_node() {
        let db = db();
        let input =
            |thread: &str| json!({"threadId":thread,"providerThreadId":"pt-1","server":"linear"});
        assert_eq!(
            mcp_sign_in(&db, &input("ran"), false),
            json!({"_tag":"ProviderMcpSignInError","server":"linear",
                "detail":"The agent session has ended. Send a message, then sign in again."})
        );
        assert_eq!(
            mcp_sign_in(&db, &input("missing"), false)["detail"],
            "Couldn't start the sign-in to linear."
        );
        assert_eq!(
            mcp_sign_in(&db, &input("missing"), true)["detail"],
            "Couldn't finish the sign-in to linear."
        );
    }
}
