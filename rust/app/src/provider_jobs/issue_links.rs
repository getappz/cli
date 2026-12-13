//! A thread's issue links: `thread.issue.link`/`unlink` as Node's decider applies them, the MCP
//! link tools, and Node's `issue/linkedThreads.ts`.
use super::{
    McpPrincipal, Result, browser_request_key, control, id, open, organize, publish_projection,
    request_receipt, valid_browser_id,
};
use crate::serve::issues::{self, Metadata, Refusal, Target};
use chrono::{SecondsFormat, Utc};
use rusqlite::{OptionalExtension, TransactionBehavior};
use serde_json::{Value, json};
use std::path::Path;

pub(super) const COMMANDS: [&str; 2] = ["thread.issue.link", "thread.issue.unlink"];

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

/// Linking a linked issue, and unlinking an unlinked one, changes nothing.
fn apply(thread: &mut Value, input: &Value, at: &str) {
    let wanted = identity(input);
    let mut links = thread["issues"].as_array().cloned().unwrap_or_default();
    let existing = links.iter().position(|link| identity(link) == wanted);
    match existing {
        Some(index) if input["type"] == COMMANDS[1] => {
            links.remove(index);
        }
        None if input["type"] == COMMANDS[0] => {
            let text = |key: &str| input[key].as_str().unwrap_or_default().trim().to_owned();
            links.push(json!({
                "tracker":text("tracker"),"host":text("host").to_lowercase(),
                "scope":text("scope"),"key":text("key"),"projectId":text("projectId"),
                "url":text("url"),"displayKey":text("displayKey"),"title":text("title"),
                "source":text("source"),"linkedAt":at,
            }));
        }
        _ => return,
    }
    thread["issues"] = links.into();
    thread["updatedAt"] = at.into();
}

