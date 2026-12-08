//! `scheduledTasks.subscribe`: the automation list, as Node's `ScheduledTaskService.list` builds it.
//! Firing automations on their schedule is `runner`. Editing and webhook delivery are not ported yet;
//! the table comes from Node's migrations.

mod runner;
mod schedule;

pub(super) use runner::run;

use super::{Connection, Path, Value, json};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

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
    let tasks = read_tasks(&db, operate, webhook_policy_block().as_deref())?;
    let mut result = json!({ "tasks": tasks });
    if let Ok(zone) = iana_time_zone::get_timezone() {
        result["timeZone"] = zone.into();
    }
    Ok(result)
}

/// Why a managed policy stops webhook tasks, in Node's `managedPolicyDeniedMessage` words.
fn webhook_policy_block() -> Option<String> {
    let (_, document) = crate::policy_cli::installed_policy().ok()??;
    (document["limits"]["webhookTasks"] == false).then(|| {
        let organization = document["organization"].as_str().unwrap_or_default();
        format!("{organization}'s policy does not allow webhook tasks.")
    })
}

fn read_tasks(db: &Connection, operate: bool, policy_block: Option<&str>) -> Result<Vec<Value>> {
    // Not updated_at: toggles, runs and edits rewrite it, and clients render this order as-is.
    let mut query = db.prepare(
        "SELECT task_id,title,prompt,enabled,schedule_json,project_id,thread_id,thread_mode,
                workspace_strategy_json,model_selection_json,runtime_mode,interaction_mode,
                created_by,creation_source,created_at,updated_at,next_run_at,last_run_at,
                last_run_status,last_run_error,run_count,webhook_token,webhook_secret
         FROM scheduled_tasks ORDER BY created_at DESC, task_id ASC",
    )?;
    // A row whose JSON columns do not parse fails the list, as Node's decode does.
    let rows = query.query_map([], |row| {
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
        Ok((task, row.get::<_, Option<String>>(7)?, row.get::<_, Option<String>>(21)?, row.get::<_, Option<String>>(22)?.is_some()))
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
        insert(&db, "older", r#"{"type":"once","runAt":"2026-12-07T15:54:29.657Z"}"#, "2026-12-01T00:00:00.000Z", None);
        insert(&db, "newer", r#"{"type":"interval","everyMinutes":5}"#, "2026-12-02T00:00:00.000Z", None);
        let tasks = read_tasks(&db, true, None).unwrap();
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
        insert(&db, "scheduled-task:a b", r#"{"type":"webhook","signature":null}"#, "2026-12-01T00:00:00.000Z", Some("tok"));
        let block = "Example Corp's policy does not allow webhook tasks.";
        let operator = &read_tasks(&db, true, Some(block)).unwrap()[0];
        assert_eq!(
            operator["webhook"],
            json!({"path":"/api/hooks/scheduled-task%3Aa%20b/tok","url":null,"hasSecret":true})
        );
        assert_eq!(operator["blockedByPolicy"], block);
        let reader = &read_tasks(&db, false, None).unwrap()[0];
        assert!(reader.get("webhook").is_none() && reader.get("blockedByPolicy").is_none());
    }
}
