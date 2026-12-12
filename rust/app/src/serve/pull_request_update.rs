//! The `pull_request_update` tool: title, body, labels, reviewers, draft and state. GitHub only.
use super::{
    pull_request_ci::Target,
    pull_request_respond::{check_branch, send},
};
use serde_json::{Value, json};
use std::path::Path;

const FIELDS: [&str; 7] = [
    "title",
    "body",
    "ready",
    "state",
    "addLabels",
    "removeLabels",
    "requestReviewers",
];

/// Why the arguments ask for nothing, in Node's words.
pub(crate) fn nothing_to_do(args: &Value) -> Option<&'static str> {
    FIELDS
        .iter()
        .all(|field| args[*field].is_null())
        .then_some("Pass title, body, ready, state, addLabels, removeLabels, or requestReviewers.")
}

/// The candidate a login or id names.
fn reviewer(candidates: &Value, name: &str) -> Option<Value> {
    let wanted = name.trim().to_lowercase();
    candidates
        .as_array()?
        .iter()
        .find(|candidate| {
            ["login", "id"].iter().any(|key| {
                candidate[*key]
                    .as_str()
                    .is_some_and(|value| value.to_lowercase() == wanted)
            })
        })
        .map(|candidate| json!({"id":candidate["id"],"kind":candidate["kind"]}))
}

/// The error is the tool's whole message. Arguments have passed their schema.
pub(crate) fn call(dir: &Path, args: &Value, target: &Target) -> Result<Value, String> {
    check_branch(dir, target)?;
    let send = |tag: &str, operation: &str, extra: Value| send(dir, target, tag, operation, extra);
    let (title, body) = (&args["title"], &args["body"]);
    if !title.is_null() || !body.is_null() {
        let extra = json!({"title":title,"body":body});
        send("pullRequests.update", "update", extra)?;
    }
    for (key, applied) in [("addLabels", true), ("removeLabels", false)] {
        if !args[key].is_null() {
            let extra = json!({"labels":args[key],"applied":applied});
            send("pullRequests.setLabels", "setLabels", extra)?;
        }
    }
    if let Some(names) = args["requestReviewers"].as_array() {
        let mut reviewers = Vec::new();
        for name in names.iter().filter_map(Value::as_str) {
            let found = send(
                "pullRequests.reviewerCandidates",
                "reviewerCandidates",
                json!({"query":name}),
            )?;
            reviewers.push(
                reviewer(&found["candidates"], name).ok_or_else(|| {
                    format!("No reviewer named {name} can be requested on this PR.")
                })?,
            );
        }
        let extra = json!({"reviewers":reviewers,"requested":true});
        send("pullRequests.requestReviewers", "requestReviewers", extra)?;
    }
    if let Some(ready) = args["ready"].as_bool() {
        let action = if ready { "ready" } else { "draft" };
        send(
            "pullRequests.runAction",
            "runAction",
            json!({"action":action}),
        )?;
    }
    if let Some(state) = args["state"].as_str() {
        let action = if state == "closed" { "close" } else { "reopen" };
        send(
            "pullRequests.runAction",
            "runAction",
            json!({"action":action}),
        )?;
    }
    Ok(
        json!({"host":target.host,"repository":target.repository,"number":target.number,
        "url":target.url}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_an_empty_update_and_matches_reviewers_by_login() {
        assert!(nothing_to_do(&json!({"number":1})).is_some());
        assert!(nothing_to_do(&json!({"body":""})).is_none());
        let candidates = json!([{"id":"Ada","login":"Ada","kind":"user"}]);
        assert_eq!(
            reviewer(&candidates, "ada"),
            Some(json!({"id":"Ada","kind":"user"}))
        );
        assert_eq!(reviewer(&candidates, "ad"), None);
    }
}
