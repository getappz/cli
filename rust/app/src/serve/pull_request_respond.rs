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

/// The error is the tool's whole message. Arguments have passed their schema.
pub(crate) fn call(dir: &Path, args: &Value, target: &Target) -> Result<Value, String> {
    let reference = json!({"projectId":target.project_id,"repository":target.repository,
        "number":target.number,"host":target.host,"allowStale":false});
    let send = |tag: &str, operation: &str, extra: &[(&str, &Value)]| {
        let mut payload = reference.clone();
        for (key, value) in extra {
            payload[*key] = (*value).clone();
        }
        pull_requests::handle(dir, tag, &payload).map_err(|error| {
            let detail = error["requirement"]
                .as_str()
                .or_else(|| error["detail"].as_str())
                .or_else(|| error["reason"].as_str())
                .unwrap_or("GitHub request failed.");
            format!("Pull request operation {operation} failed: {detail}")
        })
    };
    if let Some(expected) = &target.expect_head {
        let detail = send("pullRequests.detail", "respond", &[])?;
        if *expected != detail["headBranch"] {
            return Err(pull_request_ci::BRANCH_HAS_NONE.into());
        }
    }
    let (body, thread, resolved) = (&args["body"], &args["reviewThreadId"], &args["resolved"]);
    if body.is_string() {
        if thread.is_string() {
            let extra = [("threadId", thread), ("body", body)];
            send("pullRequests.replyToThread", "replyToThread", &extra)?;
        } else {
            send("pullRequests.comment", "comment", &[("body", body)])?;
        }
    }
    if resolved.is_boolean() {
        let extra = [("threadId", thread), ("resolved", resolved)];
        send(
            "pullRequests.setThreadResolution",
            "setThreadResolution",
            &extra,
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
