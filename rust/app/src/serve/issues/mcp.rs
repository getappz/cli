//! Node's `mcp/toolkits/issues` tools that read or write an issue. They answer through the same
//! `issues.*` operations the clients call; linking stays in `provider_jobs/issue_links.rs`.
use super::{Binding, bindings_of, resolve};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Map, Value, json};
use std::path::Path;

pub(crate) const TOOLS: &[(&str, &str)] = &[
    (
        "list_issues",
        "List issues in a project's tracker, newest updated first. Pass the returned nextCursors as cursors for the next page.",
    ),
    (
        "read_issue",
        "Read an issue: body, state, labels, assignees, recent comments and linked pull requests. Pass its url, or its key.",
    ),
    ("create_issue", "File an issue in a project's tracker."),
    (
        "comment_on_issue",
        "Post a comment on an issue. On a Jira Service Management issue it is an internal note the customer never sees unless audience is public. Never resend a refused internal note as public.",
    ),
    (
        "set_issue_state",
        "Move an issue to one of its states. read_issue lists them under states.",
    ),
];

pub(crate) fn serves(tool: &str) -> bool {
    TOOLS.iter().any(|(name, _)| *name == tool)
}

pub(crate) fn reads(tool: &str) -> bool {
    matches!(tool, "list_issues" | "read_issue")
}

pub(crate) fn schema(tool: &str) -> Value {
    let described = |description: &str| json!({"type":"string","description":description});
    let project = described("Defaults to this thread's project.");
    let target = || {
        json!({"url":described("The issue's web URL. Preferred when you have it."),
            "key":described("The issue's key in the project's tracker, such as its number."),
            "projectId":described("Project whose tracker holds key. Defaults to this thread's project.")})
    };
    let mut required = Vec::new();
    let props = match tool {
        "list_issues" => json!({
            "projectId":project,
            "state":{"type":"string","enum":["open","closed","all"],"description":"Defaults to open."},
            "query":{"type":"string","maxLength":200,"description":"Free text the tracker matches itself."},
            "limit":{"type":"integer","minimum":1,"maximum":100},
            "cursors":{"type":"object","additionalProperties":{"type":"string"}},
        }),
        "create_issue" => {
            required.push("title");
            let names = |max: u64| json!({"type":"array","maxItems":max,"items":{"type":"string"}});
            json!({
                "projectId":project,
                "scope":described("A bound team or repository, such as OPS. Defaults to the project's first."),
                "title":{"type":"string","maxLength":1024},
                "body":{"type":"string","maxLength":65_536},
                "labels":names(50),
                "assignees":names(25),
            })
        }
        "comment_on_issue" => {
            required.push("body");
            let mut props = target();
            props["body"] = json!({"type":"string","minLength":1,"maxLength":65_536});
            props["audience"] = json!({"type":"string","enum":["internal","public"],
                "description":"Defaults to internal. public replies to the customer; set it only when the user asked to reply to them."});
            props
        }
        "set_issue_state" => {
            required.push("state");
            let mut props = target();
            props["state"] = described("A state name from read_issue's states.");
            props
        }
        _ => target(),
    };
    json!({"type":"object","properties":props,"required":required,"additionalProperties":false})
}

/// One `issues.*` operation; the error is its wire error.
type Send<'a> = dyn Fn(&str, &Value) -> Result<Value, Value> + 'a;

fn refusal(code: &str, message: impl Into<String>) -> Value {
    json!({"code":code,"message":message.into()})
}

/// The message Node's tagged error would carry.
fn wire(error: Value) -> Value {
    let tag = error["_tag"].as_str().unwrap_or("IssueOperationError");
    let message = if tag == "IssueUnavailableError" {
        match error["reason"].as_str() {
            Some("tool-missing") => {
                "The tool this tracker is read through is not installed or set up."
            }
            Some("unauthenticated") => "This tracker has no working credentials.",
            _ => "Issues cannot be browsed for this project yet.",
        }
        .to_owned()
    } else {
        format!(
            "Issue operation {} failed: {}",
            error["operation"].as_str().unwrap_or("request"),
            error["detail"].as_str().unwrap_or("The request failed.")
        )
    };
    refusal(tag, message)
}

