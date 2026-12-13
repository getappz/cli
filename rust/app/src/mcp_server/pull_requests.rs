//! Schemas and dispatch for the pull request tools.
use crate::{
    provider_jobs::pull_request_links,
    serve::{
        auth::McpPrincipal, pull_request_ci, pull_request_create, pull_request_list,
        pull_request_merge, pull_request_read, pull_request_respond, pull_request_review,
        pull_request_review_guide,
        pull_request_update,
    },
};
use serde_json::{Value, json};
use std::path::Path;

pub(super) const TOOLS: &[(&str, &str)] = &[
    (
        "link_pull_request",
        "Link a PR to this thread. T3 shows its status and settles the thread on merge. For several PRs, use `link_pull_requests`.",
    ),
    (
        "link_pull_requests",
        "Link several PRs to a thread. Use it instead of one `link_pull_request` per PR. URLs that are not PRs come back in `invalidUrls`.",
    ),
    (
        "unlink_pull_request",
        "Remove a PR link from this thread. Succeeds with `wasLinked=false` when it was not linked.",
    ),
    (
        "unlink_pull_requests",
        "Unlink a thread's PRs whose last known state is in `states`. Use it instead of one `unlink_pull_request` per PR. PRs with no known state stay linked.",
    ),
    (
        "list_thread_pull_requests",
        "List a thread's PRs, with last known state and stack order (bottom to top). Not an end-of-work check.",
    ),
    (
        "watch_pull_request",
        "Watch an open PR for this thread, linking it if needed. T3 wakes you on failed checks, passed required checks, new comments or reviews, conflicts, and once on merge or close unless you did it via CLI. Handle old comments first; only new ones wake you. After this call, end your turn. The watch stays on: do not call this again on a wake. A wake is not a merge decision. Check readiness yourself.",
    ),
    (
        "unwatch_pull_request",
        "Stop watching a PR for this thread. It stays linked.",
    ),
    (
        "ci_logs",
        "Read the tail of a PR's failing check logs, or one named check's.",
    ),
    (
        "ci_rerun",
        "Re-run a PR's failing checks, or one named check.",
    ),
    (
        "pull_request_read",
        "Read a PR's state and check counts. `include` adds detail.",
    ),
    (
        "pull_request_review",
        "Submit a review: approve, request changes, or comment, with optional line comments. Approving needs expectedHeadSha (headSha in pull_request_read). Refuses if the head moved from it.",
    ),
    (
        "pull_request_merge",
        "Merge a PR. Refuses if the head moved from expectedHeadSha (headSha in pull_request_read).",
    ),
    (
        "pull_request_update",
        "Edit a PR's title, body, labels, or reviewers, close or reopen it, or set ready (false: back to draft).",
    ),
    (
        "pull_request_respond",
        "Reply to, resolve, or reopen a review thread. Without reviewThreadId, comment on the PR.",
    ),
    (
        "pull_request_list",
        "List PRs in this thread's repository, recently updated first.",
    ),
    (
        "write_pull_request_guides",
        "Write review guides for up to 20 PRs (the tour in the PR Guide tab). Returns once runs start. Each run takes minutes in a temporary checkout. A run for the same head is joined. Read with `read_pull_request_guide`. Fails while guides are off.",
    ),
    (
        "read_pull_request_guide",
        "Read a PR's stored review guide and run state. `guide` is null when none exists. Never starts a run.",
    ),
    (
        "pull_request_create",
        "Push this thread's branch, or `head` when you work in another worktree, then open its PR and link it, or return its open PR.",
    ),
];

/// Whether the tool changes nothing, so read access is enough.
pub(super) fn reads(name: &str) -> bool {
    matches!(
        name,
        "list_thread_pull_requests" | "ci_logs" | "pull_request_list" | "pull_request_read"
            | "read_pull_request_guide"
    )
}

pub(super) fn serves(name: &str) -> bool {
    TOOLS.iter().any(|(tool, _)| *tool == name)
}

