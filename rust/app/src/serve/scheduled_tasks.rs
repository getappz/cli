//! `scheduledTasks.subscribe`: the automation list, as Node's `ScheduledTaskService.list` builds it.
//! Firing automations on their schedule is `runner`; creating, editing, pausing, deleting and
//! running them by hand is `edit`; running them when their URL is called is `webhook`. The tables
//! come from Node's migrations.

mod edit;
mod input;
pub(crate) mod mcp;
mod runner;
mod schedule;
mod template;
mod webhook;

pub(in crate::serve) use edit::call;
pub(super) use runner::run;
pub(in crate::serve) use webhook::{ROUTE as HOOK_ROUTE, http as hook};

use super::{Connection, Path, Value, json};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Node's `ScheduledTaskError`: what a failed call tells the client.
#[derive(Debug)]
pub(in crate::serve) struct TaskError {
    pub(super) message: String,
    pub(super) task_id: Option<String>,
}

impl TaskError {
    fn new(message: impl Into<String>, task_id: &str) -> Self {
        Self {
            message: message.into(),
            task_id: Some(task_id.to_owned()),
        }
    }

    fn general(message: &str) -> Self {
        Self {
            message: message.to_owned(),
            task_id: None,
        }
    }

    /// The error as the socket sends it.
    pub(in crate::serve) fn wire(&self) -> Value {
        let mut error = json!({"_tag": "ScheduledTaskError", "message": self.message});
        if let Some(id) = &self.task_id {
            error["taskId"] = id.as_str().into();
        }
        error
    }
}

impl std::fmt::Display for TaskError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TaskError {}

/// JavaScript's `encodeURIComponent` set.
const URI_COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');
const WEBHOOK_ROUTE_PREFIX: &str = "/api/hooks";

/// The list result. Webhook endpoints are only for sessions that may operate, as in Node's
/// `withVisibleWebhookUrls`.
pub(super) fn list(dir: &Path, operate: bool) -> Result<Value> {
    let db = super::shell::open(dir)?;
    let tasks = read_tasks(&db, operate, webhook_policy_block().as_deref(), None)?;
    let mut result = json!({ "tasks": tasks });
    if let Ok(zone) = iana_time_zone::get_timezone() {
        result["timeZone"] = zone.into();
    }
    Ok(result)
}

/// Why a managed policy stops webhook tasks, in Node's `managedPolicyDeniedMessage` words.
fn webhook_policy_block() -> Option<String> {
    policy_block(crate::policy_cli::installed_policy())
}

/// A policy that cannot be read cannot be shown to allow webhook tasks, and the route is public,
/// so it blocks them (Node does not start at all with a policy it cannot use).
fn policy_block(
    installed: std::result::Result<Option<(std::path::PathBuf, Value)>, String>,
) -> Option<String> {
    let document = match installed {
        Ok(None) => return None,
        Ok(Some((_, document))) => document,
        Err(error) => {
            eprintln!("Webhook tasks are blocked: {error}");
            return Some(
                "The managed policy could not be read, so webhook tasks are blocked.".to_owned(),
            );
        }
    };
    (document["limits"]["webhookTasks"] == false).then(|| {
        let organization = document["organization"].as_str().unwrap_or_default();
        format!("{organization}'s policy does not allow webhook tasks.")
    })
}