/// The tool's schema, held here because the server does not check it.
fn valid(tool: &str, args: &Map<String, Value>) -> bool {
    let text = |value: &Value, max: usize| {
        value
            .as_str()
            .is_some_and(|v| !v.trim().is_empty() && v.chars().count() <= max)
    };
    let names = |value: &Value, max: usize| {
        value
            .as_array()
            .is_some_and(|all| all.len() <= max && all.iter().all(|v| text(v, usize::MAX)))
    };
    let known = schema(tool);
    let complete = known["required"]
        .as_array()
        .into_iter()
        .flatten()
        .all(|key| key.as_str().is_some_and(|key| args.contains_key(key)));
    complete
        && args.iter().all(|(key, value)| {
            !known["properties"][key].is_null()
                && match key.as_str() {
                    "limit" => value.as_u64().is_some_and(|n| (1..=100).contains(&n)),
                    "cursors" => value
                        .as_object()
                        .is_some_and(|all| all.values().all(Value::is_string)),
                    "labels" => names(value, 50),
                    "assignees" => names(value, 25),
                    "state" if tool == "list_issues" => {
                        matches!(value.as_str(), Some("open" | "closed" | "all"))
                    }
                    "audience" => matches!(value.as_str(), Some("internal" | "public")),
                    "query" => text(value, 200),
                    "title" => text(value, 1024),
                    "body" => value.as_str().is_some_and(|v| {
                        v.chars().count() <= 65_536 && (tool != "comment_on_issue" || !v.is_empty())
                    }),
                    _ => text(value, usize::MAX),
                }
        })
}

fn thread_project(db: &Connection, thread: &str) -> Option<String> {
    db.query_row(
        "SELECT project_id FROM orchestration_v2_projection_threads WHERE thread_id=?1",
        [thread],
        |row| row.get(0),
    )
    .optional()
    .ok()
    .flatten()
}

/// Node's `projectScope`: the named repository of the project, else its first.
fn project_scope(db: &Connection, project: &str, named: Option<&str>) -> Result<Binding, Value> {
    let bindings = bindings_of(db, project).map_err(|_| {
        refusal(
            "IssueOperationError",
            "Could not read this environment's projects.",
        )
    })?;
    if bindings.is_empty() {
        return Err(refusal(
            "IssueProjectNotFoundError",
            format!("Project {project} was not found or has no issue tracker."),
        ));
    }
    let Some(named) = named else {
        return Ok(bindings[0].clone());
    };
    bindings
        .iter()
        .find(|b| b.scope.eq_ignore_ascii_case(named.trim()))
        .cloned()
        .ok_or_else(|| {
            let tracked: Vec<&str> = bindings.iter().map(|b| b.scope.as_str()).collect();
            wire(json!({"operation":"scope","detail":format!(
                "This project does not track {}. Use one of: {}.",
                named.trim(),
                tracked.join(", ")
            )}))
        })
}

fn logins(actors: &Value) -> Vec<Value> {
    let actors = actors.as_array().into_iter().flatten();
    actors.map(|actor| actor["login"].clone()).collect()
}

fn pick(value: &Value, keys: &[&str]) -> Map<String, Value> {
    keys.iter()
        .map(|key| ((*key).to_owned(), value[*key].clone()))
        .collect()
}

fn entry(issue: &Value) -> Value {
    let mut entry = pick(
        issue,
        &[
            "projectId",
            "tracker",
            "host",
            "scope",
            "key",
            "url",
            "displayKey",
            "title",
            "state",
            "updatedAt",
            "commentCount",
        ],
    );
    let labels = issue["labels"].as_array().into_iter().flatten();
    entry.insert("author".into(), issue["author"]["login"].clone());
    entry.insert("assignees".into(), logins(&issue["assignees"]).into());
    entry.insert(
        "labels".into(),
        labels.map(|l| l["name"].clone()).collect::<Vec<_>>().into(),
    );
    entry.into()
}