pub(super) fn schema(name: &str) -> Value {
    let text = json!({"type":"string","minLength":1});
    let states =
        json!({"type":"array","items":{"type":"string","enum":["open","closed","merged"]}});
    let mut props = json!({"environmentId":{"type":"string"},"threadId":{"type":"string","description":"Thread. Default: this thread."}});
    let mut required: Vec<&str> = Vec::new();
    if name == "pull_request_list" {
        return json!({"type":"object","properties":{"environmentId":{"type":"string"},
            "state":{"type":"string","enum":["all","open","closed","merged"],"description":"Default: open."},
            "involvement":{"type":"string","enum":["all","reviewing","authored"]},
            "query":{"type":"string","minLength":1,"maxLength":200},
            "limit":{"type":"integer","minimum":1,"maximum":100},
            "cursor":text},"required":required});
    }
    if name == "pull_request_create" {
        return json!({"type":"object","properties":{"environmentId":{"type":"string"},
            "head":text,"title":text,"body":{"type":"string"},"base":text,"draft":{"type":"boolean"},
            "private":{"type":"boolean","description":"Visible to writers only; the branch never reaches origin. Fails on a host without private PRs."},
            "labels":{"type":"array","items":text,"minItems":1,"maxItems":25}},
            "required":["title","body"]});
    }
    if name == "pull_request_read" {
        return json!({"type":"object","properties":{"environmentId":{"type":"string"},
            "number":{"type":"integer","exclusiveMinimum":0,"description":"Default: the branch's PR."},
            "repository":text,
            "include":{"type":"array","items":{"type":"string","enum":["body","checks","threads","comments","diff"]},
                "description":"threads: unresolved review threads."},
            "includeResolved":{"type":"boolean"},"cursor":text},"required":required});
    }
    if name == "read_pull_request_guide" || name == "write_pull_request_guides" {
        let number = json!({"type":"integer","exclusiveMinimum":0,"description":"With `repository`, when no `url`."});
        let target = json!({"url":text,
            "repository":{"type":"string","minLength":1,"description":"With `number`, when no `url`."},
            "number":number,
            "host":{"type":"string","minLength":1,"description":"Default: this project's host."}});
        let mut properties = json!({"environmentId":{"type":"string"}});
        if name == "read_pull_request_guide" {
            for (key, value) in target.as_object().into_iter().flatten() {
                properties[key] = value.clone();
            }
        } else {
            properties["pullRequests"] = json!({"type":"array","minItems":1,"maxItems":20,
                "items":{"type":"object","properties":target}});
            required.push("pullRequests");
        }
        return json!({"type":"object","properties":properties,"required":required});
    }
    if name == "pull_request_respond" {
        return json!({"type":"object","properties":{"environmentId":{"type":"string"},
            "number":{"type":"integer","exclusiveMinimum":0,"description":"Default: the branch's PR."},
            "repository":text,"reviewThreadId":text,"body":text,
            "resolved":{"type":"boolean"}},"required":required});
    }
    if name == "pull_request_review" {
        let line = json!({"type":"integer","exclusiveMinimum":0});
        let comment = json!({"type":"object","properties":{"path":text,"line":line,
            "startLine":line,"side":{"type":"string","enum":["new","old"],
                "description":"Default new. old: line numbers in the base, for removed lines."},
            "body":text},"required":["path","line","body"]});
        return json!({"type":"object","properties":{"environmentId":{"type":"string"},
            "number":{"type":"integer","exclusiveMinimum":0,"description":"Default: the branch's PR."},
            "repository":text,
            "verdict":{"type":"string","enum":["comment","approve","request-changes"]},
            "expectedHeadSha":text,"body":{"type":"string"},
            "comments":{"type":"array","items":comment,"maxItems":50}},"required":["verdict"]});
    }
    if name == "pull_request_merge" {
        return json!({"type":"object","properties":{"environmentId":{"type":"string"},
            "number":{"type":"integer","exclusiveMinimum":0,"description":"Default: the branch's PR."},
            "repository":text,"expectedHeadSha":text,
            "method":{"type":"string","enum":["merge","squash","rebase","fast-forward"]},
            "auto":{"type":"boolean","description":"Merge when required checks pass, including later pushes."},
            "stack":{"type":"boolean","description":"Merge this PR and every open stack layer below it at once."}},
            "required":["expectedHeadSha"]});
    }
    if name == "pull_request_update" {
        let names = json!({"type":"array","items":text,"minItems":1,"maxItems":25});
        let mut reviewers = names.clone();
        reviewers["description"] = "Logins, or org/team for a team.".into();
        return json!({"type":"object","properties":{"environmentId":{"type":"string"},
            "number":{"type":"integer","exclusiveMinimum":0,"description":"Default: the branch's PR."},
            "repository":text,"title":text,"body":{"type":"string"},"ready":{"type":"boolean"},
            "state":{"type":"string","enum":["open","closed"]},"addLabels":names,
            "removeLabels":names,"requestReviewers":reviewers},"required":required});
    }
    if name.starts_with("ci_") {
        let mut props = json!({"environmentId":{"type":"string"},
            "number":{"type":"integer","exclusiveMinimum":0,"description":"Default: the branch's PR."},
            "repository":text,"check":text});
        if name == "ci_logs" {
            props["tailLines"] =
                json!({"type":"integer","minimum":1,"maximum":2000,"description":"Default: 200."});
        }
        return json!({"type":"object","properties":props,"required":required});
    }
    match name {
        "link_pull_requests" => {
            props["urls"] = json!({"type":"array","items":text,"minItems":1});
            required.push("urls");
        }
        "unlink_pull_requests" => {
            props["states"] = states;
            props["states"]["minItems"] = 1.into();
            required.push("states");
        }
        "list_thread_pull_requests" => {
            props["states"] = states;
            props["cursor"] = json!({"type":"string"});
        }
        _ => {
            props["url"] = text.clone();
            props["repository"] = json!({"type":"string","minLength":1,"description":"With `number`, when no `url`."});
            props["number"] = json!({"type":"integer","exclusiveMinimum":0,"description":"With `repository`, when no `url`."});
            props["host"] = json!({"type":"string","minLength":1,"description":"Default: this project's host."});
            if name == "watch_pull_request" {
                props["until"] = json!({"type":"string","enum":["checks","merged"],
                    "description":"How long this thread stays working. Omit to keep the current value; a new watch starts at \"checks\". \"checks\": until checks finish, for a PR you hand to the user. \"merged\": until it merges, closes or is unwatched, when you act on it yourself, such as merging after approval."});
            }
        }
    }
    json!({"type":"object","properties":props,"required":required})
}

