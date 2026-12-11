//! Node's `McpToolAccess.writesEnvironment` caller check (no `linkedCallers` option), for MCP
//! tools that change the environment as a whole.
use crate::serve::auth::McpPrincipal;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use std::path::Path;

pub(crate) type Failure = (&'static str, String);

pub(crate) fn unavailable() -> Failure {
    (
        "orchestration_error",
        "The operation could not be completed.".into(),
    )
}

/// Node's order: a read-only client, a credential that cannot control threads, a calling thread
/// that is gone or no longer running, work a fenced link started, then the caller's modes.
pub(crate) fn writes_environment(dir: &Path, principal: &McpPrincipal) -> Result<(), Failure> {
    let denied = |message: String| ("capability_denied", message);
    if !principal
        .scopes
        .iter()
        .any(|s| s == "orchestration:operate")
    {
        return Err(denied(super::READ_ONLY_ATTACHMENT.into()));
    }
    if !principal.scopes.iter().any(|s| s == "orchestration:read") {
        return Err(denied("This credential cannot control threads.".into()));
    }
    let rank = |mode: &str| crate::provider_jobs::rank(mode).map_err(|_| unavailable());
    let mut runtime = rank(&principal.runtime_mode_ceiling)?;
    let mut interaction = if principal.plan_only {
        "plan"
    } else {
        "default"
    }
    .to_owned();
    let db =
        Connection::open_with_flags(dir.join("statev2.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|_| unavailable())?;
    let sessions: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='native_agent_mcp_sessions')",
            [],
            |r| r.get(0),
        )
        .map_err(|_| unavailable())?;
    // Agent sessions are bound by the native MCP bridge, never by tool arguments.
    let bound: Option<(String, String)> = if sessions {
        db.query_row(
            "SELECT thread_id,run_id FROM native_agent_mcp_sessions WHERE session_id=?1",
            [&principal.session_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(|_| unavailable())?
    } else {
        None
    };
    if let Some((thread, run)) = bound {
        let caller: Option<(bool, bool, String, String, Option<String>)> = db
            .query_row(
                "SELECT t.archived_at IS NULL,
                    EXISTS(SELECT 1 FROM native_provider_jobs j
                      WHERE j.run_id=?2 AND j.thread_id=t.thread_id AND j.state='running'
                        AND t.provider_instance_id=json_extract(j.selection,'$.instanceId')),
                    t.runtime_mode,t.interaction_mode,
                    CASE WHEN json_extract(t.payload_json,'$.linkOrigin') IS NOT NULL
                           AND json_extract(t.payload_json,'$.linkOrigin.access') IS NOT 'full-access'
                           AND json_extract(t.payload_json,'$.linkOrigin.adopted') IS NOT 1
                         THEN COALESCE(json_extract(t.payload_json,'$.linkOrigin.label'),'') END
                 FROM orchestration_v2_projection_threads t
                 WHERE t.thread_id=?1 AND t.deleted_at IS NULL",
                [&thread, &run],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()
            .map_err(|_| unavailable())?;
        let Some((unarchived, running, mode, caller_interaction, fenced)) = caller else {
            return Err((
                "thread_not_found",
                "The calling thread was not found.".into(),
            ));
        };
        if !unarchived || !running {
            return Err((
                "parent_not_active",
                "The calling provider no longer owns an active thread run.".into(),
            ));
        }
        if let Some(label) = fenced {
            return Err(denied(format!(
                "This work was started from {label} through a linked environment, so it cannot change projects or environment settings. A link paired with full access is not limited this way."
            )));
        }
        runtime = runtime.min(rank(&mode)?);
        if interaction == "default" {
            interaction = caller_interaction;
        }
    }
    if runtime != rank("full-access")? || interaction != "default" {
        return Err(denied(
            "Changing projects or environment settings needs a live full-access/default calling thread or a full-access client.".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn principal(scopes: &[&str], mode: &str, plan_only: bool, session: &str) -> McpPrincipal {
        McpPrincipal {
            peer_link: false,
            schedule_write: false,
            plan_only,
            link_expires_at: None,
            session_id: session.into(),
            thread_id: None,
            scopes: scopes.iter().map(|s| s.to_string()).collect(),
            runtime_mode_ceiling: mode.into(),
        }
    }

    #[test]
    fn refuses_as_node_s_writes_environment_does() {
        let tmp = tempfile::tempdir().unwrap();
        crate::migrations::startup::standalone(&tmp.path().join("statev2.sqlite"), |_| Ok(()))
            .unwrap();
        let db = Connection::open(tmp.path().join("statev2.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS native_provider_jobs(run_id TEXT PRIMARY KEY,thread_id TEXT,selection TEXT,state TEXT);
             CREATE TABLE IF NOT EXISTS native_agent_mcp_sessions(session_id TEXT PRIMARY KEY,thread_id TEXT,run_id TEXT);
             INSERT INTO native_agent_mcp_sessions VALUES('gone','missing-thread','run');",
        )
        .unwrap();
        let operate = ["orchestration:read", "orchestration:operate"];
        let check = |p: McpPrincipal| writes_environment(tmp.path(), &p);
        assert_eq!(
            check(principal(&operate, "full-access", false, "client")),
            Ok(())
        );
        assert_eq!(
            check(principal(
                &["orchestration:read"],
                "full-access",
                false,
                "client"
            )),
            Err((
                "capability_denied",
                crate::mcp_server::READ_ONLY_ATTACHMENT.into()
            ))
        );
        let modes = "Changing projects or environment settings needs a live full-access/default calling thread or a full-access client.";
        assert_eq!(
            check(principal(&operate, "auto", false, "client")),
            Err(("capability_denied", modes.into()))
        );
        assert_eq!(
            check(principal(&operate, "full-access", true, "client")),
            Err(("capability_denied", modes.into()))
        );
        assert_eq!(
            check(principal(&operate, "full-access", false, "gone")),
            Err((
                "thread_not_found",
                "The calling thread was not found.".into()
            ))
        );
    }
}