fn read(mut answer: Value, detail: &Value) -> Value {
    let each = |list: &str| detail[list].as_array().into_iter().flatten();
    if answer["url"].is_null() {
        answer["url"] = detail["url"].clone();
    }
    for key in [
        "displayKey",
        "title",
        "state",
        "writable",
        "capabilities",
        "states",
        "createdAt",
        "updatedAt",
        "closedAt",
        "body",
    ] {
        answer[key] = detail[key].clone();
    }
    answer["author"] = detail["author"]["login"].clone();
    answer["assignees"] = logins(&detail["assignees"]).into();
    answer["labels"] = each("labels")
        .map(|l| l["name"].clone())
        .collect::<Vec<_>>()
        .into();
    answer["comments"] = each("comments")
        .map(|comment| {
            let mut out = pick(comment, &["id", "body", "createdAt"]);
            out.insert("author".into(), comment["author"]["login"].clone());
            Value::from(out)
        })
        .collect::<Vec<_>>()
        .into();
    answer["commentsTruncated"] = (!detail["commentsCursor"].is_null()).into();
    answer["linkedPullRequests"] = each("linkedPullRequests")
        .map(|pr| Value::from(pick(pr, &["url", "title", "state", "closesIssue"])))
        .collect::<Vec<_>>()
        .into();
    answer
}

