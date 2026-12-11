//! The `pull_request_list` tool: one repository's pull requests, newest first. GitHub only.
use super::pull_requests::{github_graphql, github_token};
use serde_json::{Value, json};
use std::path::Path;

const LIST_QUERY: &str = r#"
query PullRequestList($search: String!, $first: Int!, $after: String) {
  search(query: $search, type: ISSUE, first: $first, after: $after) {
    pageInfo { hasNextPage endCursor }
    nodes {
      ... on PullRequest {
        number title url state isDraft headRefName baseRefName updatedAt mergedAt reviewDecision
        author { login }
        latestReviews(first: 20) { nodes { state isMinimized } }
        commits(last: 1) { nodes { commit { statusCheckRollup { state } } } }
      }
    }
  }
}
"#;

/// The search Node runs. A quoted query cannot add qualifiers of its own.
fn search(args: &Value, repository: &str) -> String {
    let mut terms = vec!["is:pr".to_owned()];
    match args["state"].as_str().unwrap_or("open") {
        "open" => terms.push("is:open".into()),
        "closed" => terms.extend(["is:closed".into(), "is:unmerged".into()]),
        "merged" => terms.push("is:merged".into()),
        _ => {}
    }
    match args["involvement"].as_str() {
        Some("authored") => terms.push("author:@me".into()),
        Some("reviewing") => terms.push("review-requested:@me".into()),
        _ => {}
    }
    if let Some(query) = args["query"].as_str() {
        let query = query.trim().replace('\\', "\\\\").replace('"', "\\\"");
        terms.push(format!("\"{query}\""));
    }
    terms.push("sort:updated-desc".into());
    terms.push(format!("repo:{repository}"));
    terms.join(" ")
}

/// GitHub's summary decision, filled in from the latest reviews where it has none.
fn review_decision(node: &Value) -> Option<&'static str> {
    let summarized = match node["reviewDecision"].as_str() {
        Some("APPROVED") => return Some("approved"),
        Some("CHANGES_REQUESTED") => return Some("changes-requested"),
        Some("REVIEW_REQUIRED") => Some("review-required"),
        _ => None,
    };
    let reviewed = |state: &str| {
        node["latestReviews"]["nodes"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|review| review["isMinimized"] != true && review["state"] == state)
    };
    if reviewed("CHANGES_REQUESTED") {
        return Some("changes-requested");
    }
    if summarized.is_none() && reviewed("APPROVED") {
        return Some("approved");
    }
    summarized
}

fn row(node: &Value) -> Value {
    let state = match node["state"].as_str() {
        _ if node["mergedAt"].is_string() => "merged",
        Some("MERGED") => "merged",
        Some("CLOSED") => "closed",
        _ => "open",
    };
    let checks = match node["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["state"].as_str()
    {
        Some("SUCCESS") => Some("passing"),
        Some("FAILURE" | "ERROR") => Some("failing"),
        Some("PENDING" | "EXPECTED") => Some("pending"),
        _ => None,
    };
    json!({"number":node["number"],"title":node["title"],"url":node["url"],
        "author":node["author"]["login"],"headBranch":node["headRefName"],
        "baseBranch":node["baseRefName"],"state":state,"isDraft":node["isDraft"],
        "reviewDecision":review_decision(node),"checksState":checks,"updatedAt":node["updatedAt"]})
}

fn page(found: &Value) -> Value {
    let next = found["pageInfo"]["hasNextPage"] == true;
    let rows: Vec<Value> = found["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|node| node["number"].is_u64())
        .map(row)
        .collect();
    json!({"pullRequests":rows,"truncated":next,
        "nextCursor":if next { found["pageInfo"]["endCursor"].clone() } else { Value::Null }})
}

/// The error is the tool's whole message. Arguments have passed their schema.
pub(crate) fn call(
    dir: &Path,
    args: &Value,
    host: &str,
    repository: &str,
) -> Result<Value, String> {
    let failed = |error: Value| {
        let detail = error["requirement"]
            .as_str()
            .or_else(|| error["detail"].as_str())
            .unwrap_or("GitHub request failed.");
        format!("Pull request operation list failed: {detail}")
    };
    let token = github_token(dir, host).map_err(failed)?;
    let variables = json!({"search":search(args, repository),
        "first":args["limit"].as_u64().unwrap_or(30),"after":args["cursor"]});
    let data = github_graphql(host, &token, LIST_QUERY, variables).map_err(failed)?;
    Ok(page(&data["search"]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn searches_as_node_does() {
        assert_eq!(
            search(&json!({}), "o/r"),
            "is:pr is:open sort:updated-desc repo:o/r"
        );
        assert_eq!(
            search(
                &json!({"state":"closed","involvement":"reviewing","query":" a\" repo:x/y "}),
                "o/r"
            ),
            r#"is:pr is:closed is:unmerged review-requested:@me "a\" repo:x/y" sort:updated-desc repo:o/r"#
        );
    }

    #[test]
    fn maps_a_page() {
        let found = json!({"pageInfo":{"hasNextPage":true,"endCursor":"next"},"nodes":[
            {"number":1,"state":"CLOSED","mergedAt":"2026-01-01T00:00:00Z","reviewDecision":"REVIEW_REQUIRED",
                "latestReviews":{"nodes":[{"state":"CHANGES_REQUESTED","isMinimized":false}]},
                "commits":{"nodes":[{"commit":{"statusCheckRollup":{"state":"ERROR"}}}]},"author":null},
            {}
        ]});
        let listed = page(&found);
        assert_eq!(listed["pullRequests"].as_array().unwrap().len(), 1);
        let first = &listed["pullRequests"][0];
        assert_eq!(first["state"], "merged");
        assert_eq!(first["reviewDecision"], "changes-requested");
        assert_eq!(first["checksState"], "failing");
        assert_eq!(listed["nextCursor"], "next");
    }
}
