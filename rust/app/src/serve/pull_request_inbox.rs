//! `pullRequests.list`: the pull requests of every workspace repository, as the client lists them.
//! Only GitHub hosts are read; a host of another forge is reported as unreadable.
use super::{
    pull_request_list,
    pull_requests::{github_graphql, github_token, operation_error, parse_github_remote},
};
use crate::forge_urls::{self, Forge};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

const DEFAULT_LIMIT: u64 = 99;
const CONCURRENCY: usize = 8;
const GITHUB_ACTIONS: [&str; 9] = [
    "merge",
    "enable-auto-merge",
    "disable-auto-merge",
    "ready",
    "draft",
    "close",
    "reopen",
    "update-branch",
    "delete-branch",
];

pub(super) struct Repository {
    pub(super) key: String,
    pub(super) host: String,
    pub(super) repository: String,
    pub(super) project_id: String,
    pub(super) project_title: String,
    pub(super) kind: &'static str,
    pub(super) browsable: bool,
}

fn kind_of(forge: Option<Forge>) -> &'static str {
    match forge {
        None | Some(Forge::GitHub) => "github",
        Some(Forge::CursorOrigin) => "cursor-origin",
        Some(Forge::GitLab) => "gitlab",
        Some(Forge::GitCafe) => "gitcafe",
        Some(Forge::TanStack) => "tanstack-source",
        Some(Forge::Forgejo) => "forgejo",
        Some(Forge::Bitbucket) => "bitbucket",
        Some(Forge::Azure) => "azure-devops",
    }
}

pub(super) fn repositories(dir: &Path, payload: &Value) -> Result<Vec<Repository>, Value> {
    let db = crate::serve::shell::open(dir)
        .map_err(|e| operation_error("list", &format!("Database error: {e}")))?;
    let projects = crate::project_cli::shell_projects(&db)
        .map_err(|e| operation_error("list", &format!("Failed to list projects: {e}")))?;
    let ids: Option<HashSet<&str>> = payload["projectIds"]
        .as_array()
        .map(|ids| ids.iter().filter_map(Value::as_str).collect());
    let host = payload["host"].as_str().map(str::to_ascii_lowercase);
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    for project in &projects {
        let (Some(id), Some(root)) = (project["id"].as_str(), project["workspaceRoot"].as_str())
        else {
            continue;
        };
        if payload["projectId"].as_str().is_some_and(|only| only != id)
            || ids.as_ref().is_some_and(|ids| !ids.contains(id))
        {
            continue;
        }
        let root = Path::new(root);
        let Some(url) = super::git_vcs::remote_url(root, "upstream")
            .or_else(|| super::git_vcs::origin_remote_url(root))
        else {
            continue;
        };
        let Some((remote_host, repository)) = parse_github_remote(&url) else {
            continue;
        };
        if host.as_ref().is_some_and(|only| *only != remote_host) {
            continue;
        }
        let forge = forge_urls::parse_remote(&url).and_then(|remote| remote.forge);
        let key = format!("{remote_host}/{repository}").to_lowercase();
        if !seen.insert(key.clone()) {
            continue;
        }
        found.push(Repository {
            key,
            host: remote_host,
            repository,
            project_id: id.to_owned(),
            project_title: project["title"].as_str().unwrap_or(id).to_owned(),
            kind: kind_of(forge),
            browsable: matches!(forge, None | Some(Forge::GitHub)),
        });
    }
    Ok(found)
}

/// What a failed host read says, in the words the client shows.
pub(super) fn detail(error: &Value) -> String {
    error["requirement"]
        .as_str()
        .or_else(|| error["detail"].as_str())
        .map_or_else(|| "This host could not be read.".to_owned(), str::to_owned)
}

fn viewer(dir: &Path, host: &str) -> Result<String, Value> {
    let token = github_token(dir, host)?;
    let data = github_graphql(host, &token, "query { viewer { login } }", json!({}))?;
    data["viewer"]["login"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| operation_error("list", "GitHub did not name the signed-in account."))
}

fn actor(node: &Value) -> Value {
    let Some(login) = node["author"]["login"].as_str() else {
        return Value::Null;
    };
    json!({"login":login,"name":node["author"]["name"],"avatarUrl":node["author"]["avatarUrl"],
        "isBot":node["author"]["__typename"] == "Bot"})
}