pub(super) fn dispatch(dir: &Path, input: &Value, authorized: impl Fn() -> bool) -> Result<Value> {
    let invalid = || "Invalid issue link command";
    let text = |key: &str| {
        input[key]
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    let command_id = text("commandId")
        .filter(|id| valid_browser_id(id))
        .ok_or_else(invalid)?;
    let thread_id = text("threadId")
        .filter(|id| valid_browser_id(id))
        .ok_or_else(invalid)?;
    identity(input).ok_or_else(invalid)?;
    if input["type"] == COMMANDS[0]
        && (["projectId", "url", "displayKey", "title"]
            .iter()
            .any(|key| text(key).is_none())
            || !matches!(text("source"), Some("manual" | "agent")))
    {
        return Err(invalid().into());
    }
    let mut db = open(dir)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !authorized() {
        return Err("Missing orchestration permission".into());
    }
    let key = browser_request_key(false, command_id)?;
    if let Some(result) = request_receipt(&tx, &key, input)? {
        return Ok(result);
    }
    let mut thread = organize::read_thread(&tx, thread_id)?;
    let at = chrono::DateTime::<Utc>::from(std::time::SystemTime::now())
        .to_rfc3339_opts(SecondsFormat::Millis, true);
    apply(&mut thread, input, &at);
    let updated = thread["updatedAt"].as_str().unwrap_or(&at).to_owned();
    organize::save_thread(&tx, thread_id, "thread.issue-synced", &thread, &updated)?;
    let result = control::commit(tx, thread_id, &key, input)?;
    publish_projection(thread_id);
    Ok(result)
}

/// `link_issue` and `unlink_issue`. `read` asks the tracker for the issue a new link names.
pub(crate) fn mcp_call(
    dir: &Path,
    tool: &str,
    args: &Value,
    principal: &McpPrincipal,
    plan_caller: bool,
    read: impl Fn(&Path, &Target) -> std::result::Result<Metadata, Refusal>,
) -> std::result::Result<Value, Refusal> {
    let failed = || {
        (
            "IssueLinkFailedError",
            "Could not change the issue link.".to_owned(),
        )
    };
    let caller = principal.thread_id.as_deref();
    let requested = args["threadId"].as_str();
    let db = open(dir).map_err(|_| failed())?;
    if let Some(target) = requested.filter(|target| caller != Some(*target)) {
        organize::check_target_limits(&db, principal, plan_caller, target)?;
    }
    let thread_id = requested.or(caller).ok_or_else(|| {
        (
            "IssueThreadRequiredError",
            "Pass threadId: this MCP client is not running inside a T3 thread.".to_owned(),
        )
    })?;
    let thread: Option<String> = db
        .query_row(
            "SELECT payload_json FROM orchestration_v2_projection_threads
             WHERE thread_id=?1 AND deleted_at IS NULL",
            [thread_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| failed())?;
    let thread: Value = thread
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .ok_or_else(|| {
            (
                "IssueThreadNotFoundError",
                format!("Thread {thread_id} was not found."),
            )
        })?;
    let project = args["projectId"]
        .as_str()
        .or_else(|| thread["projectId"].as_str())
        .unwrap_or_default();
    let target = issues::resolve(dir, &db, args, project)?;
    let identity_json = json!({"projectId":target.project_id,"tracker":target.tracker,
        "host":target.host,"scope":target.scope,"key":target.key});
    let wanted = identity(&identity_json);
    let existing = thread["issues"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|link| identity(link) == wanted);
    let answer = |url: Option<&str>, flag: &str, value: bool| {
        let mut answer = identity_json.clone();
        if let Some(url) = url {
            answer["url"] = url.into();
        }
        answer[flag] = value.into();
        answer
    };
    let command = |kind: &str| {
        let mut command = identity_json.clone();
        command["type"] = kind.into();
        command["commandId"] = format!("server:thread-issue:{thread_id}:{}", id()).into();
        command["threadId"] = thread_id.into();
        command
    };
    if tool == "unlink_issue" {
        let Some(existing) = existing else {
            return Ok(answer(target.url.as_deref(), "wasLinked", false));
        };
        dispatch(dir, &command(COMMANDS[1]), || true).map_err(|_| failed())?;
        return Ok(answer(existing["url"].as_str(), "wasLinked", true));
    }
    let issue = read(dir, &target)?;
    let url = target.url.clone().unwrap_or(issue.url);
    if existing.is_some() {
        return Ok(answer(Some(&url), "alreadyLinked", true));
    }
    let mut link = command(COMMANDS[0]);
    link["url"] = url.clone().into();
    link["displayKey"] = issue.display_key.into();
    link["title"] = issue.title.into();
    link["source"] = "agent".into();
    dispatch(dir, &link, || true).map_err(|_| failed())?;
    Ok(answer(Some(&url), "alreadyLinked", false))
}

/// Links a workflow agent's thread to the issue its step names: by web address within a project,
/// or as a trigger or listing gave it.
pub(super) fn link_for_workflow(
    dir: &Path,
    thread_id: &str,
    issue: &Value,
) -> std::result::Result<Value, Refusal> {
    let failed = || {
        (
            "IssueLinkFailedError",
            "Could not change the issue link.".to_owned(),
        )
    };
    let db = open(dir).map_err(|_| failed())?;
    let target = match (issue["url"].as_str(), issue["project"].as_str()) {
        (Some(url), Some(project)) => {
            let project_id = if Path::new(project).is_absolute() {
                db.query_row(
                    "SELECT project_id FROM projection_projects WHERE workspace_root=?1
                     AND deleted_at IS NULL",
                    [project],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .map_err(|_| failed())?
                .ok_or_else(|| {
                    (
                        "IssueProjectNotFoundError",
                        format!("No project is registered at {project}"),
                    )
                })?
            } else {
                project.to_owned()
            };
            issues::resolve(dir, &db, &json!({"url": url}), &project_id)?
        }
        _ => issues::target_of(&db, issue)?,
    };
    let read = issues::read_metadata(dir, &target)?;
    let link = json!({"type":COMMANDS[0],"projectId":target.project_id,"tracker":target.tracker,
        "host":target.host,"scope":target.scope,"key":target.key,
        "commandId":format!("server:thread-issue:{thread_id}:{}", id()),"threadId":thread_id,
        "url":target.url.unwrap_or(read.url),"displayKey":read.display_key,"title":read.title,
        "source":"agent"});
    dispatch(dir, &link, || true).map_err(|_| failed())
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
    fn link_and_unlink_tools_change_the_thread_once() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let repo = dir.join("repo");
        std::fs::create_dir(&repo).unwrap();
        for args in [
            &["init", "-q"][..],
            &["remote", "add", "origin", "git@github.com:O/R.git"],
        ] {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .status()
                .unwrap();
            assert!(status.success());
        }
        crate::migrations::startup::standalone(&dir.join("statev2.sqlite"), |_| Ok(())).unwrap();
        let _workers = crate::provider_jobs::worker::prepare(dir, None).unwrap();
        let db = open(dir).unwrap();
        let at = "2026-01-01T00:00:00.000Z";
        db.execute(
            "INSERT INTO projection_projects
               (project_id,title,workspace_root,scripts_json,created_at,updated_at)
             VALUES('project','p',?1,'[]',?2,?2)",
            params![repo.to_str().unwrap(), at],
        )
        .unwrap();
        db.execute(
            "INSERT INTO orchestration_v2_projection_threads
               (thread_id,project_id,title,default_provider,runtime_mode,interaction_mode,
                created_at,updated_at,payload_json)
             VALUES('thread','project','t','codex','full-access','default',?1,?1,?2)",
            params![
                at,
                json!({"id":"thread","projectId":"project","title":"t","updatedAt":at}).to_string()
            ],
        )
        .unwrap();
        let principal = McpPrincipal {
            peer_link: false,
            schedule_write: false,
            plan_only: false,
            link_expires_at: None,
            session_id: "session".into(),
            thread_id: Some("thread".into()),
            scopes: vec!["orchestration:operate".into()],
            runtime_mode_ceiling: "full-access".into(),
        };
        let call = |tool: &str, args: Value| {
            mcp_call(dir, tool, &args, &principal, false, |_, target| {
                Ok(Metadata {
                    display_key: format!("#{}", target.key),
                    title: "Broken".into(),
                    url: "https://github.com/o/r/issues/7".into(),
                })
            })
            .unwrap()
        };

        assert_eq!(
            call("link_issue", json!({"key":"7"}))["alreadyLinked"],
            false
        );
        let again = call(
            "link_issue",
            json!({"url":"https://github.com/O/R/issues/7"}),
        );
        assert_eq!(again["alreadyLinked"], true);
        let listed = thread_issues(dir, Some("thread"), &json!({})).unwrap();
        assert_eq!(listed["issues"].as_array().unwrap().len(), 1);
        assert_eq!(listed["issues"][0]["title"], "Broken");
        assert_eq!(listed["issues"][0]["source"], "agent");

        assert_eq!(call("unlink_issue", json!({"key":"7"}))["wasLinked"], true);
        assert_eq!(call("unlink_issue", json!({"key":"7"}))["wasLinked"], false);
        let listed = thread_issues(dir, Some("thread"), &json!({})).unwrap();
        assert_eq!(listed["issues"], json!([]));
    }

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
