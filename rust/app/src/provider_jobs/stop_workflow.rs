//! Node's `ThreadManagementService.stopWorkflow` refusals. Only a live Claude session can stop a
//! workflow, and Rust runs no Claude session that tracks workflow tasks, so a running one is
//! left by a Node process that is gone: Node then answers "unavailable" too.
use super::*;

pub(crate) fn stop_workflow(dir: &Path, thread: &str, subagent: &str) -> &'static str {
    let reason = || -> Result<&'static str> {
        let db = open(dir)?;
        let live: Option<bool> = db
            .query_row(
                "SELECT deleted_at IS NULL FROM orchestration_v2_projection_threads WHERE thread_id=?1",
                [thread],
                |row| row.get(0),
            )
            .optional()?;
        if live != Some(true) {
            return Ok("unavailable");
        }
        let task: Option<String> = db
            .query_row(
                "SELECT payload_json FROM orchestration_v2_projection_subagents
                 WHERE thread_id=?1 AND subagent_id=?2",
                [thread, subagent],
                |row| row.get(0),
            )
            .optional()?;
        let Some(task) = task else {
            return Ok("not-running");
        };
        let task: Value = serde_json::from_str(&task)?;
        if task["workflow"].is_null() || task["status"] != "running" {
            return Ok("not-running");
        }
        if task["origin"] != "provider_native" || task["driver"] != "claudeAgent" {
            return Ok("unsupported");
        }
        Ok("unavailable")
    };
    reason().unwrap_or("unavailable")
}

pub(crate) fn message(reason: &str) -> &'static str {
    match reason {
        "not-running" => "This workflow is no longer running.",
        "unsupported" => "This provider cannot stop a workflow.",
        _ => "This workflow has no live provider task.",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_like_node_for_each_task_state() {
        let dir = tempfile::tempdir().unwrap();
        let db = Connection::open(dir.path().join("statev2.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE orchestration_v2_projection_threads(thread_id TEXT, deleted_at TEXT);
             CREATE TABLE orchestration_v2_projection_subagents(thread_id TEXT, subagent_id TEXT, payload_json TEXT);
             INSERT INTO orchestration_v2_projection_threads VALUES ('t','' ),('gone','x');
             UPDATE orchestration_v2_projection_threads SET deleted_at=NULL WHERE thread_id='t';",
        )
        .unwrap();
        let task = |id: &str, payload: Value| {
            db.execute(
                "INSERT INTO orchestration_v2_projection_subagents VALUES ('t',?1,?2)",
                [id, &payload.to_string()],
            )
            .unwrap();
        };
        let claude = json!({"workflow":{"name":"w"},"status":"running","origin":"provider_native","driver":"claudeAgent"});
        task("live", claude.clone());
        task(
            "done",
            json!({"workflow":{"name":"w"},"status":"completed","origin":"provider_native","driver":"claudeAgent"}),
        );
        task(
            "plain",
            json!({"status":"running","origin":"provider_native","driver":"claudeAgent"}),
        );
        task(
            "codex",
            json!({"workflow":{"name":"w"},"status":"running","origin":"provider_native","driver":"codex"}),
        );
        task(
            "ours",
            json!({"workflow":{"name":"w"},"status":"running","origin":"orchestrator","driver":"claudeAgent"}),
        );
        let stop = |thread, subagent| stop_workflow(dir.path(), thread, subagent);
        assert_eq!(stop("t", "live"), "unavailable");
        assert_eq!(stop("t", "done"), "not-running");
        assert_eq!(stop("t", "plain"), "not-running");
        assert_eq!(stop("t", "missing"), "not-running");
        assert_eq!(stop("t", "codex"), "unsupported");
        assert_eq!(stop("t", "ours"), "unsupported");
        assert_eq!(stop("gone", "live"), "unavailable");
        assert_eq!(stop("nowhere", "live"), "unavailable");
    }
}