/// All tasks, or just `only`.
fn read_tasks(
    db: &Connection,
    operate: bool,
    policy_block: Option<&str>,
    only: Option<&str>,
) -> Result<Vec<Value>> {
    // Not updated_at: toggles, runs and edits rewrite it, and clients render this order as-is.
    let mut query = db.prepare(
        "SELECT task_id,title,prompt,enabled,schedule_json,project_id,thread_id,thread_mode,
                workspace_strategy_json,model_selection_json,runtime_mode,interaction_mode,
                created_by,creation_source,created_at,updated_at,next_run_at,last_run_at,
                last_run_status,last_run_error,run_count,webhook_token,webhook_secret
         FROM scheduled_tasks WHERE ?1 IS NULL OR task_id=?1 ORDER BY created_at DESC, task_id ASC",
    )?;
    // A row whose JSON columns do not parse fails the list, as Node's decode does.
    let rows = query.query_map([only], |row| {
        let task = json!({
            "id": row.get::<_, String>(0)?, "title": row.get::<_, String>(1)?,
            "prompt": row.get::<_, String>(2)?, "enabled": row.get::<_, i64>(3)? == 1,
            "schedule": row.get::<_, Value>(4)?, "projectId": row.get::<_, String>(5)?,
            "threadId": row.get::<_, Option<String>>(6)?,
            "workspaceStrategy": row.get::<_, Value>(8)?, "modelSelection": row.get::<_, Value>(9)?,
            "runtimeMode": row.get::<_, String>(10)?, "interactionMode": row.get::<_, String>(11)?,
            "createdBy": row.get::<_, String>(12)?, "creationSource": row.get::<_, String>(13)?,
            "createdAt": row.get::<_, String>(14)?, "updatedAt": row.get::<_, String>(15)?,
            "nextRunAt": row.get::<_, Option<String>>(16)?,
            "lastRunAt": row.get::<_, Option<String>>(17)?,
            "lastRunStatus": row.get::<_, String>(18)?,
            "lastRunError": row.get::<_, Option<String>>(19)?,
            "runCount": row.get::<_, i64>(20)?,
        });
        Ok((
            task,
            row.get::<_, Option<String>>(7)?,
            row.get::<_, Option<String>>(21)?,
            row.get::<_, Option<String>>(22)?.is_some(),
        ))
    })?;
    let mut tasks = Vec::new();
    for row in rows {
        let (mut task, thread_mode, token, has_secret) = row?;
        if let Some(mode) = thread_mode {
            task["threadMode"] = mode.into();
        }
        let webhook = task["schedule"]["type"] == "webhook";
        if let (true, true, Some(token)) = (operate, webhook, token) {
            let id = task["id"].as_str().unwrap_or_default().to_owned();
            let encoded = utf8_percent_encode(&id, URI_COMPONENT);
            // Without the cloud relay there is no public URL, as in Node with no relay origin.
            task["webhook"] = json!({
                "path": format!("{WEBHOOK_ROUTE_PREFIX}/{encoded}/{token}"),
                "url": null,
                "hasSecret": has_secret,
            });
        }
        if let (true, Some(block)) = (webhook, policy_block) {
            task["blockedByPolicy"] = block.into();
        }
        tasks.push(task);
    }
    Ok(tasks)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TABLE: &str = "CREATE TABLE scheduled_tasks (task_id TEXT PRIMARY KEY, title TEXT NOT NULL,
        prompt TEXT NOT NULL, enabled INTEGER NOT NULL, schedule_json TEXT NOT NULL,
        project_id TEXT NOT NULL, thread_id TEXT, workspace_strategy_json TEXT NOT NULL,
        model_selection_json TEXT NOT NULL, runtime_mode TEXT NOT NULL, interaction_mode TEXT NOT NULL,
        created_by TEXT NOT NULL, creation_source TEXT NOT NULL, created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL, next_run_at TEXT, last_run_at TEXT, last_run_status TEXT NOT NULL,
        last_run_error TEXT, run_count INTEGER NOT NULL, webhook_token TEXT, webhook_secret TEXT,
        last_run_webhook_delivery_id TEXT, thread_mode TEXT, pending_outcome_thread_id TEXT,
        pending_outcome_message_id TEXT)";

    fn insert(db: &Connection, id: &str, schedule: &str, created: &str, token: Option<&str>) {
        db.execute(
            "INSERT INTO scheduled_tasks VALUES (?1,'Title','Prompt',1,?2,'project-1',NULL,
             '{\"type\":\"root\"}','{\"instanceId\":\"codex\",\"model\":\"m\"}','full-access','default',
             'agent','mcp',?3,?3,NULL,NULL,'never',NULL,0,?4,'secret',NULL,'continue',NULL,NULL)",
            rusqlite::params![id, schedule, created, token],
        )
        .unwrap();
    }

    #[test]
    fn lists_tasks_newest_first_in_nodes_shape() {
        let db = Connection::open_in_memory().unwrap();
        db.execute(TABLE, []).unwrap();
        insert(
            &db,
            "older",
            r#"{"type":"once","runAt":"2026-12-07T15:54:29.657Z"}"#,
            "2026-12-01T00:00:00.000Z",
            None,
        );
        insert(
            &db,
            "newer",
            r#"{"type":"interval","everyMinutes":5}"#,
            "2026-12-02T00:00:00.000Z",
            None,
        );
        let tasks = read_tasks(&db, true, None, None).unwrap();
        assert_eq!(tasks[0]["id"], "newer");
        assert_eq!(
            tasks[1],
            json!({
                "id": "older", "title": "Title", "prompt": "Prompt", "enabled": true,
                "schedule": {"type":"once","runAt":"2026-12-07T15:54:29.657Z"},
                "projectId": "project-1", "threadId": null, "threadMode": "continue",
                "workspaceStrategy": {"type":"root"},
                "modelSelection": {"instanceId":"codex","model":"m"},
                "runtimeMode": "full-access", "interactionMode": "default",
                "createdBy": "agent", "creationSource": "mcp",
                "createdAt": "2026-12-01T00:00:00.000Z", "updatedAt": "2026-12-01T00:00:00.000Z",
                "nextRunAt": null, "lastRunAt": null, "lastRunStatus": "never",
                "lastRunError": null, "runCount": 0,
            })
        );
    }

    #[test]
    fn webhook_endpoints_are_only_shown_to_operators_and_policy_blocks_are_reported() {
        let db = Connection::open_in_memory().unwrap();
        db.execute(TABLE, []).unwrap();
        insert(
            &db,
            "scheduled-task:a b",
            r#"{"type":"webhook","signature":null}"#,
            "2026-12-01T00:00:00.000Z",
            Some("tok"),
        );
        let block = "Example Corp's policy does not allow webhook tasks.";
        let operator = &read_tasks(&db, true, Some(block), None).unwrap()[0];
        assert_eq!(
            operator["webhook"],
            json!({"path":"/api/hooks/scheduled-task%3Aa%20b/tok","url":null,"hasSecret":true})
        );
        assert_eq!(operator["blockedByPolicy"], block);
        let reader = &read_tasks(&db, false, None, None).unwrap()[0];
        assert!(reader.get("webhook").is_none() && reader.get("blockedByPolicy").is_none());
    }

    #[test]
    fn a_policy_that_cannot_be_read_blocks_webhook_tasks() {
        let path = std::path::PathBuf::from("policy.json");
        assert_eq!(policy_block(Ok(None)), None);
        let allowed = json!({"organization": "Example Corp", "limits": {"webhookTasks": true}});
        assert_eq!(policy_block(Ok(Some((path.clone(), allowed)))), None);
        assert_eq!(policy_block(Ok(Some((path.clone(), json!({}))))), None);
        let denied = json!({"organization": "Example Corp", "limits": {"webhookTasks": false}});
        assert_eq!(
            policy_block(Ok(Some((path, denied)))).as_deref(),
            Some("Example Corp's policy does not allow webhook tasks.")
        );
        let unreadable = policy_block(Err("invalid JSON".into())).expect("fails closed");
        assert!(unreadable.contains("could not be read"), "{unreadable}");
    }
}
