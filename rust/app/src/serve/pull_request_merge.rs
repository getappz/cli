//! Merge and auto-merge, behind `pullRequests.runAction` and `pull_request_merge`. GitHub only.
use super::{
    pull_request_ci::Target,
    pull_request_respond::{check_branch, send},
    pull_requests::{github_graphql, operation_error},
};
use regex::{Regex, RegexBuilder};
use serde_json::{Value, json};
use std::path::Path;

const STATE_QUERY: &str = "query($owner: String!, $name: String!, $number: Int!, $method: PullRequestMergeMethod!) { repository(owner: $owner, name: $name) { pullRequest(number: $number) { id headRefOid mergeStateStatus isMergeQueueEnabled viewerMergeBodyText(mergeType: $method) } } }";

pub(super) struct Repository<'a> {
    pub host: &'a str,
    pub owner: &'a str,
    pub name: &'a str,
    pub project_id: &'a str,
}

/// A head given as a commit sha may be abbreviated.
fn is_head(head: &str, expected: &str) -> bool {
    let wanted = expected.to_ascii_lowercase();
    if wanted.len() >= 7 && wanted.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        head.to_ascii_lowercase().starts_with(&wanted)
    } else {
        head == expected
    }
}

/// Reviews and merges refuse when the head is no longer the commit the caller looked at.
pub(super) fn moved_head(head: &str, expected: &str, operation: &str) -> Result<(), Value> {
    if is_head(head, expected) {
        return Ok(());
    }
    Err(operation_error(
        operation,
        &format!("The head is now {head}, not {expected}. Review the new commits first."),
    ))
}

fn removes_agent_credits(dir: &Path, project_id: &str) -> Result<bool, Value> {
    let settings = crate::provider_jobs::settings(dir)
        .map_err(|_| operation_error("runAction", "Could not read merge settings."))?;
    let key = "removeAgentCreditsOnMerge";
    Ok(settings["projectSettingsOverrides"][project_id][key]
        .as_bool()
        .or_else(|| settings[key].as_bool())
        .unwrap_or(false))
}

/// `action` is `merge`, `enable-auto-merge` or `disable-auto-merge`.
pub(super) fn run(
    dir: &Path,
    token: &str,
    repository: &Repository,
    payload: &Value,
    action: &str,
) -> Result<(), Value> {
    if !payload["stackNumber"].is_null() {
        return Err(operation_error(
            "runAction",
            "This server cannot act on a stack yet.",
        ));
    }
    let method = match payload["mergeMethod"].as_str() {
        Some("squash") => "SQUASH",
        Some("rebase") => "REBASE",
        Some("merge") | None => "MERGE",
        Some(other) => {
            return Err(operation_error(
                "runAction",
                &format!("GitHub cannot merge with the {other} method."),
            ));
        }
    };
    let data = github_graphql(
        repository.host,
        token,
        STATE_QUERY,
        json!({"owner":repository.owner,"name":repository.name,"number":payload["number"],
            "method":method}),
    )?;
    let state = &data["repository"]["pullRequest"];
    let Some(id) = state["id"].as_str() else {
        return Err(operation_error("runAction", "Pull request not found."));
    };
    if action == "disable-auto-merge" {
        github_graphql(
            repository.host,
            token,
            "mutation($id: ID!) { disablePullRequestAutoMerge(input: { pullRequestId: $id }) { pullRequest { id } } }",
            json!({"id":id}),
        )?;
        return Ok(());
    }
    let head = state["headRefOid"].as_str().unwrap_or("");
    let queued = state["isMergeQueueEnabled"] == true;
    let mut input = json!({"pullRequestId":id,"mergeMethod":method});
    if let Some(expected) = payload["expectedHeadSha"].as_str() {
        moved_head(head, expected, "runAction")?;
        input["expectedHeadOid"] = head.into();
    }
    // GitHub's merge queue writes its own message and ignores a custom one.
    if method != "REBASE" && !queued && removes_agent_credits(dir, repository.project_id)? {
        let message = state["viewerMergeBodyText"].as_str().unwrap_or("");
        let cleaned = remove_agent_credits(message);
        if cleaned != message {
            input["commitBody"] = cleaned.into();
            input["expectedHeadOid"] = head.into();
        }
    }
    // Like `gh pr merge --auto`: a pull request that can merge now merges instead of arming.
    let ready = matches!(
        state["mergeStateStatus"].as_str(),
        Some("CLEAN" | "HAS_HOOKS" | "UNSTABLE")
    );
    let mutation = if queued || (action == "enable-auto-merge" && !ready) {
        "mutation($input: EnablePullRequestAutoMergeInput!) { enablePullRequestAutoMerge(input: $input) { pullRequest { id } } }"
    } else {
        "mutation($input: MergePullRequestInput!) { mergePullRequest(input: $input) { pullRequest { id } } }"
    };
    github_graphql(repository.host, token, mutation, json!({"input":input}))?;
    Ok(())
}