/// `caller` is the calling thread, whose project a tool defaults to.
pub(crate) fn call(
    dir: &Path,
    caller: Option<&str>,
    tool: &str,
    args: &Value,
    send: &Send,
) -> Result<Value, Value> {
    // Clients that fill every optional field send `null`.
    let args: Map<String, Value> = args
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, value)| !value.is_null())
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    if !serves(tool) || !valid(tool, &args) {
        return Err(refusal(
            "invalid_params",
            format!("Invalid arguments for {tool}"),
        ));
    }
    let args = Value::Object(args);
    let db = crate::serve::shell::open(dir).map_err(|_| {
        refusal(
            "IssueOperationError",
            "Could not read this environment's projects.",
        )
    })?;
    let project = args["projectId"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| thread_project(&db, caller?));
    let required = || {
        project.clone().ok_or_else(|| {
            refusal(
                "IssueProjectRequiredError",
                "Pass projectId: this MCP client is not running inside a T3 thread.",
            )
        })
    };
    let reference = |project: &str, tracker: &str, host: &str, scope: &str| json!({"projectId":project,"tracker":tracker,"host":host,"scope":scope});
    if matches!(tool, "list_issues" | "create_issue") {
        let project = required()?;
        let binding = project_scope(&db, &project, args["scope"].as_str())?;
        if tool == "create_issue" {
            let mut answer = reference(&project, binding.tracker, &binding.host, &binding.scope);
            let mut input = answer.clone();
            input["title"] = args["title"].as_str().unwrap_or_default().trim().into();
            input["body"] = args["body"].as_str().unwrap_or_default().into();
            for key in ["labels", "assignees"] {
                input[key] = args.get(key).cloned().unwrap_or_else(|| json!([]));
            }
            let created = send("issues.create", &input).map_err(wire)?;
            for key in ["key", "url", "displayKey"] {
                answer[key] = created[key].clone();
            }
            return Ok(answer);
        }
        let mut input = json!({"projectId":project,
            "state":args["state"].as_str().unwrap_or("open")});
        for key in ["query", "limit", "cursors"] {
            if let Some(value) = args.get(key) {
                input[key] = value.clone();
            }
        }
        let found = send("issues.list", &input).map_err(wire)?;
        let each = |list: &str| found[list].as_array().into_iter().flatten();
        return Ok(json!({
            "issues":each("entries").map(entry).collect::<Vec<_>>(),
            "nextCursors":found["nextCursors"],
            "errors":each("errors")
                .map(|e| json!({"projectId":e["projectId"],"message":e["message"]}))
                .collect::<Vec<_>>(),
        }));
    }
    // A key is read through a project; a URL names its own repository.
    let preferred = if args["url"].is_null() && !args["key"].is_null() {
        required()?
    } else {
        project.clone().unwrap_or_default()
    };
    let target =
        resolve(dir, &db, &args, &preferred).map_err(|(code, message)| refusal(code, message))?;
    let mut answer = reference(
        &target.project_id,
        target.tracker,
        &target.host,
        &target.scope,
    );
    answer["key"] = target.key.clone().into();
    let mut input = answer.clone();
    if let Some(url) = &target.url {
        answer["url"] = url.as_str().into();
    }
    match tool {
        "read_issue" => {
            let detail = send("issues.detail", &input).map_err(wire)?;
            Ok(read(answer, &detail))
        }
        "comment_on_issue" => {
            input["body"] = args["body"].clone();
            if let Some(audience) = args.get("audience") {
                input["audience"] = audience.clone();
            }
            send("issues.comment", &input).map_err(wire)?;
            Ok(answer)
        }
        _ => {
            input["state"] = args["state"].clone();
            send("issues.setState", &input).map_err(wire)?;
            Ok(answer)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn environment() -> tempfile::TempDir {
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
        let db = rusqlite::Connection::open(dir.join("statev2.sqlite")).unwrap();
        let at = "2026-01-01T00:00:00.000Z";
        db.execute(
            "INSERT INTO projection_projects
               (project_id,title,workspace_root,scripts_json,created_at,updated_at)
             VALUES('project','p',?1,'[]',?2,?2)",
            rusqlite::params![repo.to_str().unwrap(), at],
        )
        .unwrap();
        db.execute(
            "INSERT INTO orchestration_v2_projection_threads
               (thread_id,project_id,title,default_provider,runtime_mode,interaction_mode,
                created_at,updated_at,payload_json)
             VALUES('thread','project','t','codex','full-access','default',?1,?1,'{}')",
            [at],
        )
        .unwrap();
        tmp
    }

    /// Runs one tool from the thread, answering each operation with `answer`.
    fn run(
        dir: &Path,
        tool: &str,
        args: Value,
        answer: Value,
    ) -> (Result<Value, Value>, Vec<(String, Value)>) {
        let sent = RefCell::new(Vec::new());
        let result = call(dir, Some("thread"), tool, &args, &|tag, payload| {
            sent.borrow_mut().push((tag.to_owned(), payload.clone()));
            Ok(answer.clone())
        });
        (result, sent.into_inner())
    }

    fn reference(extra: Value) -> Value {
        let mut value = json!({"projectId":"project","tracker":"github","host":"github.com",
            "scope":"o/r"});
        value
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        value
    }

    #[test]
    fn list_reads_open_issues_of_the_callers_project() {
        let tmp = environment();
        let entry = json!({"projectId":"project","tracker":"github","host":"github.com",
            "scope":"o/r","key":"7","url":"u","displayKey":"#7","title":"T",
            "state":{"category":"open","name":"Open"},"author":{"login":"a"},
            "assignees":[{"login":"b"}],"labels":[{"name":"bug","color":"f00"}],
            "updatedAt":"2026-01-02","commentCount":3,"createdAt":"2026-01-01"});
        let (result, sent) = run(
            tmp.path(),
            "list_issues",
            json!({"query":null}),
            json!({"entries":[entry],"nextCursors":{"k":"c"},
                "errors":[{"projectId":"project","projectTitle":"p","message":"m"}]}),
        );
        assert_eq!(
            sent,
            [(
                "issues.list".to_owned(),
                json!({"projectId":"project","state":"open"})
            )]
        );
        let result = result.unwrap();
        assert_eq!(
            result["issues"][0],
            json!({"projectId":"project","tracker":"github","host":"github.com","scope":"o/r",
                "key":"7","url":"u","displayKey":"#7","title":"T",
                "state":{"category":"open","name":"Open"},"author":"a","assignees":["b"],
                "labels":["bug"],"updatedAt":"2026-01-02","commentCount":3})
        );
        assert_eq!(result["nextCursors"], json!({"k":"c"}));
        assert_eq!(
            result["errors"],
            json!([{"projectId":"project","message":"m"}])
        );
    }

    #[test]
    fn read_names_the_issue_and_says_when_comments_are_cut() {
        let tmp = environment();
        let (result, sent) = run(
            tmp.path(),
            "read_issue",
            json!({"key":"7"}),
            json!({"url":"https://github.com/o/r/issues/7","displayKey":"#7","title":"T",
                "writable":true,"author":null,"assignees":[],"labels":[],"commentsCursor":"c",
                "comments":[{"id":"C1","author":{"login":"a"},"body":"hi","createdAt":"d",
                    "reactions":[]}],
                "linkedPullRequests":[{"url":"p","title":"P","state":"open","closesIssue":true,
                    "number":1}]}),
        );
        assert_eq!(
            sent,
            [("issues.detail".to_owned(), reference(json!({"key":"7"})))]
        );
        let result = result.unwrap();
        assert_eq!(result["url"], "https://github.com/o/r/issues/7");
        assert_eq!(result["commentsTruncated"], true);
        assert_eq!(
            result["comments"],
            json!([{"id":"C1","author":"a","body":"hi","createdAt":"d"}])
        );
        assert_eq!(
            result["linkedPullRequests"],
            json!([{"url":"p","title":"P","state":"open","closesIssue":true}])
        );
    }

    #[test]
    fn create_files_into_the_projects_repository() {
        let tmp = environment();
        let (result, sent) = run(
            tmp.path(),
            "create_issue",
            json!({"title":" T ","scope":"O/R"}),
            json!({"key":"8","displayKey":"#8","url":"u"}),
        );
        assert_eq!(
            sent,
            [(
                "issues.create".to_owned(),
                reference(json!({"title":"T","body":"","labels":[],"assignees":[]}))
            )]
        );
        assert_eq!(
            result.unwrap(),
            reference(json!({"key":"8","displayKey":"#8","url":"u"}))
        );
        let (refused, sent) = run(
            tmp.path(),
            "create_issue",
            json!({"title":"T","scope":"o/other"}),
            json!({}),
        );
        assert!(sent.is_empty());
        assert_eq!(
            refused.unwrap_err(),
            json!({"code":"IssueOperationError","message":
                "Issue operation scope failed: This project does not track o/other. Use one of: o/r."})
        );
    }

    #[test]
    fn comment_and_state_change_the_named_issue() {
        let tmp = environment();
        let (result, sent) = run(
            tmp.path(),
            "comment_on_issue",
            json!({"key":"7","body":"hi"}),
            Value::Null,
        );
        assert_eq!(
            sent,
            [(
                "issues.comment".to_owned(),
                reference(json!({"key":"7","body":"hi"}))
            )]
        );
        assert_eq!(result.unwrap(), reference(json!({"key":"7"})));
        let url = "https://github.com/o/r/issues/7";
        let (result, sent) = run(
            tmp.path(),
            "set_issue_state",
            json!({"url":url,"state":"Completed"}),
            Value::Null,
        );
        assert_eq!(
            sent,
            [(
                "issues.setState".to_owned(),
                reference(json!({"key":"7","state":"Completed"}))
            )]
        );
        assert_eq!(result.unwrap(), reference(json!({"key":"7","url":url})));
    }

    #[test]
    fn refusals_carry_nodes_code_and_nothing_is_sent_for_bad_arguments() {
        let tmp = environment();
        for (tool, args) in [
            ("list_issues", json!({"limit":101})),
            ("list_issues", json!({"state":"merged"})),
            ("create_issue", json!({"title":"  "})),
            ("comment_on_issue", json!({"key":"7","body":""})),
            (
                "comment_on_issue",
                json!({"key":"7","body":"x","audience":"all"}),
            ),
            ("set_issue_state", json!({"key":"7"})),
        ] {
            let (refused, sent) = run(tmp.path(), tool, args, Value::Null);
            assert_eq!(refused.unwrap_err()["code"], "invalid_params", "{tool}");
            assert!(sent.is_empty());
        }
        let code = |caller, args| {
            call(tmp.path(), caller, "read_issue", &args, &|_, _| {
                Err(json!({"_tag":"IssueUnavailableError","reason":"unauthenticated"}))
            })
            .unwrap_err()
        };
        assert_eq!(
            code(None, json!({"key":"7"}))["code"],
            "IssueProjectRequiredError"
        );
        assert_eq!(
            code(Some("thread"), json!({}))["code"],
            "IssueTargetIncompleteError"
        );
        assert_eq!(
            code(Some("thread"), json!({"key":"7"})),
            json!({"code":"IssueUnavailableError",
                "message":"This tracker has no working credentials."})
        );
    }
}
