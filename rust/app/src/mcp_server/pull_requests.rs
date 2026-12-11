//! Schemas and dispatch for the pull request tools.
use crate::{provider_jobs::pull_request_links, serve::auth::McpPrincipal};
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
];

pub(super) fn serves(name: &str) -> bool {
    TOOLS.iter().any(|(tool, _)| *tool == name)
}

pub(super) fn schema(name: &str) -> Value {
    let text = json!({"type":"string","minLength":1});
    let states =
        json!({"type":"array","items":{"type":"string","enum":["open","closed","merged"]}});
    let mut props = json!({"environmentId":{"type":"string"},"threadId":{"type":"string","description":"Thread. Default: this thread."}});
    let mut required: Vec<&str> = Vec::new();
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
            "urls" => value
                .as_array()
                .is_some_and(|urls| !urls.is_empty() && urls.iter().all(filled)),
            "states" => value.as_array().is_some_and(|states| {
                states.iter().all(state) && (name != "unlink_pull_requests" || !states.is_empty())
            }),
            "cursor" => value.is_string(),
            "threadId" | "url" | "repository" | "host" => filled(value),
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
    let plan = crate::serve::scheduled_tasks::mcp::plan_caller(dir, &principal.session_id)?;
    pull_request_links::mcp_call(dir, tool, &args, principal, plan).map_err(refusal)
}