/// Refuses what the schema does, so the handler reads only well-formed arguments.
fn valid(name: &str, args: &Value) -> bool {
    let schema = schema(name);
    let Some(args) = args.as_object() else {
        return false;
    };
    let filled = |value: &Value| value.as_str().is_some_and(|text| !text.trim().is_empty());
    let state = |value: &Value| matches!(value.as_str(), Some("open" | "closed" | "merged"));
    schema["required"]
        .as_array()
        .into_iter()
        .flatten()
        .all(|key| args.contains_key(key.as_str().unwrap_or_default()))
        && args.iter().all(|(key, value)| match key.as_str() {
            "number" => value.as_u64().is_some_and(|n| (1..(1 << 53)).contains(&n)),
            "pullRequests" => value.as_array().is_some_and(|targets| {
                (1..=20).contains(&targets.len())
                    && targets.iter().all(|target| {
                        target.as_object().is_some_and(|target| {
                            target.iter().all(|(key, value)| match key.as_str() {
                                "number" => value.is_null() || value.as_u64().is_some_and(|n| n > 0),
                                "url" | "repository" | "host" => value.is_null() || filled(value),
                                _ => true,
                            })
                        })
                    })
            }),
            "urls" => value
                .as_array()
                .is_some_and(|urls| !urls.is_empty() && urls.iter().all(filled)),
            "states" => value.as_array().is_some_and(|states| {
                states.iter().all(state) && (name != "unlink_pull_requests" || !states.is_empty())
            }),
            "tailLines" => value.as_u64().is_some_and(|n| (1..=2000).contains(&n)),
            "cursor" if name != "pull_request_list" => value.is_string(),
            "include" => value.as_array().is_some_and(|sections| {
                sections.iter().all(|section| {
                    matches!(
                        section.as_str(),
                        Some("body" | "checks" | "threads" | "comments" | "diff")
                    )
                })
            }),
            "includeResolved" | "resolved" | "ready" | "auto" | "stack" | "draft" | "private" => {
                value.is_boolean()
            }
            "head" | "base" => filled(value),
            "body" if matches!(name, "pull_request_update" | "pull_request_review" | "pull_request_create") => {
                value.is_string()
            }
            "verdict" => matches!(
                value.as_str(),
                Some("comment" | "approve" | "request-changes")
            ),
            "method" => matches!(
                value.as_str(),
                Some("merge" | "squash" | "rebase" | "fast-forward")
            ),
            "expectedHeadSha" => filled(value),
            "until" => matches!(value.as_str(), Some("checks" | "merged")),
            "comments" => value.as_array().is_some_and(|comments| {
                let line = |value: &Value| value.as_u64().is_some_and(|n| n > 0);
                comments.len() <= 50
                    && comments.iter().all(|comment| {
                        filled(&comment["path"])
                            && filled(&comment["body"])
                            && line(&comment["line"])
                            && (comment["startLine"].is_null() || line(&comment["startLine"]))
                            && matches!(comment["side"].as_str(), None | Some("new" | "old"))
                    })
            }),
            "reviewThreadId" | "body" | "title" => filled(value),
            "labels" | "addLabels" | "removeLabels" | "requestReviewers" => value
                .as_array()
                .is_some_and(|names| (1..=25).contains(&names.len()) && names.iter().all(filled)),
            "state" if name == "pull_request_update" => {
                matches!(value.as_str(), Some("open" | "closed"))
            }
            "state" => matches!(value.as_str(), Some("all" | "open" | "closed" | "merged")),
            "involvement" => matches!(value.as_str(), Some("all" | "reviewing" | "authored")),
            "query" => {
                filled(value)
                    && value
                        .as_str()
                        .is_some_and(|q| q.trim().chars().count() <= 200)
            }
            "limit" => value.as_u64().is_some_and(|n| (1..=100).contains(&n)),
            "threadId" | "url" | "repository" | "host" | "check" | "cursor" => filled(value),
            _ => true,
        })
}