fn is_agent_author(text: &str) -> bool {
    const PREFIX: &str = "co-authored-by:";
    if !text
        .get(..PREFIX.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(PREFIX))
    {
        return false;
    }
    let Some((name, email)) = text
        .strip_suffix('>')
        .and_then(|text| text.rsplit_once('<'))
        .filter(|(name, _)| name.len() >= PREFIX.len())
    else {
        return false;
    };
    match email.to_lowercase().as_str() {
        "noreply@anthropic.com"
        | "claude@anthropic.com"
        | "noreply@openai.com"
        | "codex@openai.com"
        | "cursoragent@cursor.com"
        | "copilot@github.com" => true,
        // GitHub's generic noreply address is also used by people; require Copilot's name.
        "noreply@github.com" => matches!(
            name[PREFIX.len()..].trim().to_lowercase().as_str(),
            "copilot" | "github copilot"
        ),
        _ => false,
    }
}

/// Drops agent co-author trailers and "Generated with" footers outside code blocks.
fn remove_agent_credits(message: &str) -> String {
    let pattern = |source: &str| {
        RegexBuilder::new(source)
            .case_insensitive(true)
            .build()
            .expect("valid pattern")
    };
    let delimiter = Regex::new(r"^ {0,3}(`{3,}|~{3,})([^\r\n]*)$").expect("valid pattern");
    let bullet = pattern(r"^[-*]\s+");
    let link = pattern(
        r"\[([^\[\]\r\n]+)\]\(https://(?:claude\.ai|claude\.com|www\.anthropic\.com|chatgpt\.com|openai\.com|cursor\.com|github\.com|opencode\.ai|x\.ai|antigravity\.google)(?:/[^\s)\[\]]*)?\)",
    );
    let generated = pattern(
        r"^(?:🤖\s*)?generated (?:with|by)\s+(?:claude(?: code)?|codex|cursor|github copilot|copilot|opencode|grok|antigravity)[.!]?$",
    );
    let mut fence: Option<&str> = None;
    let mut removed = false;
    let mut lines = Vec::new();
    for raw in message.split_inclusive('\n') {
        let line = raw.trim_end_matches(['\r', '\n']);
        if line.starts_with("    ") || line.starts_with('\t') {
            lines.push(raw);
            continue;
        }
        if let Some(found) = delimiter.captures(line) {
            let marker = found.get(1).map_or("", |found| found.as_str());
            let rest = found.get(2).map_or("", |found| found.as_str());
            match fence {
                None if marker.starts_with('~') || !rest.contains('`') => fence = Some(marker),
                Some(open)
                    if marker.as_bytes()[0] == open.as_bytes()[0]
                        && marker.len() >= open.len()
                        && rest.trim_matches([' ', '\t']).is_empty() =>
                {
                    fence = None;
                }
                _ => {}
            }
            lines.push(raw);
            continue;
        }
        if fence.is_some() {
            lines.push(raw);
            continue;
        }
        let text = bullet.replace(line.trim(), "");
        if !is_agent_author(&text) && !generated.is_match(&link.replace_all(&text, "$1")) {
            lines.push(raw);
            continue;
        }
        removed = true;
    }
    if !removed {
        return message.to_owned();
    }
    while lines.len() > 1 && lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    let joined = lines.concat();
    let body = joined.strip_suffix('\n').unwrap_or(&joined);
    body.strip_suffix('\r').unwrap_or(body).to_owned()
}

/// The error is the tool's whole message. Arguments have passed their schema.
pub(crate) fn call(dir: &Path, args: &Value, target: &Target) -> Result<Value, String> {
    check_branch(dir, target)?;
    let auto = args["auto"] == true;
    let mut extra = json!({"action":if auto { "enable-auto-merge" } else { "merge" },
        "expectedHeadSha":args["expectedHeadSha"]});
    if !args["method"].is_null() {
        extra["mergeMethod"] = args["method"].clone();
    }
    send(dir, target, "pullRequests.runAction", "runAction", extra)?;
    let mut result = json!({"host":target.host,"repository":target.repository,
        "number":target.number,"url":target.url});
    // The host has acted by now, so a failed read is not a failed merge.
    match send(dir, target, "pullRequests.summary", "summary", json!({})) {
        Ok(after) => result["state"] = after["state"].clone(),
        Err(error) => {
            let (done, again) = if auto {
                ("Auto-merge is on", "enable it")
            } else {
                ("The host accepted the merge", "merge")
            };
            result["state"] = Value::Null;
            result["note"] = format!(
                "{done}, but reading the PR afterwards failed: {error} Do not {again} again. pull_request_read shows its state."
            )
            .into();
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_an_abbreviated_head() {
        let head = "0123456789abcdef";
        assert!(is_head(head, "0123456"));
        assert!(is_head(head, "0123456789ABCDEF"));
        assert!(!is_head(head, "012345"));
        assert!(!is_head(head, "1234567"));
    }

    #[test]
    fn removes_only_agent_credits_outside_code() {
        let message = "Fix it\n\n```\nCo-Authored-By: Claude <noreply@anthropic.com>\n```\n\n🤖 Generated with [Claude Code](https://claude.com/claude-code)\n\nCo-authored-by: Ada <ada@example.com>\n- Co-Authored-By: Claude Sonnet <noreply@anthropic.com>\nco-authored-by: Sam <noreply@github.com>\n";
        assert_eq!(
            remove_agent_credits(message),
            "Fix it\n\n```\nCo-Authored-By: Claude <noreply@anthropic.com>\n```\n\n\nCo-authored-by: Ada <ada@example.com>\nco-authored-by: Sam <noreply@github.com>"
        );
        assert_eq!(remove_agent_credits("Plain\n"), "Plain\n");
    }
}
