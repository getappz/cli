//! Node's `issue/linkedThreads.ts`: the threads an issue is linked to.
use super::{Result, open};
use rusqlite::OptionalExtension;
use serde_json::{Value, json};
use std::path::Path;

/// Tracker, host, scope and key, compared as `threadIssueKeyOf` does.
fn identity(key: &Value) -> Option<[String; 4]> {
    let field = |name: &str| {
        key[name]
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    Some([
        field("tracker")?.to_owned(),
        field("host")?.to_lowercase(),
        field("scope")?.to_lowercase(),
        field("key")?.to_owned(),
    ])
}

/// `issues.linkedThreads`: most recently active first, side chats left out.
pub(crate) fn linked_threads(dir: &Path, input: &Value) -> Result<Value> {
    let wanted = identity(input).ok_or("Invalid issue key")?;
    let db = open(dir)?;
    // The CASE stops SQLite hoisting the side-chat check out of the link loop.
    let mut statement = db.prepare(
        "SELECT t.thread_id,t.project_id,t.title,t.archived_at,
           (json_extract(t.payload_json,'$.settledAt') IS NOT NULL
             OR json_extract(t.payload_json,'$.settledOverride') IS 'settled'),
           link.value
         FROM orchestration_v2_projection_threads AS t
         JOIN json_each(t.payload_json,'$.issues') AS link
         WHERE t.deleted_at IS NULL
           AND CASE WHEN json_extract(link.value,'$.key')=?1
             THEN json_extract(t.payload_json,'$.lineage.sideChat') IS NOT 1
             ELSE 0
           END
         ORDER BY t.updated_at DESC,t.thread_id ASC",
    )?;
    let rows = statement.query_map([&wanted[3]], |row| {
        Ok((
            json!({"id":row.get::<_, String>(0)?,"projectId":row.get::<_, String>(1)?,
                "title":row.get::<_, String>(2)?,"archivedAt":row.get::<_, Option<String>>(3)?,
                "settled":row.get::<_, bool>(4)?}),
            row.get::<_, String>(5)?,
        ))
    })?;
    let mut threads = Vec::new();
    for row in rows {
        let (thread, link) = row?;
        if identity(&serde_json::from_str(&link)?).as_ref() == Some(&wanted) {
            threads.push(thread);
        }
    }
    Ok(json!({ "threads": threads }))
}

/// `list_thread_issues`: the issues linked to a thread, the caller's own unless one is named.
pub(crate) fn thread_issues(
    dir: &Path,
    caller: Option<&str>,
    args: &Value,
) -> std::result::Result<Value, (&'static str, String)> {
    let thread_id = args["threadId"].as_str().or(caller).ok_or_else(|| {
        (
            "IssueThreadRequiredError",
            "Pass threadId: this MCP client is not running inside a T3 thread.".to_owned(),
        )
    })?;
    let payload = || -> Result<Option<Value>> {
        let payload: Option<String> = open(dir)?
            .query_row(
                "SELECT payload_json FROM orchestration_v2_projection_threads
                 WHERE thread_id=?1 AND deleted_at IS NULL",
                [thread_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(payload.map(|raw| serde_json::from_str(&raw)).transpose()?)
    };
    let thread = payload()
        .map_err(|_| {
            (
                "IssueLinkFailedError",
                "Could not change the issue link.".to_owned(),
            )
        })?
        .ok_or_else(|| {
            (
                "IssueThreadNotFoundError",
                format!("Thread {thread_id} was not found."),
            )
        })?;
    let issues: Vec<Value> = thread["issues"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|link| {
            [
                "projectId",
                "tracker",
                "host",
                "scope",
                "key",
                "url",
                "source",
                "displayKey",
                "title",
            ]
            .into_iter()
            .map(|name| (name.to_owned(), link[name].clone()))
            .collect::<serde_json::Map<_, _>>()
            .into()
        })
        .collect();
    Ok(json!({ "issues": issues }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;

    #[test]
    fn lists_only_live_non_side_chat_threads_of_the_same_issue() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        crate::migrations::startup::standalone(&dir.join("statev2.sqlite"), |_| Ok(())).unwrap();
        let db = open(dir).unwrap();
        let link =
            |scope: &str| json!({"tracker":"github","host":"GitHub.com","scope":scope,"key":"7"});
        let insert = |id: &str, updated: &str, deleted: Option<&str>, payload: Value| {
            db.execute(
                "INSERT INTO orchestration_v2_projection_threads
                   (thread_id,project_id,title,default_provider,runtime_mode,interaction_mode,
                    created_at,updated_at,deleted_at,payload_json)
                 VALUES(?1,'project',?1,'codex','full-access','default',?2,?2,?3,?4)",
                params![id, updated, deleted, payload.to_string()],
            )
            .unwrap();
        };
        let at = "2026-01-01T00:00:00.000Z";
        let later = "2026-01-02T00:00:00.000Z";
        insert("older", at, None, json!({"issues":[link("O/R")]}));
        insert(
            "newer",
            later,
            None,
            json!({"issues":[link("o/r")],"settledOverride":"settled"}),
        );
        insert(
            "elsewhere",
            later,
            None,
            json!({"issues":[link("o/other")]}),
        );
        insert(
            "deleted",
            later,
            Some(later),
            json!({"issues":[link("o/r")]}),
        );
        insert(
            "side",
            later,
            None,
            json!({"issues":[link("o/r")],"lineage":{"sideChat":true}}),
        );

        let result = linked_threads(
            dir,
            &json!({"tracker":"github","host":"github.com","scope":"o/r","key":"7"}),
        )
        .unwrap();

        assert_eq!(
            result,
            json!({"threads":[
                {"id":"newer","projectId":"project","title":"newer","archivedAt":null,"settled":true},
                {"id":"older","projectId":"project","title":"older","archivedAt":null,"settled":false},
            ]})
        );
        assert!(linked_threads(dir, &json!({"key":"7"})).is_err());

        let own = thread_issues(dir, Some("older"), &json!({})).unwrap();
        assert_eq!(own["issues"][0]["scope"], "O/R");
        assert_eq!(
            thread_issues(dir, Some("older"), &json!({"threadId":"deleted"}))
                .unwrap_err()
                .0,
            "IssueThreadNotFoundError"
        );
        assert_eq!(
            thread_issues(dir, None, &json!({})).unwrap_err().0,
            "IssueThreadRequiredError"
        );
    }
}