/// Errors are `{"code","message"}` as text.
pub(super) fn call(
    dir: &Path,
    principal: &McpPrincipal,
    tool: &str,
    args: &Value,
) -> Result<Value, String> {
    let refusal =
        |(code, message): (&str, String)| json!({"code":code,"message":message}).to_string();
    // Clients that fill every optional field send `null`.
    let args = match args {
        Value::Object(args) => Value::Object(
            args.iter()
                .filter(|(_, value)| !value.is_null())
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        ),
        Value::Null => json!({}),
        other => other.clone(),
    };
    if !valid(tool, &args) {
        return Err(refusal((
            "invalid_params",
            format!("Invalid arguments for {tool}"),
        )));
    }
    if tool.ends_with("_guide") || tool.ends_with("_guides") {
        let failed = |message| refusal(("invalid_request", message));
        return pull_request_review_guide::mcp_call(dir, principal, tool, &args).map_err(failed);
    }
    if tool == "pull_request_create" {
        let failed = |message| refusal(("invalid_request", message));
        return pull_request_create::call(dir, &args, principal).map_err(failed);
    }
    if tool == "pull_request_list" {
        let failed = |message| refusal(("invalid_request", message));
        let (host, repository) =
            pull_request_links::thread_repository(dir, principal).map_err(failed)?;
        return pull_request_list::call(dir, &args, &host, &repository).map_err(failed);
    }
    if tool == "pull_request_read" {
        let failed = |message| refusal(("invalid_request", message));
        let cursor = args["cursor"]
            .as_str()
            .map(pull_request_read::Cursor::decode)
            .transpose()
            .map_err(failed)?;
        let target = pull_request_links::locate(dir, &args, principal).map_err(failed)?;
        return pull_request_read::call(dir, &args, cursor, &target).map_err(failed);
    }
    if tool == "pull_request_respond" {
        let failed = |message| refusal(("invalid_request", message));
        if let Some(why) = pull_request_respond::nothing_to_do(&args) {
            return Err(failed(why.to_owned()));
        }
        let target = pull_request_links::locate(dir, &args, principal).map_err(failed)?;
        return pull_request_respond::call(dir, &args, &target).map_err(failed);
    }
    if tool == "pull_request_review" {
        let failed = |message| refusal(("invalid_request", message));
        if args["verdict"] == "approve" && args["expectedHeadSha"].is_null() {
            return Err(failed("Approving needs expectedHeadSha: the headSha pull_request_read reported for the commits you reviewed.".to_owned()));
        }
        let target = pull_request_links::locate(dir, &args, principal).map_err(failed)?;
        return pull_request_review::call(dir, &args, &target).map_err(failed);
    }
    if tool == "pull_request_merge" {
        let failed = |message| refusal(("invalid_request", message));
        if args["stack"] == true {
            return Err(failed(
                "This server cannot merge a stack yet. Merge it without stack.".to_owned(),
            ));
        }
        let target = pull_request_links::locate(dir, &args, principal).map_err(failed)?;
        return pull_request_merge::call(dir, &args, &target).map_err(failed);
    }
    if tool == "pull_request_update" {
        let failed = |message| refusal(("invalid_request", message));
        if let Some(why) = pull_request_update::nothing_to_do(&args) {
            return Err(failed(why.to_owned()));
        }
        let target = pull_request_links::locate(dir, &args, principal).map_err(failed)?;
        return pull_request_update::call(dir, &args, &target).map_err(failed);
    }
    if tool.starts_with("ci_") {
        let failed = |message| refusal(("invalid_request", message));
        let target = pull_request_links::locate(dir, &args, principal).map_err(failed)?;
        return pull_request_ci::call(dir, tool, &args, &target).map_err(failed);
    }
    let plan = crate::serve::scheduled_tasks::mcp::plan_caller(dir, &principal.session_id)?;
    pull_request_links::mcp_call(dir, tool, &args, principal, plan).map_err(refusal)
}
