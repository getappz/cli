//! The `issues.*` RPCs on GitHub, mapped as Node's `GitHubIssueTracker` maps them, and their
//! dispatch to the other trackers' adapters.
use super::azure;
use super::details;
use super::forgejo;
use super::gitcafe;
use super::gitlab;
use super::standalone::Standalone;
use super::tanstack;
use super::{Binding, TRACKER, bindings_of, valid_number, valid_scope};
use crate::serve::pull_requests;
use serde_json::{Map, Value, json};
use std::path::Path;

/// One call to GitHub, so the requests each RPC makes can be checked without the network.
pub(super) enum Request {
    Query(&'static str, Value),
    Rest(&'static str, String, Option<Value>),
}

struct Project {
    title: String,
    bindings: Vec<Binding>,
}

/// The repository an RPC addresses and how this project may use it.
struct Served {
    project_id: String,
    title: String,
    host: String,
    scope: String,
    writable: bool,
}

fn operation(name: &str, detail: &str, reason: Option<&str>) -> Value {
    let mut error = json!({"_tag":"IssueOperationError","operation":name,"detail":detail});
    if let Some(reason) = reason {
        error["reason"] = reason.into();
    }
    error
}

fn unavailable(reason: &str) -> Value {
    json!({"_tag":"IssueUnavailableError","reason":reason,"tracker":TRACKER})
}

fn not_found(name: &str) -> Value {
    operation(
        name,
        "GitHub could not find the requested issue.",
        Some("not-found"),
    )
}

/// What a listing says about a repository or team it could not read.
pub(super) fn message(error: &Value) -> String {
    let tracker = error["tracker"].as_str();
    if (tracker.and_then(Standalone::of).is_some()
        || tracker == Some(gitlab::TRACKER)
        || tracker == Some(azure::TRACKER)
        || tracker == Some(forgejo::TRACKER)
        || tracker == Some(gitcafe::TRACKER)
        || tracker == Some(tanstack::TRACKER))
        && let Some(detail) = error["detail"].as_str()
    {
        return detail.to_owned();
    }
    match error["reason"].as_str() {
        Some("tool-missing") if error["_tag"] == "IssueUnavailableError" => {
            "GitHub CLI is not installed."
        }
        Some("unauthenticated") => "GitHub authentication is unavailable. Sign in and retry.",
        _ => error["detail"]
            .as_str()
            .unwrap_or("The GitHub issue request failed."),
    }
    .to_owned()
}

pub(super) fn capabilities() -> Value {
    json!({"create":true,"edit":true,"comment":true,"labels":true,"assignees":true,
        "reactions":true,"templates":true,"linkedPullRequests":true,"events":true,
        "search":true})
}

/// The GitHub helpers report as pull requests do; restate that as an issue error.
pub(super) fn translate(name: &str, error: &Value) -> Value {
    let detail = error["detail"].as_str().unwrap_or_default();
    if error["_tag"] == "PullRequestUnavailableError" {
        return unavailable(if error["reason"] == "cli-missing" {
            "tool-missing"
        } else {
            "unauthenticated"
        });
    }
    if detail.contains("HTTP 404") || detail.contains("Could not resolve to") {
        not_found(name)
    } else if detail.to_lowercase().contains("rate limit") {
        operation(
            name,
            "GitHub API rate limit exceeded.",
            Some("rate-limited"),
        )
    } else {
        operation(name, "The GitHub issue request failed.", None)
    }
}

/// Node's `requireProject`: a repository outside the project is read through it, never written.
fn serve_ref(tracker: &str, project: Option<Project>, input: &Value) -> Result<Served, Value> {
    let unsupported = || unavailable("tracker-unsupported");
    let project = project.ok_or_else(unsupported)?;
    if input["tracker"] != tracker {
        return Err(unsupported());
    }
    let host = input["host"].as_str().map(|h| h.trim().to_lowercase());
    let scope = input["scope"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_owned();
    let mut on_host = project
        .bindings
        .iter()
        .filter(|b| b.tracker == tracker && host.as_ref().is_none_or(|host| *host == b.host));
    let own = on_host
        .clone()
        .find(|b| b.scope.eq_ignore_ascii_case(&scope));
    let served = own.or_else(|| on_host.next()).ok_or_else(unsupported)?;
    Ok(Served {
        project_id: input["projectId"].as_str().unwrap_or_default().to_owned(),
        title: project.title,
        host: served.host.clone(),
        scope,
        writable: own.is_some(),
    })
}

fn load(dir: &Path, project_id: &str) -> Option<Project> {
    let db = crate::serve::shell::open(dir).ok()?;
    let title: String = db
        .query_row(
            "SELECT title FROM projection_projects WHERE project_id=?1 AND deleted_at IS NULL",
            [project_id],
            |row| row.get(0),
        )
        .ok()?;
    // A failed binding read must not serve the git host alone.
    Some(Project {
        title,
        bindings: bindings_of(&db, project_id).ok()?,
    })
}

/// The scope a standalone reference is served on, and the account to read it with. A project
/// bound to none still serves it with the first account.
fn serve_standalone(
    kind: Standalone,
    project: Option<Project>,
    input: &Value,
) -> Result<(Served, Option<String>), Value> {
    let unsupported = || unavailable("tracker-unsupported");
    let project = project.ok_or_else(unsupported)?;
    if input["host"]
        .as_str()
        .is_some_and(|host| host.trim().to_lowercase() != kind.host())
    {
        return Err(unsupported());
    }
    let scope = input["scope"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_owned();
    let mut teams = project
        .bindings
        .iter()
        .filter(|b| b.tracker == kind.tracker());
    let own = teams.clone().find(|b| b.scope.eq_ignore_ascii_case(&scope));
    let first = teams.next();
    let account = own.or(first).and_then(|b| b.account.clone());
    let served = Served {
        project_id: input["projectId"].as_str().unwrap_or_default().to_owned(),
        title: project.title,
        host: kind.host().to_owned(),
        scope,
        writable: own.is_some() || first.is_none(),
    };
    Ok((served, account))
}

fn read_only(name: &str) -> Value {
    operation(
        name,
        "This issue belongs to a repository outside the selected project and cannot be changed from here.",
        Some("read-only"),
    )
}

/// The checks Node's `IssueService` makes before a write reaches any tracker.
fn adapter_refusal(
    internal_notes: bool,
    name: &str,
    served: &Served,
    input: &Value,
) -> Option<Value> {
    if writes(&format!("issues.{name}")) && !served.writable {
        return Some(read_only(name));
    }
    let blank = input["body"].as_str().unwrap_or_default().trim().is_empty();
    let unchanged = ["title", "body", "labels", "assignees"]
        .iter()
        .all(|key| input[*key].is_null());
    let detail = match name {
        "comment" if blank => "A comment needs some text.",
        "comment" if input["audience"] == "internal" && !internal_notes => {
            "This tracker does not support internal notes."
        }
        "update" if unchanged => "Nothing to change.",
        _ => return None,
    };
    Some(operation(name, detail, None))
}

/// The project an answer was read through, as every detail names it.
fn addressed(tracker: &str, capabilities: Value, mut detail: Value, served: &Served) -> Value {
    for (key, value) in [
        ("tracker", tracker.into()),
        ("host", served.host.clone().into()),
        ("scope", served.scope.clone().into()),
        ("projectId", served.project_id.clone().into()),
        ("projectTitle", served.title.clone().into()),
        ("writable", served.writable.into()),
        ("capabilities", capabilities),
    ] {
        detail[key] = value;
    }
    detail
}

pub(crate) fn writes(tag: &str) -> bool {
    matches!(
        tag,
        "issues.create" | "issues.comment" | "issues.update" | "issues.setState" | "issues.react"
    )
}

/// One issue as one tracker account sees it; the host's credential is the server's own.
fn detail_key(
    dir: &Path,
    tracker: &str,
    account: Option<&str>,
    served: &Served,
    input: &Value,
) -> String {
    let issue = [
        tracker,
        &served.host,
        account.unwrap_or_default(),
        &served.scope,
        input["key"].as_str().unwrap_or_default(),
    ]
    .join(" ")
    .to_lowercase();
    format!("{} {issue}", dir.display())
}

/// A detail is shared between readers; any other operation that writes drops it, however it ends.
fn cached(
    name: &str,
    key: &str,
    input: &Value,
    run: impl FnOnce() -> Result<Value, Value>,
) -> Result<Value, Value> {
    if name == "detail" {
        let refresh = input["refresh"] == true;
        return details::read(key, refresh, std::time::Instant::now(), run);
    }
    let answer = run();
    if writes(&format!("issues.{name}")) {
        details::forget(key);
    }
    answer
}

pub(crate) fn handle(dir: &Path, tag: &str, payload: &Value) -> Result<Value, Value> {
    if tag == "issues.list" {
        return super::list::handle(dir, payload);
    }
    let name = tag.strip_prefix("issues.").unwrap_or(tag);
    if let Some(kind) = payload["tracker"].as_str().and_then(Standalone::of) {
        let project = load(dir, payload["projectId"].as_str().unwrap_or_default());
        let (served, account) = serve_standalone(kind, project, payload)?;
        let internal_notes = kind != Standalone::Linear;
        if let Some(refused) = adapter_refusal(internal_notes, name, &served, payload) {
            return Err(refused);
        }
        let key = detail_key(dir, kind.tracker(), account.as_deref(), &served, payload);
        let answer = cached(name, &key, payload, || {
            let api = kind.api(dir, account.as_deref());
            kind.run(name, &served.scope, payload, &*api)
                .map_err(|e| e.wire(kind.tracker(), name))
        })?;
        return Ok(if name == "detail" {
            addressed(kind.tracker(), kind.capabilities(), answer, &served)
        } else {
            answer
        });
    }
    let project_id = payload["projectId"].as_str().unwrap_or_default();
    let git_host = [
        gitlab::TRACKER,
        azure::TRACKER,
        forgejo::TRACKER,
        gitcafe::TRACKER,
        tanstack::TRACKER,
    ]
    .into_iter()
    .find(|tracker| payload["tracker"] == *tracker);
    if let Some(tracker) = git_host {
        let served = serve_ref(tracker, load(dir, project_id), payload)?;
        if let Some(refused) = adapter_refusal(false, name, &served, payload) {
            return Err(refused);
        }
        let key = detail_key(dir, tracker, None, &served, payload);
        let answer = cached(name, &key, payload, || {
            let cwd = super::workspace_root(dir, project_id);
            if tracker == azure::TRACKER {
                let api = azure::api(&cwd);
                azure::run(name, &served.host, &served.scope, payload, &api)
            } else if tracker == forgejo::TRACKER {
                let api = forgejo::api(&served.host, &served.scope, &cwd);
                forgejo::run(name, &served.scope, payload, &api)
            } else if tracker == gitcafe::TRACKER {
                let api = gitcafe::api(dir, &served.host);
                gitcafe::run(name, &served.host, &served.scope, payload, &api)
            } else if tracker == tanstack::TRACKER {
                let api = tanstack::api(dir, &served.host);
                tanstack::run(name, &served.scope, payload, &api)
            } else {
                let api = gitlab::api(&served.host, &cwd);
                gitlab::run(name, &served.scope, payload, &api)
            }
            .map_err(|e| e.wire(tracker, name))
        })?;
        return Ok(if name == "detail" {
            // GitLab's and Forgejo's capabilities are GitHub's.
            let capabilities = if tracker == azure::TRACKER {
                azure::capabilities()
            } else if tracker == gitcafe::TRACKER {
                gitcafe::capabilities()
            } else if tracker == tanstack::TRACKER {
                tanstack::capabilities()
            } else {
                capabilities()
            };
            addressed(tracker, capabilities, answer, &served)
        } else {
            answer
        });
    }
    let served = serve_ref(TRACKER, load(dir, project_id), payload)?;
    let key = detail_key(dir, TRACKER, None, &served, payload);
    let answer = cached(name, &key, payload, || {
        let token =
            pull_requests::github_token(dir, &served.host).map_err(|e| translate(name, &e))?;
        run(name, &served, payload, &|request| {
            match request {
                Request::Query(query, variables) => {
                    pull_requests::github_graphql(&served.host, &token, query, variables)
                }
                Request::Rest(method, path, body) => {
                    pull_requests::github_rest(method, &served.host, &token, &path, body)
                }
            }
            .map_err(|e| translate(name, &e))
        })
    })?;
    Ok(if name == "detail" {
        addressed(TRACKER, capabilities(), answer, &served)
    } else {
        answer
    })
}

type Call<'a> = dyn Fn(Request) -> Result<Value, Value> + 'a;

fn run(name: &str, served: &Served, input: &Value, send: &Call) -> Result<Value, Value> {
    let scope = served.scope.as_str();
    if !valid_scope(scope) {
        return Err(operation(
            name,
            "A repository was named that GitHub cannot address.",
            None,
        ));
    }
    if writes(&format!("issues.{name}")) && !served.writable {
        return Err(operation(
            name,
            "This issue belongs to a repository outside the selected project and cannot be changed from here.",
            Some("read-only"),
        ));
    }
    let (owner, repository) = scope.split_once('/').unwrap_or_default();
    let repo = json!({"owner":owner,"name":repository});
    let number = || {
        input["key"]
            .as_str()
            .and_then(valid_number)
            .ok_or_else(|| not_found(name))
    };
    let issue = || -> Result<Value, Value> {
        let mut variables = repo.clone();
        variables["number"] = number()?.into();
        Ok(variables)
    };
    let path = || Ok::<_, Value>(format!("/repos/{scope}/issues/{}", number()?));
    // REST issue endpoints also accept pull requests; resolve an issue before writing.
    let verified = || -> Result<Value, Value> {
        let found = send(Request::Query(NODE_ID, issue()?))?["repository"]["issue"].take();
        if found["id"].is_string() {
            Ok(found)
        } else {
            Err(not_found(name))
        }
    };
    let text = |key: &str| input[key].as_str().unwrap_or_default();
    match name {
        "detail" => {
            let data = send(Request::Query(DETAIL, issue()?))?;
            detail(served, &data).unwrap_or_else(|| Err(not_found(name)))
        }
        "comments" => {
            let mut variables = issue()?;
            variables["cursor"] = input["cursor"].clone();
            let data = send(Request::Query(COMMENTS, variables))?;
            let found = &data["repository"]["issue"]["comments"];
            if found.is_null() {
                return Err(not_found(name));
            }
            Ok(
                json!({"comments":comments(found, data["viewer"]["login"].as_str()),
                "nextCursor":previous_cursor(found)}),
            )
        }
        "create" => {
            let title = text("title").trim();
            if title.is_empty() {
                return Err(operation(name, "An issue needs a title.", None));
            }
            let created = send(Request::Rest(
                "POST",
                format!("/repos/{scope}/issues"),
                Some(json!({"title":title,"body":text("body"),
                    "labels":input["labels"],"assignees":input["assignees"]})),
            ))?;
            match (created["number"].as_u64(), created["html_url"].as_str()) {
                (Some(number), Some(url)) => Ok(json!({"key":number.to_string(),
                    "displayKey":format!("#{number}"),"url":url})),
                _ => Err(operation(
                    name,
                    "GitHub returned an unreadable create response.",
                    None,
                )),
            }
        }
        "comment" => {
            if text("body").trim().is_empty() {
                return Err(operation(name, "A comment needs some text.", None));
            }
            if input["audience"] == "internal" {
                return Err(operation(
                    name,
                    "This tracker does not support internal notes.",
                    None,
                ));
            }
            verified()?;
            send(Request::Rest(
                "POST",
                format!("{}/comments", path()?),
                Some(json!({"body":text("body")})),
            ))?;
            Ok(Value::Null)
        }
        "update" => update(name, input, send, &verified, &path),
        "react" => {
            let content = match text("content") {
                "thumbs-up" => "THUMBS_UP",
                "thumbs-down" => "THUMBS_DOWN",
                "laugh" => "LAUGH",
                "hooray" => "HOORAY",
                "confused" => "CONFUSED",
                "heart" => "HEART",
                "rocket" => "ROCKET",
                "eyes" => "EYES",
                _ => return Err(operation(name, "GitHub has no such reaction.", None)),
            };
            let subject = match trimmed(&input["subjectId"]) {
                None => verified()?["id"].take(),
                // Node ids are global: prove the comment belongs to this issue before writing.
                Some(comment) => {
                    let mut variables = issue()?;
                    variables["commentId"] = comment.into();
                    let found = send(Request::Query(COMMENT_SCOPE, variables))?;
                    let expected = &found["repository"]["issue"]["id"];
                    if !expected.is_string() || found["node"]["issue"]["id"] != *expected {
                        return Err(operation(
                            name,
                            "The comment does not belong to the selected issue.",
                            None,
                        ));
                    }
                    comment.into()
                }
            };
            let mutation = if input["reacted"] == false {
                REMOVE_REACTION
            } else {
                ADD_REACTION
            };
            let data = send(Request::Query(
                mutation,
                json!({"subjectId":subject,"content":content}),
            ))?;
            // A refused mutation answers 200 with a null result.
            if data["reaction"].is_null() {
                return Err(operation(name, "The GitHub issue request failed.", None));
            }
            Ok(Value::Null)
        }
        "templates" => {
            let data = send(Request::Query(super::templates::QUERY, repo.clone()))?;
            let found = &data["repository"];
            if found.is_null() {
                return Err(not_found(name));
            }
            super::templates::read(found).map_err(|detail| operation(name, detail, None))
        }
        "candidates" => {
            let data = send(Request::Query(CANDIDATES, repo.clone()))?;
            let found = &data["repository"];
            if found.is_null() {
                return Err(not_found(name));
            }
            Ok(json!({
                "labels":nodes(&found["labels"]).map(|label| json!({"name":label["name"],
                    "color":label["color"],"description":label["description"]})).collect::<Vec<_>>(),
                "assignees":nodes(&found["assignableUsers"]).filter_map(|user| {
                    let mut actor = actor(user);
                    actor["id"] = trimmed(&user["login"])?.into();
                    Some(actor)
                }).collect::<Vec<_>>(),
                "truncated":(["labels", "assignableUsers"]
                    .iter()
                    .any(|list| found[*list]["pageInfo"]["hasNextPage"] == true)),
            }))
        }
        "setState" => {
            let found = verified()?;
            let wanted = text("state");
            let state = states()
                .into_iter()
                .find(|state| state["name"] == wanted)
                .ok_or_else(|| {
                    operation(
                        name,
                        &format!("A GitHub issue has no \"{wanted}\" state."),
                        None,
                    )
                })?;
            let reason = state["closeReason"].as_str().map(|r| r.replace('-', "_"));
            // GitHub ignores `state_reason` unless the state changes, and would answer with success.
            if let Some(reason) = &reason
                && found["state"] == "CLOSED"
                && !found["stateReason"]
                    .as_str()
                    .is_some_and(|current| current.eq_ignore_ascii_case(reason))
            {
                return Err(operation(
                    name,
                    "GitHub cannot change why a closed issue was closed. Reopen it, then close it again.",
                    None,
                ));
            }
            let mut body = json!({"state":state["category"]});
            if let Some(reason) = reason {
                body["state_reason"] = reason.into();
            }
            send(Request::Rest("PATCH", path()?, Some(body)))?;
            Ok(Value::Null)
        }
        _ => Err(operation(
            name,
            "This server does not serve this issue operation.",
            None,
        )),
    }
}

fn update(
    name: &str,
    input: &Value,
    send: &Call,
    verified: &dyn Fn() -> Result<Value, Value>,
    path: &dyn Fn() -> Result<String, Value>,
) -> Result<Value, Value> {
    let mut body = Map::new();
    for key in ["title", "body", "labels", "assignees"] {
        if !input[key].is_null() {
            body.insert(key.into(), input[key].clone());
        }
    }
    if body.is_empty() {
        return Err(operation(name, "Nothing to change.", None));
    }
    verified()?;
    let applied = send(Request::Rest("PATCH", path()?, Some(body.into())))?;
    // As sets: GitHub applies a name asked for twice once.
    let names = |list: &Value, field: Option<&str>| -> std::collections::BTreeSet<String> {
        list.as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| field.map_or(item, |field| &item[field]).as_str())
            .map(|name| name.trim().to_lowercase())
            .collect()
    };
    // Without triage access GitHub drops labels and assignees and still answers with success.
    for (key, field) in [("labels", "name"), ("assignees", "login")] {
        if !input[key].is_null() && names(&input[key], None) != names(&applied[key], Some(field)) {
            return Err(operation(
                name,
                "GitHub did not apply the labels or assignees. Changing them needs triage access to the repository.",
                None,
            ));
        }
    }
    Ok(Value::Null)
}

pub(super) fn trimmed(value: &Value) -> Option<&str> {
    value.as_str().map(str::trim).filter(|s| !s.is_empty())
}

pub(super) fn nodes(connection: &Value) -> impl Iterator<Item = &Value> {
    connection["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|node| !node.is_null())
}

pub(super) fn actor(raw: &Value) -> Value {
    trimmed(&raw["login"]).map_or(Value::Null, |login| {
        json!({"login":login,"name":trimmed(&raw["name"]),"avatarUrl":trimmed(&raw["avatarUrl"])})
    })
}

fn states() -> Vec<Value> {
    vec![
        json!({"category":"open","name":"Open"}),
        json!({"category":"closed","name":"Completed","closeReason":"completed"}),
        json!({"category":"closed","name":"Not planned","closeReason":"not-planned"}),
        json!({"category":"closed","name":"Duplicate","closeReason":"duplicate"}),
    ]
}

pub(super) fn state(issue: &Value) -> Value {
    if issue["state"] != "CLOSED" {
        return states().swap_remove(0);
    }
    match issue["stateReason"].as_str() {
        Some("COMPLETED") => states().swap_remove(1),
        Some("NOT_PLANNED") => states().swap_remove(2),
        Some("DUPLICATE") => states().swap_remove(3),
        _ => json!({"category":"closed","name":"Closed"}),
    }
}

fn reactions(groups: &Value, viewer: Option<&str>) -> Vec<Value> {
    groups
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|group| {
            let content = match group["content"].as_str()? {
                "THUMBS_UP" => "thumbs-up",
                "THUMBS_DOWN" => "thumbs-down",
                "LAUGH" => "laugh",
                "HOORAY" => "hooray",
                "CONFUSED" => "confused",
                "HEART" => "heart",
                "ROCKET" => "rocket",
                "EYES" => "eyes",
                _ => return None,
            };
            let logins: Vec<&str> = nodes(&group["reactors"])
                .filter_map(|node| trimmed(&node["login"]))
                .collect();
            let count = group["reactors"]["totalCount"]
                .as_u64()
                .unwrap_or(0)
                .max(logins.len() as u64);
            let actors: Vec<&str> = logins
                .into_iter()
                .filter(|login| viewer.is_none_or(|viewer| !viewer.eq_ignore_ascii_case(login)))
                .collect();
            (count > 0).then(|| {
                json!({"content":content,"count":count,"actors":actors,
                    "viewerHasReacted":group["viewerHasReacted"] == true})
            })
        })
        .collect()
}

fn comments(connection: &Value, viewer: Option<&str>) -> Vec<Value> {
    nodes(connection)
        .filter_map(|comment| {
            Some(
                json!({"id":trimmed(&comment["id"])?,"author":actor(&comment["author"]),
                "body":comment["body"].as_str().unwrap_or_default(),
                "createdAt":comment["createdAt"],"url":trimmed(&comment["url"]),
                "reactions":reactions(&comment["reactionGroups"], viewer)}),
            )
        })
        .collect()
}

fn previous_cursor(connection: &Value) -> Value {
    if connection["pageInfo"]["hasPreviousPage"] == true {
        connection["pageInfo"]["startCursor"].clone()
    } else {
        Value::Null
    }
}

fn linked_pull_request(raw: &Value, closes: bool) -> Option<Value> {
    Some(json!({
        "repository":trimmed(&raw["repository"]["nameWithOwner"])?,
        "number":raw["number"].as_u64()?,
        "title":raw["title"],"url":raw["url"],
        "state":match raw["state"].as_str() {
            Some("MERGED") => "merged",
            Some("CLOSED") => "closed",
            _ => "open",
        },
        "isDraft":raw["isDraft"] == true,
        "closesIssue":closes,
    }))
}

fn event(raw: &Value) -> Option<Value> {
    let (kind, detail) = match raw["__typename"].as_str()? {
        "ClosedEvent" => ("closed", None),
        "ReopenedEvent" => ("reopened", None),
        "LabeledEvent" => ("labeled", trimmed(&raw["label"]["name"])),
        "UnlabeledEvent" => ("unlabeled", trimmed(&raw["label"]["name"])),
        "AssignedEvent" => ("assigned", trimmed(&raw["assignee"]["login"])),
        "UnassignedEvent" => ("unassigned", trimmed(&raw["assignee"]["login"])),
        "RenamedTitleEvent" => ("renamed", trimmed(&raw["currentTitle"])),
        "CrossReferencedEvent" => ("referenced", None),
        _ => return None,
    };
    let mut event = json!({"id":trimmed(&raw["id"])?,"kind":kind,"detail":detail,
        "actor":actor(&raw["actor"]),"createdAt":trimmed(&raw["createdAt"])?});
    let source = &raw["source"];
    if let (Some(repository), Some(number)) = (
        trimmed(&source["repository"]["nameWithOwner"]),
        source["number"].as_u64().filter(|n| *n > 0),
    ) {
        event["detail"] = format!("{repository}#{number}").into();
        if let Some(url) = trimmed(&source["url"]) {
            let kind = if source["__typename"] == "PullRequest" {
                "pull-request"
            } else {
                "issue"
            };
            event["reference"] =
                json!({"repository":repository,"number":number,"kind":kind,"url":url});
        }
    }
    Some(event)
}

/// `None` for a number that names no issue the viewer can see.
fn detail(served: &Served, data: &Value) -> Option<Result<Value, Value>> {
    let repository = &data["repository"];
    let issue = &repository["issue"];
    let number = issue["number"].as_u64()?;
    // Editing replaces labels and assignees, so a partial set must not reach a client.
    if ["labels", "assignees", "closedByPullRequestsReferences"]
        .iter()
        .any(|list| issue[*list]["pageInfo"]["hasNextPage"] == true)
    {
        return Some(Err(operation(
            "detail",
            "This server cannot read an issue with more than 100 labels, assignees or linked pull requests.",
            None,
        )));
    }
    let viewer = trimmed(&data["viewer"]["login"]);
    // Closing references lead; a cross-reference seen twice is filed under the stronger relation.
    let mut seen = std::collections::HashSet::new();
    let key = |link: &Value| {
        (
            link["repository"]
                .as_str()
                .unwrap_or_default()
                .to_lowercase(),
            link["number"].as_u64(),
        )
    };
    let mut links: Vec<Value> = nodes(&issue["closedByPullRequestsReferences"])
        .filter_map(|node| linked_pull_request(node, true))
        .filter(|link| seen.insert(key(link)))
        .collect();
    links.extend(
        nodes(&issue["timelineItems"])
            .filter(|item| item["source"]["__typename"] == "PullRequest")
            .filter_map(|item| linked_pull_request(&item["source"], false))
            .filter(|link| seen.insert(key(link))),
    );
    let triage = matches!(
        repository["viewerPermission"].as_str(),
        Some("ADMIN" | "MAINTAIN" | "WRITE" | "TRIAGE")
    );
    let can = if issue["state"] == "CLOSED" {
        &issue["viewerCanReopen"]
    } else {
        &issue["viewerCanClose"]
    };
    Some(Ok(json!({
        "tracker":TRACKER,"host":served.host,"scope":served.scope,
        "projectId":served.project_id,"projectTitle":served.title,"writable":served.writable,
        "capabilities":capabilities(),
        "key":number.to_string(),"displayKey":format!("#{number}"),
        "title":issue["title"],"url":issue["url"],"author":actor(&issue["author"]),
        "state":state(issue),
        "createdAt":issue["createdAt"],"updatedAt":issue["updatedAt"],
        "closedAt":trimmed(&issue["closedAt"]),
        "assignees":nodes(&issue["assignees"]).map(actor).filter(|a| !a.is_null()).collect::<Vec<_>>(),
        "labels":nodes(&issue["labels"]).filter_map(|label| {
            Some(json!({"name":trimmed(&label["name"])?,"color":trimmed(&label["color"])}))
        }).collect::<Vec<_>>(),
        "commentCount":issue["comments"]["totalCount"].as_u64().unwrap_or(0),
        "body":issue["body"].as_str().unwrap_or_default(),
        "viewer":viewer,
        "viewerPermissions":{"setState":can != &Value::Bool(false),"comment":true,
            "edit":issue["viewerCanUpdate"] != false,"labels":triage,"assignees":triage},
        "states":states(),
        "reactions":reactions(&issue["reactionGroups"], viewer),
        "comments":comments(&issue["comments"], viewer),
        "commentsCursor":previous_cursor(&issue["comments"]),
        "events":nodes(&issue["timelineItems"]).filter_map(event).collect::<Vec<_>>(),
        "linkedPullRequests":links,
    })))
}

const NODE_ID: &str = "query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) { issue(number: $number) { id state stateReason } }
}";

const CANDIDATES: &str = "query($owner: String!, $name: String!) {
  repository(owner: $owner, name: $name) {
    labels(first: 100) { pageInfo { hasNextPage } nodes { name color description } }
    assignableUsers(first: 100) { pageInfo { hasNextPage } nodes { login name avatarUrl } }
  }
}";

const COMMENT_SCOPE: &str =
    "query($owner: String!, $name: String!, $number: Int!, $commentId: ID!) {
  repository(owner: $owner, name: $name) { issue(number: $number) { id } }
  node(id: $commentId) { ... on IssueComment { issue { id } } }
}";

