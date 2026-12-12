//! `pullRequests.filterOptions`: the labels, authors and references a list filter or composer
//! offers, read from every repository the list covers. Only GitHub hosts are read.
use super::{
    pull_request_inbox::{Repository, in_parallel, repositories},
    pull_requests::{github_graphql, github_token},
};
use serde_json::{Value, json};
use std::{collections::HashSet, path::Path};
use unicode_normalization::UnicodeNormalization;

const LIMIT: usize = 100;

const LABELS: &str = "query($owner: String!, $name: String!, $query: String) { repository(owner: $owner, name: $name) { labels(first: 100, query: $query, orderBy: { field: NAME, direction: ASC }) { pageInfo { hasNextPage } nodes { name color } } } }";
// Mentionable rather than assignable users: a pull request from a fork is opened by someone
// with no access to the repository, and a listing is still narrowed by them.
const AUTHORS: &str = "query($owner: String!, $name: String!, $query: String) { repository(owner: $owner, name: $name) { mentionableUsers(first: 50, query: $query) { pageInfo { hasNextPage } nodes { login name avatarUrl } } } }";
const REFERENCES: &str = r#"
fragment Candidate on IssueOrPullRequest {
  __typename
  ... on Issue { number title issueState: state }
  ... on PullRequest { number title pullRequestState: state }
}
query($owner: String!, $name: String!, $q: String!, $number: Int!, $exact: Boolean!) {
  search(query: $q, type: ISSUE, first: 20) {
    pageInfo { hasNextPage }
    nodes { ...Candidate }
  }
  repository(owner: $owner, name: $name) @include(if: $exact) {
    issueOrPullRequest(number: $number) { ...Candidate }
  }
}
"#;

struct Page {
    items: Vec<Value>,
    truncated: bool,
}

fn text(value: &Value) -> Value {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map_or(Value::Null, Value::from)
}