fn entry(node: &Value, repository: &Repository, viewer: &str, observed_at: u64) -> Value {
    let mut entry = pull_request_list::row(node);
    let fields = entry.as_object_mut().expect("a row is an object");
    // Optional fields are absent, not null.
    fields.retain(|_, value| !value.is_null());
    let author = actor(node);
    let requested = node["reviewRequests"]["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|request| request["requestedReviewer"]["login"].as_str())
        .any(|login| login.eq_ignore_ascii_case(viewer));
    let own = author["login"]
        .as_str()
        .is_some_and(|login| login.eq_ignore_ascii_case(viewer));
    let mergeability = match node["mergeable"].as_str() {
        Some("MERGEABLE") => "mergeable",
        Some("CONFLICTING") => "conflicting",
        _ => "unknown",
    };
    let labels: Vec<Value> = node["labels"]["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|label| {
            json!({"name":label["name"],"color":label["color"],
            "description":label["description"]})
        })
        .collect();
    fields.extend([
        ("provider".to_owned(), json!("github")),
        ("host".to_owned(), json!(repository.host)),
        ("projectId".to_owned(), json!(repository.project_id)),
        ("projectTitle".to_owned(), json!(repository.project_title)),
        ("repository".to_owned(), json!(repository.repository)),
        ("author".to_owned(), author),
        ("mergeability".to_owned(), json!(mergeability)),
        ("additions".to_owned(), json!(0)),
        ("deletions".to_owned(), json!(0)),
        ("createdAt".to_owned(), node["createdAt"].clone()),
        ("observedAt".to_owned(), json!(observed_at)),
        ("viewerReviewRequested".to_owned(), json!(requested && !own)),
        ("labels".to_owned(), json!(labels)),
    ]);
    entry
}

/// Runs `read` over the items, a few at a time, and returns the answers in order.
pub(super) fn in_parallel<T: Sync, R: Send>(items: &[T], read: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let read = &read;
    items
        .chunks(CONCURRENCY)
        .flat_map(|chunk| {
            std::thread::scope(|scope| {
                let handles: Vec<_> = chunk
                    .iter()
                    .map(|item| scope.spawn(move || read(item)))
                    .collect();
                handles
                    .into_iter()
                    .map(|handle| handle.join().expect("a read does not panic"))
                    .collect::<Vec<_>>()
            })
        })
        .collect()
}

struct Read {
    entries: Vec<Value>,
    error: Option<Value>,
    next: Option<String>,
}