const ADD_REACTION: &str = "mutation($subjectId: ID!, $content: ReactionContent!) {
  reaction: addReaction(input: { subjectId: $subjectId, content: $content }) { clientMutationId }
}";

const REMOVE_REACTION: &str = "mutation($subjectId: ID!, $content: ReactionContent!) {
  reaction: removeReaction(input: { subjectId: $subjectId, content: $content }) { clientMutationId }
}";

macro_rules! comment_fields {
    () => {
        "pageInfo { hasPreviousPage startCursor }
         nodes { id author { login avatarUrl } body createdAt url
           reactionGroups { content viewerHasReacted reactors(first: 10) { totalCount
             nodes { ... on User { login } ... on Bot { login } ... on Organization { login } } } } }"
    };
}

const COMMENTS: &str = concat!(
    "query($owner: String!, $name: String!, $number: Int!, $cursor: String!) {
  viewer { login }
  repository(owner: $owner, name: $name) { issue(number: $number) {
    comments(last: 100, before: $cursor) { ",
    comment_fields!(),
    " } } } }"
);

const DETAIL: &str = concat!(
    "query($owner: String!, $name: String!, $number: Int!) {
  viewer { login }
  repository(owner: $owner, name: $name) {
    viewerPermission
    issue(number: $number) {
      number title url state stateReason createdAt updatedAt closedAt body
      viewerCanUpdate viewerCanClose viewerCanReopen
      author { login avatarUrl ... on User { name } }
      assignees(first: 100) { pageInfo { hasNextPage } nodes { login name avatarUrl } }
      labels(first: 100) { pageInfo { hasNextPage } nodes { name color } }
      reactionGroups { content viewerHasReacted reactors(first: 10) { totalCount
        nodes { ... on User { login } ... on Bot { login } ... on Organization { login } } } }
      comments(last: 100) { totalCount ",
    comment_fields!(),
    " }
      closedByPullRequestsReferences(first: 100, includeClosedPrs: true) {
        pageInfo { hasNextPage }
        nodes { number title url state isDraft repository { nameWithOwner } } }
      timelineItems(last: 100, itemTypes: [CLOSED_EVENT, REOPENED_EVENT, LABELED_EVENT,
          UNLABELED_EVENT, ASSIGNED_EVENT, UNASSIGNED_EVENT, RENAMED_TITLE_EVENT,
          CROSS_REFERENCED_EVENT]) {
        nodes { __typename
          ... on ClosedEvent { id createdAt actor { login avatarUrl } }
          ... on ReopenedEvent { id createdAt actor { login avatarUrl } }
          ... on LabeledEvent { id createdAt actor { login avatarUrl } label { name } }
          ... on UnlabeledEvent { id createdAt actor { login avatarUrl } label { name } }
          ... on AssignedEvent { id createdAt actor { login avatarUrl }
            assignee { ... on User { login } ... on Bot { login } } }
          ... on UnassignedEvent { id createdAt actor { login avatarUrl }
            assignee { ... on User { login } ... on Bot { login } } }
          ... on RenamedTitleEvent { id createdAt actor { login avatarUrl } currentTitle }
          ... on CrossReferencedEvent { id createdAt actor { login avatarUrl }
            source { __typename
              ... on PullRequest { number title url state isDraft repository { nameWithOwner } }
              ... on Issue { number url repository { nameWithOwner } } } }
        } }
    }
  }
}"
);

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn served(scope: &str) -> Served {
        let project = Project {
            title: "p".into(),
            bindings: vec![Binding {
                tracker: TRACKER,
                host: "github.com".into(),
                scope: "o/r".into(),
                account: None,
            }],
        };
        serve_ref(
            TRACKER,
            Some(project),
            &json!({"projectId":"project","tracker":"github","scope":scope}),
        )
        .unwrap()
    }

    /// The writes `run` sends, answering each as GitHub would for an open issue.
    fn sent(name: &str, input: Value) -> (Result<Value, Value>, Vec<(String, String, Value)>) {
        let writes = RefCell::new(Vec::new());
        let result = run(name, &served("o/r"), &input, &|request| {
            Ok(match request {
                Request::Query(..) => {
                    json!({"repository":{"issue":{"id":"I_1","state":"OPEN"}}})
                }
                Request::Rest(method, path, body) => {
                    writes
                        .borrow_mut()
                        .push((method.to_owned(), path, body.unwrap_or_default()));
                    json!({"number":9,"html_url":"https://github.com/o/r/issues/9","labels":[]})
                }
            })
        });
        (result, writes.into_inner())
    }

    #[test]
    fn writes_address_the_verified_issue() {
        let (_, writes) = sent("setState", json!({"key":"7","state":"Not planned"}));
        assert_eq!(
            writes,
            vec![(
                "PATCH".into(),
                "/repos/o/r/issues/7".into(),
                json!({"state":"closed","state_reason":"not_planned"})
            )]
        );
        let (_, writes) = sent("comment", json!({"key":"7","body":"hi"}));
        assert_eq!(writes[0].1, "/repos/o/r/issues/7/comments");
        let (created, _) = sent("create", json!({"title":"t","body":""}));
        assert_eq!(created.unwrap()["displayKey"], "#9");
        let (dropped, _) = sent("update", json!({"key":"7","labels":["bug"]}));
        assert_eq!(dropped.unwrap_err()["_tag"], "IssueOperationError");
        let (bad, writes) = sent("comment", json!({"key":"7/../../x","body":"hi"}));
        assert_eq!(bad.unwrap_err()["reason"], "not-found");
        assert!(writes.is_empty());
    }

    #[test]
    fn a_repository_outside_the_project_is_read_only() {
        let elsewhere = served("x/y");
        assert!(!elsewhere.writable);
        let refused = run(
            "comment",
            &elsewhere,
            &json!({"key":"7","body":"hi"}),
            &|_| panic!("a refused write must not reach GitHub"),
        );
        assert_eq!(refused.unwrap_err()["reason"], "read-only");
    }

    #[test]
    fn a_reaction_to_another_issues_comment_is_not_sent() {
        let input = json!({"key":"7","subjectId":"C_1","content":"heart","reacted":true});
        let refused = run("react", &served("o/r"), &input, &|request| {
            let Request::Query(query, _) = request else {
                panic!("reactions go through GraphQL")
            };
            assert_eq!(query, COMMENT_SCOPE);
            Ok(json!({"repository":{"issue":{"id":"I_1"}},"node":{"issue":{"id":"I_2"}}}))
        });
        assert!(refused.is_err());
    }

    #[test]
    fn detail_maps_states_reactions_and_links_once() {
        let pull = json!({"__typename":"PullRequest","number":2,"title":"Fix","url":"u",
            "state":"MERGED","isDraft":false,"repository":{"nameWithOwner":"o/r"}});
        let data = json!({"viewer":{"login":"me"},"repository":{"viewerPermission":"READ","issue":{
            "number":7,"title":"Broken","url":"u","state":"CLOSED","stateReason":"NOT_PLANNED",
            "createdAt":"c","updatedAt":"u","viewerCanReopen":false,
            "reactionGroups":[{"content":"HEART","viewerHasReacted":true,
                "reactors":{"totalCount":2,"nodes":[{"login":"Me"},{"login":"you"}]}}],
            "closedByPullRequestsReferences":{"nodes":[pull.clone()]},
            "timelineItems":{"nodes":[{"__typename":"CrossReferencedEvent","id":"e",
                "createdAt":"c","source":pull}]},
        }}});
        let detail = detail(&served("o/r"), &data).unwrap().unwrap();
        assert_eq!(detail["state"]["name"], "Not planned");
        assert_eq!(detail["viewerPermissions"]["setState"], false);
        assert_eq!(detail["viewerPermissions"]["labels"], false);
        assert_eq!(detail["reactions"][0]["actors"], json!(["you"]));
        assert_eq!(detail["linkedPullRequests"].as_array().unwrap().len(), 1);
        assert_eq!(detail["linkedPullRequests"][0]["closesIssue"], true);
        assert_eq!(detail["events"][0]["detail"], "o/r#2");
    }
}