fn labels(data: &Value) -> Option<Page> {
    let labels = &data["repository"]["labels"];
    if data["repository"].is_null() {
        return None;
    }
    Some(Page {
        items: labels["nodes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|node| !text(&node["name"]).is_null())
            .map(|node| json!({"name":text(&node["name"]),"color":text(&node["color"])}))
            .collect(),
        truncated: labels["pageInfo"]["hasNextPage"] == true,
    })
}

fn authors(data: &Value) -> Option<Page> {
    let users = &data["repository"]["mentionableUsers"];
    if data["repository"].is_null() {
        return None;
    }
    Some(Page {
        items: users["nodes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|node| !text(&node["login"]).is_null())
            .map(|node| {
                json!({"login":text(&node["login"]),"name":text(&node["name"]),
                    "avatarUrl":text(&node["avatarUrl"])})
            })
            .collect(),
        truncated: users["pageInfo"]["hasNextPage"] == true,
    })
}

fn candidate(node: &Value) -> Option<Value> {
    let (kind, state) = match node["__typename"].as_str()? {
        "Issue" => (
            "issue",
            if node["issueState"] == "OPEN" {
                "open"
            } else {
                "closed"
            },
        ),
        "PullRequest" => (
            "change-request",
            match node["pullRequestState"].as_str() {
                Some("OPEN") => "open",
                Some("MERGED") => "merged",
                _ => "closed",
            },
        ),
        _ => return None,
    };
    Some(
        json!({"reference":format!("#{}", node["number"]),"kind":kind,
        "number":node["number"],"title":node["title"],"state":state}),
    )
}

fn references(data: &Value) -> Page {
    let exact = &data["repository"]["issueOrPullRequest"];
    let found = data["search"]["nodes"].as_array().into_iter().flatten();
    Page {
        items: std::iter::once(exact)
            .chain(found)
            .filter_map(candidate)
            .collect(),
        truncated: data["search"]["pageInfo"]["hasNextPage"] == true,
    }
}

/// What a typed query is compared as: case, composed characters and final sigma folded.
fn fold(text: &str) -> String {
    text.to_lowercase()
        .replace("i\u{307}", "i")
        .nfc()
        .collect::<String>()
        .replace('ς', "σ")
}

/// Exact matches first, then prefixes, then substrings; the hosts' pages are merged and
/// de-duplicated by key. `host_order` keeps ties in the order the hosts gave.
fn rank(
    pages: Vec<Page>,
    query: &str,
    key: impl Fn(&Value) -> String,
    texts: impl Fn(&Value) -> Vec<String>,
    host_order: bool,
) -> (Vec<Value>, bool) {
    let wanted = fold(query.trim());
    let truncated = pages.iter().any(|page| page.truncated);
    let mut seen = HashSet::new();
    let mut ranked: Vec<(u8, String, Value)> = pages
        .into_iter()
        .flat_map(|page| page.items)
        .filter(|item| seen.insert(key(item).to_lowercase()))
        .filter_map(|item| {
            let held: Vec<String> = texts(&item)
                .iter()
                .filter(|text| !text.is_empty())
                .map(|text| fold(text))
                .collect();
            let score = if wanted.is_empty() || held.contains(&wanted) {
                0
            } else if held.iter().any(|text| text.starts_with(&wanted)) {
                1
            } else if held.iter().any(|text| text.contains(&wanted)) {
                2
            } else {
                return None;
            };
            Some((score, key(&item).to_lowercase(), item))
        })
        .collect();
    if host_order {
        ranked.sort_by_key(|(score, ..)| *score);
    } else {
        ranked.sort_by(|left, right| (left.0, &left.1).cmp(&(right.0, &right.1)));
    }
    let over = ranked.len() > LIMIT;
    let items = ranked
        .into_iter()
        .take(LIMIT)
        .map(|(.., item)| item)
        .collect();
    (items, over || truncated)
}

fn read(dir: &Path, repository: &Repository, payload: &Value) -> Option<Page> {
    if !repository.browsable {
        return None;
    }
    let (owner, name) = repository.repository.split_once('/')?;
    let token = github_token(dir, &repository.host).ok()?;
    let query = payload["query"].as_str().map_or(Value::Null, Value::from);
    let ask = |source: &str, variables: Value| {
        github_graphql(&repository.host, &token, source, variables).ok()
    };
    match payload["kind"].as_str()? {
        "labels" => labels(&ask(
            LABELS,
            json!({"owner":owner,"name":name,"query":query}),
        )?),
        "authors" => authors(&ask(
            AUTHORS,
            json!({"owner":owner,"name":name,"query":query}),
        )?),
        _ => {
            let typed = payload["query"].as_str().map_or("", str::trim);
            let number = typed
                .parse::<u32>()
                .ok()
                .filter(|number| (1..=i32::MAX as u32).contains(number))
                .filter(|_| typed.bytes().all(|byte| byte.is_ascii_digit()));
            let words = if typed.is_empty() || number.is_some() {
                String::new()
            } else {
                format!(
                    "in:title \"{}\" ",
                    typed.replace('\\', "\\\\").replace('"', "\\\"")
                )
            };
            let q = format!("repo:{} {words}sort:updated-desc", repository.repository);
            let search = |exact: bool| {
                ask(
                    REFERENCES,
                    json!({"owner":owner,"name":name,"q":q,"number":number.filter(|_| exact).unwrap_or(0),
                        "exact":exact && number.is_some()}),
                )
            };
            // A number that names nothing fails the whole query, which would lose the search.
            let data = search(true).or_else(|| number.and_then(|_| search(false)))?;
            Some(references(&data))
        }
    }
}

pub(super) fn filter_options(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let kind = payload["kind"].as_str().unwrap_or("");
    let all = repositories(dir, payload)?;
    let pages: Vec<Page> = in_parallel(&all, |repository| read(dir, repository, payload))
        .into_iter()
        .flatten()
        .collect();
    let query = payload["query"].as_str().unwrap_or("");
    let string = |value: &Value| value.as_str().unwrap_or("").to_owned();
    let (field, (items, truncated)) = match kind {
        "labels" => (
            "labels",
            rank(
                pages,
                query,
                |label| string(&label["name"]),
                |label| vec![string(&label["name"])],
                false,
            ),
        ),
        "references" => (
            "references",
            rank(
                pages,
                query,
                |reference| string(&reference["reference"]),
                |reference| vec![reference["number"].to_string(), string(&reference["title"])],
                true,
            ),
        ),
        _ => (
            "authors",
            rank(
                pages,
                query,
                |author| string(&author["login"]),
                |author| vec![string(&author["login"]), string(&author["name"])],
                false,
            ),
        ),
    };
    let mut answer = json!({"labels":[],"authors":[],"references":[],"truncated":truncated});
    answer[field] = json!(items);
    Ok(answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(names: &[&str]) -> Page {
        Page {
            items: names.iter().map(|name| json!({"name":name})).collect(),
            truncated: false,
        }
    }

    #[test]
    fn ranks_exact_then_prefix_then_substring_and_merges_duplicates() {
        let key = |label: &Value| label["name"].as_str().unwrap().to_owned();
        let (items, truncated) = rank(
            vec![page(&["x-bug", "Bug", "bugfix"]), page(&["BUG", "other"])],
            "bug",
            key,
            |label| vec![key(label)],
            false,
        );
        let names: Vec<_> = items
            .iter()
            .map(|label| label["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["Bug", "bugfix", "x-bug"]);
        assert!(!truncated);
        assert_eq!(fold("I\u{307}\u{3a3}\u{3c2}"), "i\u{3c3}\u{3c3}");
    }

    #[test]
    fn maps_references_with_the_exact_number_first() {
        let data = json!({"repository":{"issueOrPullRequest":{"__typename":"PullRequest","number":7,
            "title":"t","pullRequestState":"MERGED"}},
            "search":{"pageInfo":{"hasNextPage":true},"nodes":[
                {"__typename":"Issue","number":3,"title":"i","issueState":"OPEN"},{}]}});
        let found = references(&data);
        assert_eq!(found.items.len(), 2);
        assert_eq!(found.items[0]["state"], "merged");
        assert_eq!(found.items[0]["kind"], "change-request");
        assert_eq!(found.items[1]["reference"], "#3");
        assert!(found.truncated);
    }
}
