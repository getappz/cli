//! The batched summary read behind the pull request sync reactor, mapped as Node's GitHub
//! `toPullRequestSummary` does.
use super::{github_graphql, github_token, map_mergeability, map_pr_state, split_repo};
use crate::forge_urls::Key;
use serde_json::{Map, Value, json};
use std::path::Path;

const FIELDS: &str = "number title url state isDraft mergeable reviewDecision additions deletions \
changedFiles updatedAt mergedAt closedAt headRefName baseRefName \
author { __typename login avatarUrl ... on User { name } } \
latestReviews(first: 20) { nodes { state isMinimized } } \
commits(last: 1) { nodes { commit { statusCheckRollup { state } } } }";

/// One answer per key, `None` for a pull request the host did not return. Every key is on `host`.
pub(crate) fn read(dir: &Path, host: &str, keys: &[Key]) -> Result<Vec<Option<Value>>, Value> {
    let token = github_token(dir, host)?;
    let (mut declared, mut body) = (Vec::new(), String::new());
    let mut variables = Map::new();
    // A malformed repository would fail the whole query, so it is left out and reads as absent.
    for (i, key) in keys.iter().enumerate() {
        let Ok((owner, name)) = split_repo(&key.repository) else {
            continue;
        };
        declared.push(format!("$o{i}: String!, $n{i}: String!, $k{i}: Int!"));
        body.push_str(&format!(
            "p{i}: repository(owner: $o{i}, name: $n{i}) {{ pullRequest(number: $k{i}) {{ {FIELDS} }} }} "
        ));
        variables.insert(format!("o{i}"), owner.into());
        variables.insert(format!("n{i}"), name.into());
        variables.insert(format!("k{i}"), key.number.into());
    }
    if declared.is_empty() {
        return Ok(vec![None; keys.len()]);
    }
    let query = format!("query PullRequestSync({}) {{ {body}}}", declared.join(", "));
    let data = github_graphql(host, &token, &query, variables.into())?;
    Ok((0..keys.len())
        .map(|i| {
            let node = &data[format!("p{i}")]["pullRequest"];
            (!node.is_null()).then(|| summary(node))
        })
        .collect())
}

fn text(value: &Value) -> Value {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map_or(Value::Null, Value::from)
}

/// `toReviewDecisionWithReviews`: GitHub's decision, else the latest visible reviews.
fn review_decision(node: &Value) -> Value {
    let decided = match node["reviewDecision"].as_str() {
        Some("APPROVED") => return "approved".into(),
        Some("CHANGES_REQUESTED") => return "changes-requested".into(),
        Some("REVIEW_REQUIRED") => Value::from("review-required"),
        _ => Value::Null,
    };
    let reviewed = |state: &str| {
        node["latestReviews"]["nodes"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|review| review["isMinimized"] != true && review["state"] == state)
    };
    if reviewed("CHANGES_REQUESTED") {
        "changes-requested".into()
    } else if decided.is_null() && reviewed("APPROVED") {
        "approved".into()
    } else {
        decided
    }
}

/// The snapshot fields, plus the `url` the host gives. `syncedAt` is the caller's.
fn summary(node: &Value) -> Value {
    let merged = !text(&node["mergedAt"]).is_null();
    let checks = match node["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["state"].as_str()
    {
        Some("SUCCESS") => "passing".into(),
        Some("FAILURE" | "ERROR") => "failing".into(),
        Some("PENDING" | "EXPECTED") => "pending".into(),
        _ => Value::Null,
    };
    let author = &node["author"];
    let author = if text(&author["login"]).is_null() {
        Value::Null
    } else {
        let mut actor = json!({"login":text(&author["login"]),"name":text(&author["name"]),
            "avatarUrl":text(&author["avatarUrl"])});
        if author["__typename"] == "Bot" {
            actor["isBot"] = true.into();
        }
        actor
    };
    let state = if merged {
        "merged"
    } else {
        map_pr_state(node["state"].as_str().unwrap_or("OPEN"))
    };
    json!({
        "url": node["url"],
        "state": state,
        "title": node["title"],
        "headBranch": node["headRefName"],
        "baseBranch": node["baseRefName"],
        "isDraft": node["isDraft"] == true,
        "updatedAt": node["updatedAt"],
        "closedAt": text(&node["closedAt"]),
        "mergedAt": text(&node["mergedAt"]),
        "author": author,
        "additions": node["additions"],
        "deletions": node["deletions"],
        "changedFiles": node["changedFiles"],
        "reviewDecision": review_decision(node),
        "checksState": checks,
        "mergeability": map_mergeability(node["mergeable"].as_str().unwrap_or("UNKNOWN")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_a_pull_request_as_nodes_summary_does() {
        let mapped = summary(&json!({
            "url":"https://github.com/o/r/pull/1","state":"CLOSED","isDraft":false,"title":"T",
            "headRefName":"a","baseRefName":"main","updatedAt":"2026-01-02T00:00:00Z",
            "closedAt":"2026-01-02T00:00:00Z","mergedAt":"2026-01-02T00:00:00Z","mergeable":"MERGEABLE",
            "reviewDecision":"REVIEW_REQUIRED","additions":1,"deletions":2,"changedFiles":3,
            "author":{"__typename":"Bot","login":"bot","avatarUrl":""},
            "latestReviews":{"nodes":[{"state":"CHANGES_REQUESTED","isMinimized":true}]},
            "commits":{"nodes":[{"commit":{"statusCheckRollup":{"state":"ERROR"}}}]},
        }));
        assert_eq!(mapped["state"], "merged");
        assert_eq!(mapped["reviewDecision"], "review-required");
        assert_eq!(mapped["checksState"], "failing");
        assert_eq!(mapped["mergeability"], "mergeable");
        assert_eq!(
            mapped["author"],
            json!({"login":"bot","name":null,"avatarUrl":null,"isBot":true})
        );
    }
}
