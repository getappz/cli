//! The `pull_request_list` tool: one repository's pull requests, newest first. GitHub only.
use super::pull_requests::{github_graphql, github_token};
use serde_json::{Value, json};
use std::path::Path;

pub(super) const LIST_QUERY: &str = r#"
query PullRequestList($search: String!, $first: Int!, $after: String) {
  search(query: $search, type: ISSUE, first: $first, after: $after) {
    pageInfo { hasNextPage endCursor }
    nodes {
      ... on PullRequest {
        number title url state isDraft headRefName baseRefName createdAt updatedAt mergedAt
        mergeable reviewDecision
        author { login avatarUrl __typename ... on User { name } }
        labels(first: 20) { nodes { name color description } }
        reviewRequests(first: 25) { nodes { requestedReviewer { ... on User { login } } } }
        latestReviews(first: 20) { nodes { state isMinimized } }
        commits(last: 1) { nodes { commit { statusCheckRollup { state } } } }
      }
    }
  }
}
"#;

/// A label or login as a qualifier value; quotes would let it add qualifiers of its own.
fn qualifier(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "").trim())
}

/// The qualifiers Node derives from the list's filters.
fn filter_terms(filters: &Value) -> Vec<String> {
    let names = |group: &Value| -> Vec<String> {
        group
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(qualifier)
            .collect()
    };
    let mut terms = Vec::new();
    for group in filters["labels"].as_array().into_iter().flatten() {
        let held = names(group);
        if !held.is_empty() {
            // Commas within a qualifier mean OR to GitHub.
            terms.push(format!("label:{}", held.join(",")));
        }
    }
    terms.extend(
        names(&filters["excludedLabels"])
            .iter()
            .map(|label| format!("-label:{label}")),
    );
    if let Some(author) = filters["author"].as_str().map(str::trim) {
        let me = author.eq_ignore_ascii_case("me") || author.eq_ignore_ascii_case("@me");
        terms.push(if me {
            "author:@me".into()
        } else {
            format!("author:{}", qualifier(author))
        });
    }
    match filters["draft"].as_str() {
        Some("only") => terms.push("draft:true".into()),
        Some("hide") => terms.push("draft:false".into()),
        _ => {}
    }
    match filters["review"].as_str() {
        Some("approved") => terms.push("review:approved".into()),
        Some("changes-requested") => terms.push("review:changes_requested".into()),
        Some("review-required") => terms.push("review:required".into()),
        Some("none") => terms.push("review:none".into()),
        _ => {}
    }
    match filters["checks"].as_str() {
        Some("passing") => terms.push("status:success".into()),
        Some("failing") => terms.push("status:failure".into()),
        _ => {}
    }
    terms
}

/// The search Node runs. A quoted query cannot add qualifiers of its own.
pub(super) fn search(args: &Value, repository: &str) -> String {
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
    terms.extend(filter_terms(&args["filters"]));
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

pub(super) fn row(node: &Value) -> Value {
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
        let filters = json!({"filters":{"labels":[["a\"b","c"]],"excludedLabels":["x"],
            "author":"@Me","draft":"hide","review":"changes-requested","checks":"passing"}});
        assert_eq!(
            search(&filters, "o/r"),
            r#"is:pr is:open label:"ab","c" -label:"x" author:@me draft:false review:changes_requested status:success sort:updated-desc repo:o/r"#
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
