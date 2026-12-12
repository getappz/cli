//! The GitHub stack a pull request belongs to.

use super::{github_rest, github_token, require_project, split_repo};
use serde_json::{Value, json};
use std::path::Path;

/// The first stack of GitHub's list, in the client's shape, or null when there is none.
fn first_stack(stacks: &Value) -> Value {
    let stack = &stacks[0];
    let Some(number) = stack["number"].as_u64() else {
        return Value::Null;
    };
    let trimmed = |value: &Value| {
        value
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    let id = match &stack["id"] {
        Value::Null => trimmed(&stack["node_id"]).unwrap_or_else(|| number.to_string()),
        Value::String(id) => id.clone(),
        id => id.to_string(),
    };
    let layers: Vec<Value> = stack["pull_requests"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|pull_request| {
            let state = if trimmed(&pull_request["merged_at"]).is_some() {
                "merged"
            } else {
                match pull_request["state"].as_str().map(str::trim) {
                    Some(state) if state.eq_ignore_ascii_case("merged") => "merged",
                    Some(state) if state.eq_ignore_ascii_case("closed") => "closed",
                    _ => "open",
                }
            };
            let mut layer = json!({
                "number": pull_request["number"],
                "headBranch": pull_request["head"]["ref"],
                "state": state,
            });
            for (field, value) in [
                ("title", &pull_request["title"]),
                ("isDraft", &pull_request["draft"]),
                ("headSha", &pull_request["head"]["sha"]),
            ] {
                if !value.is_null() {
                    layer[field] = value.clone();
                }
            }
            layer
        })
        .collect();
    json!({
        "id": id,
        "number": number,
        "url": trimmed(&stack["html_url"]).map_or_else(|| stack["url"].clone(), Value::from),
        "base": if stack["base"].is_string() { &stack["base"] } else { &stack["base"]["ref"] },
        "layers": layers,
    })
}

pub(super) fn stack(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let project = require_project(dir, payload)?;
    let number = payload["number"].as_u64().unwrap_or(0);
    let token = github_token(dir, &project.host)?;
    let (owner, name) = split_repo(&project.repository)?;
    let read = |path: String| match github_rest("GET", &project.host, &token, &path, None) {
        // A host without stacks answers 404; any other failure stays one, so a client retries.
        Err(error)
            if error["detail"]
                .as_str()
                .is_some_and(|detail| detail.starts_with("GitHub HTTP 404")) =>
        {
            Ok(Value::Null)
        }
        answer => answer,
    };
    let listed = first_stack(&read(format!(
        "/repos/{owner}/{name}/stacks?pull_request={number}"
    ))?);
    let Some(stack) = listed["number"].as_u64() else {
        return Ok(Value::Null);
    };
    // The list omits layer details; the stack itself carries them.
    let full = read(format!("/repos/{owner}/{name}/stacks/{stack}"))?;
    Ok(if full.is_null() {
        Value::Null
    } else {
        first_stack(&json!([full]))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_a_github_stack() {
        let mapped = first_stack(&json!([{
            "id": 7,
            "number": 3,
            "url": "https://api.github.com/repos/o/r/stacks/3",
            "html_url": " https://github.com/o/r/stacks/3 ",
            "base": {"ref": "main"},
            "pull_requests": [
                {"number": 1, "state": "closed", "merged_at": "2026-01-01T00:00:00Z", "head": {"ref": "a", "sha": "abc"}},
                {"number": 2, "state": "open", "draft": true, "title": "Two", "head": {"ref": "b"}},
            ],
        }]));
        assert_eq!(
            mapped,
            json!({
                "id": "7",
                "number": 3,
                "url": "https://github.com/o/r/stacks/3",
                "base": "main",
                "layers": [
                    {"number": 1, "headBranch": "a", "state": "merged", "headSha": "abc"},
                    {"number": 2, "headBranch": "b", "state": "open", "isDraft": true, "title": "Two"},
                ],
            })
        );
        assert_eq!(first_stack(&json!([])), Value::Null);
    }
}
