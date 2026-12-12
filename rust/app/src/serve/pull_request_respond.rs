//! The `pull_request_respond` tool: comment, reply, resolve or reopen. GitHub only.
use super::{
    pull_request_ci::{self, Target},
    pull_requests,
};
use serde_json::{Value, json};
use std::path::Path;

/// Why the arguments ask for nothing, in Node's words.
pub(crate) fn nothing_to_do(args: &Value) -> Option<&'static str> {
    let thread = args["reviewThreadId"].is_string();
    let resolved = args["resolved"].is_boolean();
    if args["body"].is_null() && !(thread && resolved) {
        Some("Pass body, or reviewThreadId with resolved.")
    } else if !thread && resolved {
        Some("resolved needs reviewThreadId.")
    } else {
        None
    }
}

/// A `pullRequests.*` write or read on the target, with its failure in the tool's words.
pub(super) fn send(
    dir: &Path,
    target: &Target,
    tag: &str,
    operation: &str,
    extra: Value,
) -> Result<Value, String> {
    let mut payload = json!({"projectId":target.project_id,"repository":target.repository,
        "number":target.number,"host":target.host,"allowStale":false});
    for (key, value) in extra.as_object().into_iter().flatten() {
        payload[key] = value.clone();
    }
    pull_requests::handle(dir, tag, &payload).map_err(|error| {
        let detail = error["requirement"]
            .as_str()
            .or_else(|| error["detail"].as_str())
            .or_else(|| error["reason"].as_str())
            .unwrap_or("GitHub request failed.");
        format!("Pull request operation {operation} failed: {detail}")
    })
}

/// A write must not land on a PR the thread opened from another branch.
pub(super) fn check_branch(dir: &Path, target: &Target) -> Result<(), String> {
    let Some(expected) = &target.expect_head else {
        return Ok(());
    };
    let detail = send(dir, target, "pullRequests.detail", "read", json!({}))?;
    if *expected != detail["headBranch"] {
        return Err(pull_request_ci::BRANCH_HAS_NONE.into());
    }
    Ok(())
}

/// The error is the tool's whole message. Arguments have passed their schema.
pub(crate) fn call(dir: &Path, args: &Value, target: &Target) -> Result<Value, String> {
    check_branch(dir, target)?;
    let send = |tag: &str, operation: &str, extra: Value| send(dir, target, tag, operation, extra);
    let (body, thread, resolved) = (&args["body"], &args["reviewThreadId"], &args["resolved"]);
    if body.is_string() {
        if thread.is_string() {
            let extra = json!({"threadId":thread,"body":body});
            send("pullRequests.replyToThread", "replyToThread", extra)?;
        } else {
            send("pullRequests.comment", "comment", json!({"body":body}))?;
        }
    }
    if resolved.is_boolean() {
        send(
            "pullRequests.setThreadResolution",
            "setThreadResolution",
            json!({"threadId":thread,"resolved":resolved}),
        )
        .map_err(|error| {
            if body.is_null() {
                error
            } else {
                // A retry with the body would post the reply twice.
                format!(
                    "The reply was posted, but setting resolved failed: {error} Retry without body."
                )
            }
        })?;
    }
    Ok(
        json!({"host":target.host,"repository":target.repository,"number":target.number,
        "url":target.url,"replied":body.is_string(),"resolved":resolved}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_what_node_refuses() {
        let nothing = Some("Pass body, or reviewThreadId with resolved.");
        assert_eq!(nothing_to_do(&json!({})), nothing);
        assert_eq!(nothing_to_do(&json!({"resolved":true})), nothing);
        assert_eq!(
            nothing_to_do(&json!({"body":"x","resolved":true})),
            Some("resolved needs reviewThreadId.")
        );
        assert_eq!(nothing_to_do(&json!({"body":"x"})), None);
        assert_eq!(
            nothing_to_do(&json!({"reviewThreadId":"t","resolved":false})),
            None
        );
    }
}