fn read(
    dir: &Path,
    payload: &Value,
    repository: &Repository,
    viewer: &str,
    observed_at: u64,
) -> Read {
    let failed = |error: Value| Read {
        entries: Vec::new(),
        error: Some(json!({"projectId":repository.project_id,
            "projectTitle":repository.project_title,"message":detail(&error)})),
        next: None,
    };
    let token = match github_token(dir, &repository.host) {
        Ok(token) => token,
        Err(error) => return failed(error),
    };
    let limit = payload["limit"].as_u64().unwrap_or(DEFAULT_LIMIT).min(100);
    let variables = json!({"search":pull_request_list::search(payload, &repository.repository),
        "first":limit,"after":payload["cursors"][&repository.key]});
    let data = match github_graphql(
        &repository.host,
        &token,
        pull_request_list::LIST_QUERY,
        variables,
    ) {
        Ok(data) => data,
        Err(error) => return failed(error),
    };
    let found = &data["search"];
    Read {
        entries: found["nodes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|node| node["number"].is_u64())
            .map(|node| entry(node, repository, viewer, observed_at))
            .collect(),
        error: None,
        next: (found["pageInfo"]["hasNextPage"] == true)
            .then(|| found["pageInfo"]["endCursor"].as_str().map(str::to_owned))
            .flatten(),
    }
}

pub(super) fn list(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let all = repositories(dir, payload)?;
    let mut hosts: BTreeMap<&str, Vec<&Repository>> = BTreeMap::new();
    for repository in &all {
        hosts.entry(&repository.host).or_default().push(repository);
    }
    let mut viewers = serde_json::Map::new();
    let mut providers = Vec::new();
    let mut blocking = None;
    for (host, held) in &hosts {
        let first = held[0];
        let (configured, note) = if !first.browsable {
            (
                false,
                Some("This host cannot be browsed here yet.".to_owned()),
            )
        } else {
            match viewer(dir, host) {
                Ok(login) => {
                    viewers.insert((*host).to_owned(), json!(login));
                    (true, None)
                }
                Err(error) => {
                    blocking.get_or_insert(error.clone());
                    (false, Some(detail(&error)))
                }
            }
        };
        providers.push(
            json!({"host":host,"kind":first.kind,"searchesOnHost":first.browsable,
            "actions":if first.browsable { json!(GITHUB_ACTIONS) } else { json!([]) },
            "projectCount":held.len(),"configured":configured,"detail":note}),
        );
    }
    let continued = payload["cursors"].as_object();
    let selected: Vec<&Repository> = all
        .iter()
        .filter(|repository| continued.is_none_or(|keys| keys.contains_key(&repository.key)))
        .collect();
    let (readable, unreadable): (Vec<&Repository>, Vec<&Repository>) = selected
        .into_iter()
        .partition(|repository| viewers.contains_key(&repository.host));
    let mut errors: Vec<Value> = unreadable
        .iter()
        .map(|repository| {
            json!({"projectId":repository.project_id,"projectTitle":repository.project_title,
                "message":format!("{} could not be read.", repository.repository)})
        })
        .collect();
    let mut result = json!({"viewers":viewers,"providers":providers,"entries":[],
        "errors":errors,"truncated":false,"nextCursors":{}});
    if readable.is_empty() {
        let Some(mut error) = blocking else {
            return Ok(result);
        };
        error["listResult"] = result;
        return Err(error);
    }
    let observed_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64);
    let mut entries = Vec::new();
    let mut next = serde_json::Map::new();
    let reads = in_parallel(&readable, |repository| {
        let login = viewers[&repository.host].as_str().unwrap_or_default();
        read(dir, payload, repository, login, observed_at)
    });
    for (repository, read) in readable.iter().zip(reads) {
        entries.extend(read.entries);
        errors.extend(read.error);
        if let Some(cursor) = read.next {
            next.insert(repository.key.clone(), json!(cursor));
        }
    }
    entries.sort_by(|left, right| right["updatedAt"].as_str().cmp(&left["updatedAt"].as_str()));
    result["truncated"] = json!(!next.is_empty());
    result["entries"] = json!(entries);
    result["errors"] = json!(errors);
    result["nextCursors"] = Value::Object(next);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_a_node_to_the_contract() {
        let repository = Repository {
            key: "github.com/o/r".into(),
            host: "github.com".into(),
            repository: "o/r".into(),
            project_id: "p".into(),
            project_title: "P".into(),
            kind: "github",
            browsable: true,
        };
        let node = json!({"number":4,"title":"t","url":"u","state":"OPEN","isDraft":false,
            "headRefName":"h","baseRefName":"b","updatedAt":"2026-01-02T00:00:00Z",
            "createdAt":"2026-01-01T00:00:00Z","mergeable":"CONFLICTING","reviewDecision":null,
            "author":{"login":"Ada","avatarUrl":"a","__typename":"User","name":"Ada L"},
            "labels":{"nodes":[{"name":"bug","color":"f00","description":null}]},
            "reviewRequests":{"nodes":[{"requestedReviewer":{"login":"me"}},{"requestedReviewer":{}}]}});
        let entry = entry(&node, &repository, "ME", 7);
        assert_eq!(entry["mergeability"], "conflicting");
        assert_eq!(entry["viewerReviewRequested"], true);
        assert_eq!(entry["author"]["name"], "Ada L");
        assert_eq!(entry["labels"][0]["name"], "bug");
        assert!(entry.get("reviewDecision").is_none());
        assert_eq!(entry["projectTitle"], "P");
        let own = json!({"number":5,"author":{"login":"me"},
            "reviewRequests":{"nodes":[{"requestedReviewer":{"login":"me"}}]}});
        assert_eq!(
            super::entry(&own, &repository, "me", 7)["viewerReviewRequested"],
            false
        );
    }
}
