//! `issues.list`: one search per repository or team the live projects track, merged newest first.
use super::azure;
use super::forgejo;
use super::gitcafe;
use super::gitlab;
use super::rpc::{actor, capabilities, message, nodes, state, translate, trimmed};
use super::standalone::{Api, Failure, Standalone};
use super::tanstack;
use super::{Binding, TRACKER, bound, project_bindings, valid_scope};
use crate::serve::pull_requests;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

const DEFAULT_LIMIT: u64 = 50;
const CONCURRENCY: usize = 4;

struct Project {
    id: String,
    title: String,
    root: String,
    bindings: Vec<Binding>,
}

/// One GraphQL query on a binding's tracker: the query itself for GitHub, the operation's name
/// for Linear. The error is the wire error it becomes.
type Query<'a> = dyn Fn(&Binding, &str, Value) -> Result<Value, Value> + Sync + 'a;

fn projects(db: &rusqlite::Connection, input: &Value) -> rusqlite::Result<Vec<Project>> {
    let mut statement = db.prepare(
        "SELECT project_id,title,workspace_root FROM projection_projects
         WHERE deleted_at IS NULL ORDER BY created_at,project_id",
    )?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let excluded = input["excludeProjectIds"].as_array();
    let bound = bound(db)?;
    Ok(rows
        .into_iter()
        .filter(|(id, ..)| {
            input["projectId"]
                .as_str()
                .is_none_or(|wanted| wanted == id)
                && excluded.is_none_or(|all| !all.iter().any(|e| e == id.as_str()))
        })
        .map(|(id, title, root)| Project {
            bindings: project_bindings(&bound, &id, &root),
            id,
            title,
            root,
        })
        .collect())
}

pub(super) fn handle(dir: &Path, input: &Value) -> Result<Value, Value> {
    let projects = crate::serve::shell::open(dir)
        .ok()
        .and_then(|db| projects(&db, input).ok())
        .ok_or_else(|| {
            json!({"_tag":"IssueOperationError","operation":"listProjects",
                "detail":"The project list could not be read."})
        })?;
    Ok(list(&projects, input, &|binding, query, variables| {
        if let Some(kind) = Standalone::of(binding.tracker) {
            return kind.api(dir, binding.account.as_deref())(query, variables)
                .map_err(|error| error.wire(kind.tracker(), "list"));
        }
        let host = &binding.host;
        if [
            gitlab::TRACKER,
            azure::TRACKER,
            forgejo::TRACKER,
            gitcafe::TRACKER,
            tanstack::TRACKER,
        ]
        .contains(&binding.tracker)
        {
            let owner = projects.iter().find(|p| p.bindings.contains(binding));
            let cwd = owner.map_or(dir, |p| Path::new(&p.root));
            return if binding.tracker == azure::TRACKER {
                azure::api(cwd)(query, variables)
            } else if binding.tracker == forgejo::TRACKER {
                forgejo::api(host, &binding.scope, cwd)(query, variables)
            } else if binding.tracker == gitcafe::TRACKER {
                gitcafe::api(dir, host)(query, variables)
            } else if binding.tracker == tanstack::TRACKER {
                tanstack::api(dir, host)(query, variables)
            } else {
                gitlab::api(host, cwd)(query, variables)
            }
            .map_err(|error| error.wire(binding.tracker, "list"));
        }
        pull_requests::github_token(dir, host)
            .and_then(|token| pull_requests::github_graphql(host, &token, query, variables))
            .map_err(|error| translate("list", &error))
    }))
}

/// Node's `viewerKey`: accounts of one tracker share its host.
fn viewer_key(binding: &Binding) -> String {
    match &binding.account {
        None => binding.host.clone(),
        Some(account) => format!("{} {account}", binding.host),
    }
}

/// Node's `listCursorKey`, lower case so a scope keeps its cursor whoever spells it.
fn cursor_key(binding: &Binding) -> String {
    let scope = binding.scope.to_lowercase();
    match &binding.account {
        None => format!("{} {scope}", binding.host),
        Some(account) => format!("{} {account}/{scope}", binding.host),
    }
}

/// Runs a standalone adapter over the injected reads, keeping the wire error a read failed
/// with, which the adapter's own failure type cannot carry.
fn standalone<T>(
    binding: &Binding,
    query: &Query,
    run: impl FnOnce(&Api) -> Result<T, Failure>,
) -> Result<T, Value> {
    let refused = std::cell::RefCell::new(None);
    let api = |operation: &str, variables: Value| {
        query(binding, operation, variables).map_err(|error| {
            refused.replace(Some(error));
            Failure {
                reason: "failed",
                detail: String::new(),
                retry_at: None,
            }
        })
    };
    run(&api).map_err(|error| {
        refused
            .take()
            .unwrap_or_else(|| error.wire(binding.tracker, "list"))
    })
}

/// Source's two states are read at once, so its reads are shared across threads.
fn tanstack_page(
    binding: &Binding,
    input: &Value,
    viewer: Option<&str>,
    cursor: Option<&Value>,
    limit: u64,
    query: &Query,
) -> Result<(Vec<Value>, Value), Value> {
    let refused = std::sync::Mutex::new(None);
    let api = |path: &str, options: Value| {
        query(binding, path, options).map_err(|error| {
            if let Ok(mut refused) = refused.lock() {
                *refused = Some(error);
            }
            Failure {
                reason: "failed",
                detail: String::new(),
                retry_at: None,
            }
        })
    };
    tanstack::list(&api, &binding.scope, input, viewer, cursor, limit).map_err(|error| {
        let wire = refused.lock().ok().and_then(|mut refused| refused.take());
        wire.unwrap_or_else(|| error.wire(binding.tracker, "list"))
    })
}

fn viewer_of(binding: &Binding, query: &Query) -> Result<String, Value> {
    if let Some(kind) = Standalone::of(binding.tracker) {
        return standalone(binding, query, |api| kind.viewer(api));
    }
    if binding.tracker == gitlab::TRACKER {
        return standalone(binding, query, gitlab::viewer);
    }
    if binding.tracker == azure::TRACKER {
        return Ok(azure::VIEWER.to_owned());
    }
    if binding.tracker == forgejo::TRACKER {
        return standalone(binding, query, forgejo::viewer);
    }
    if binding.tracker == gitcafe::TRACKER {
        return standalone(binding, query, gitcafe::viewer);
    }
    if binding.tracker == tanstack::TRACKER {
        return standalone(binding, query, tanstack::viewer);
    }
    let data = query(binding, VIEWER, json!({}))?;
    Ok(data["viewer"]["login"]
        .as_str()
        .unwrap_or_default()
        .to_owned())
}

/// One scope's page as list entries, and the cursor after it.
fn page(
    binding: &Binding,
    input: &Value,
    viewer: Option<&str>,
    cursor: Option<&Value>,
    limit: u64,
    query: &Query,
) -> Result<(Vec<Value>, Value), Value> {
    if let Some(kind) = Standalone::of(binding.tracker) {
        return standalone(binding, query, |api| {
            kind.list(api, &binding.scope, input, viewer, cursor, limit)
        });
    }
    if binding.tracker == gitlab::TRACKER {
        return standalone(binding, query, |api| {
            gitlab::list(api, &binding.scope, input, viewer, cursor, limit)
        });
    }
    if binding.tracker == azure::TRACKER {
        return standalone(binding, query, |api| {
            azure::list(api, &binding.host, &binding.scope, input, cursor, limit)
        });
    }
    if binding.tracker == forgejo::TRACKER {
        return standalone(binding, query, |api| {
            forgejo::list(api, &binding.scope, input, viewer, cursor)
        });
    }
    if binding.tracker == gitcafe::TRACKER {
        return standalone(binding, query, |api| {
            gitcafe::list(api, &binding.host, &binding.scope, input, cursor, limit)
        });
    }
    if binding.tracker == tanstack::TRACKER {
        // Its two states are read at once, which the list's read closure cannot be shared for.
        return tanstack_page(binding, input, viewer, cursor, limit, query);
    }
    let variables = json!({"q":search(input, &binding.scope, viewer),
        "cursor":cursor,"rows":limit});
    let data = query(binding, SEARCH, variables)?;
    let found = &data["search"];
    let entries = nodes(found)
        .filter_map(|issue| {
            let number = issue["number"].as_u64()?;
            Some(json!({
                "key":number.to_string(),"displayKey":format!("#{number}"),
                "title":issue["title"],"url":issue["url"],"author":actor(&issue["author"]),
                "state":state(issue),
                "createdAt":issue["createdAt"],"updatedAt":issue["updatedAt"],
                "closedAt":trimmed(&issue["closedAt"]),
                "assignees":nodes(&issue["assignees"]).map(actor)
                    .filter(|a| !a.is_null()).collect::<Vec<_>>(),
                "labels":nodes(&issue["labels"]).filter_map(|label| Some(json!({
                    "name":trimmed(&label["name"])?,"color":trimmed(&label["color"])
                }))).collect::<Vec<_>>(),
                "commentCount":issue["comments"]["totalCount"].as_u64().unwrap_or(0),
            }))
        })
        .collect();
    let next = if found["pageInfo"]["hasNextPage"] == true {
        found["pageInfo"]["endCursor"].clone()
    } else {
        Value::Null
    };
    Ok((entries, next))
}

/// Quoted, so no character in it can start a qualifier of its own.
fn quoted(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

fn search(input: &Value, scope: &str, viewer: Option<&str>) -> String {
    let sort = if input["sort"] == "created" {
        "created"
    } else {
        "updated"
    };
    let mut terms = vec!["is:issue".to_owned(), format!("repo:{scope}")];
    if let Some(state @ ("open" | "closed")) = input["state"].as_str() {
        terms.push(format!("is:{state}"));
    }
    let qualifier = match input["involvement"].as_str() {
        Some("assigned") => Some("assignee"),
        Some("authored") => Some("author"),
        Some("mentioned") => Some("mentions"),
        _ => None,
    };
    if let (Some(qualifier), Some(viewer)) = (qualifier, viewer) {
        terms.push(format!("{qualifier}:{viewer}"));
    }
    for label in input["labels"].as_array().into_iter().flatten() {
        terms.extend(label.as_str().map(|l| format!("label:{}", quoted(l))));
    }
    terms.extend(
        input["assignee"]
            .as_str()
            .map(|a| format!("assignee:{}", quoted(a))),
    );
    terms.push(format!("sort:{sort}-desc"));
    terms.extend(
        input["query"]
            .as_str()
            .unwrap_or_default()
            .split_whitespace()
            .map(quoted),
    );
    terms.join(" ")
}

fn list(projects: &[Project], input: &Value, query: &Query) -> Value {
    let wanted_host = input["host"].as_str().map(|h| h.trim().to_lowercase());
    let limit = input["limit"]
        .as_u64()
        .unwrap_or(DEFAULT_LIMIT)
        .clamp(1, 100);
    let involved = input["involvement"].as_str().is_some_and(|i| i != "all");
    // Worktrees of one repository are separate projects; read each scope once.
    let mut scopes: Vec<(String, &Project, &Binding)> = Vec::new();
    let mut hosts: BTreeMap<&str, (&str, HashSet<&str>)> = BTreeMap::new();
    let mut accounts: HashMap<&str, HashSet<String>> = HashMap::new();
    for project in projects {
        for binding in &project.bindings {
            hosts
                .entry(&binding.host)
                .or_insert_with(|| (binding.tracker, HashSet::new()))
                .1
                .insert(&project.id);
            let key = cursor_key(binding);
            if wanted_host.as_ref().is_none_or(|h| *h == binding.host)
                && (binding.tracker != TRACKER || valid_scope(&binding.scope))
                && !scopes.iter().any(|(k, ..)| *k == key)
            {
                accounts
                    .entry(&binding.host)
                    .or_default()
                    .insert(viewer_key(binding));
                scopes.push((key, project, binding));
            }
        }
    }
    let mut viewers: HashMap<String, Result<String, Value>> = HashMap::new();
    if involved {
        for (.., binding) in &scopes {
            viewers
                .entry(viewer_key(binding))
                .or_insert_with(|| viewer_of(binding, query));
        }
    }
    let continuing = input["cursors"].as_object();
    let wanted: Vec<_> = scopes
        .iter()
        .filter(|(key, ..)| continuing.is_none_or(|c| c.contains_key(key)))
        .collect();
    let read = |(key, _, binding): &(String, &Project, &Binding)| {
        let viewer = match viewers.get(&viewer_key(binding)) {
            Some(Ok(viewer)) => Some(viewer.as_str()),
            Some(Err(error)) => return Err(error.clone()),
            None => None,
        };
        let cursor = continuing.and_then(|c| c.get(key));
        page(binding, input, viewer, cursor, limit, query)
    };
    let mut entries: Vec<Value> = Vec::new();
    let mut errors = Vec::new();
    let mut next = Map::new();
    let mut usable = HashSet::new();
    let mut unusable = HashMap::new();
    for chunk in wanted.chunks(CONCURRENCY) {
        let pages: Vec<_> = std::thread::scope(|threads| {
            let spawned: Vec<_> = chunk
                .iter()
                .map(|scope| threads.spawn(|| read(scope)))
                .collect();
            spawned
                .into_iter()
                .map(|thread| thread.join().unwrap_or_else(|_| Err(Value::Null)))
                .collect()
        });
        for ((key, project, binding), page) in chunk.iter().copied().zip(pages) {
            let (found, cursor) = match page {
                Ok(page) => page,
                Err(error) => {
                    if let Some(cursor) = continuing.and_then(|c| c.get(key)) {
                        next.insert(key.clone(), cursor.clone());
                    }
                    if error["_tag"] == "IssueUnavailableError" {
                        unusable.insert(viewer_key(binding), message(&error));
                    } else {
                        usable.insert(binding.host.as_str());
                    }
                    let title = if project.bindings.iter().any(|b| b.scope != binding.scope) {
                        format!("{} ({})", project.title, binding.scope)
                    } else {
                        project.title.clone()
                    };
                    errors.push(json!({"projectId":project.id,"projectTitle":title,
                        "message":message(&error)}));
                    continue;
                }
            };
            usable.insert(binding.host.as_str());
            for mut entry in found {
                entry["tracker"] = binding.tracker.into();
                entry["host"] = binding.host.clone().into();
                entry["scope"] = binding.scope.clone().into();
                entry["projectId"] = project.id.clone().into();
                entry["projectTitle"] = project.title.clone().into();
                entries.push(entry);
            }
            if !cursor.is_null() {
                next.insert(key.clone(), cursor);
            }
        }
    }
    let sort = if input["sort"] == "created" {
        "createdAt"
    } else {
        "updatedAt"
    };
    // Linear writes milliseconds and GitHub does not, so text order is not time order.
    let time = |entry: &Value| {
        entry[sort]
            .as_str()
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
            .map(|at| at.timestamp_millis())
    };
    entries.sort_by_key(|entry| std::cmp::Reverse(time(entry)));
    let trackers: Vec<Value> = hosts
        .iter()
        .map(|(host, (tracker, projects))| {
            // The host is unusable only when every account read failed for want of a credential.
            let details: Option<Vec<&String>> = accounts
                .get(host)
                .and_then(|all| all.iter().map(|account| unusable.get(account)).collect());
            let detail = details
                .filter(|_| !usable.contains(host))
                .and_then(|details| details.first().copied());
            let capabilities =
                Standalone::of(tracker).map_or_else(capabilities, Standalone::capabilities);
            json!({"tracker":tracker,"host":host,"projectCount":projects.len(),
                "capabilities":capabilities,"configured":detail.is_none(),"detail":detail})
        })
        .collect();
    let viewers: Map<String, Value> = viewers
        .into_iter()
        .filter_map(|(key, viewer)| Some((key, viewer.ok()?.into())))
        .collect();
    json!({"viewers":viewers,"trackers":trackers,"entries":entries,"errors":errors,
        "nextCursors":next,
        "scopes":scopes.iter().map(|(_, project, binding)| json!({"projectId":project.id,
            "tracker":binding.tracker,"host":binding.host,"scope":binding.scope}))
            .collect::<Vec<_>>()})
}

const VIEWER: &str = "query { viewer { login } }";

const SEARCH: &str = "query($q: String!, $cursor: String, $rows: Int!) {
  search(query: $q, type: ISSUE, first: $rows, after: $cursor) {
    pageInfo { hasNextPage endCursor }
    nodes { ... on Issue {
      number title url state stateReason createdAt updatedAt closedAt
      author { login avatarUrl ... on User { name } }
      assignees(first: 20) { nodes { login name avatarUrl } }
      labels(first: 20) { nodes { name color } }
      comments { totalCount }
    } }
  }
}";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::serve::issues::linear;

    fn project(id: &str, scope: &str) -> Project {
        Project {
            id: id.into(),
            title: id.into(),
            root: String::new(),
            bindings: vec![Binding {
                tracker: TRACKER,
                host: "github.com".into(),
                scope: scope.into(),
                account: None,
            }],
        }
    }

    #[test]
    fn reads_each_repository_once_and_merges_newest_first() {
        let projects = [
            project("a", "o/a"),
            project("worktree", "o/a"),
            project("b", "o/b"),
            project("broken", "o/broken"),
        ];
        let result = list(&projects, &json!({"state":"open"}), &|_, _, variables| {
            let q = variables["q"].as_str().unwrap();
            if q.contains("repo:o/broken") {
                return Err(json!({"_tag":"IssueOperationError","detail":"no"}));
            }
            let at = if q.contains("repo:o/a ") {
                "2026-01-01T00:00:00Z"
            } else {
                "2026-02-01T00:00:00Z"
            };
            Ok(json!({"search":{"nodes":[{"number":1,"updatedAt":at}],
                "pageInfo":{"hasNextPage":q.contains("repo:o/b"),"endCursor":"next"}}}))
        });
        let ids: Vec<_> = result["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["projectId"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["b", "a"]);
        assert_eq!(result["nextCursors"], json!({"github.com o/b":"next"}));
        assert_eq!(result["errors"][0]["projectId"], "broken");
        assert_eq!(result["trackers"][0]["projectCount"], 4);
        assert_eq!(result["trackers"][0]["configured"], true);
    }

    #[test]
    fn a_gitlab_project_is_listed_with_its_viewer() {
        let mut project = project("lab", "g/sub/app");
        project.bindings[0].tracker = gitlab::TRACKER;
        project.bindings[0].host = "gitlab.com".into();
        let input = json!({"state":"open","involvement":"authored"});
        let result = list(&[project], &input, &|_, path, _| {
            Ok(if path == "user" {
                json!({"username":"me"}).to_string().into()
            } else {
                assert!(path.contains("author_username=me"));
                json!([{"iid":3,"title":"t","web_url":"u","created_at":"2026-01-01T00:00:00Z",
                    "updated_at":"2026-01-01T00:00:00Z"}])
                .to_string()
                .into()
            })
        });
        assert_eq!(result["entries"][0]["tracker"], "gitlab");
        assert_eq!(result["entries"][0]["displayKey"], "#3");
        assert_eq!(result["viewers"]["gitlab.com"], "me");
        assert_eq!(result["trackers"][0]["configured"], true);
    }

    #[test]
    fn a_bound_team_is_listed_beside_the_repository_and_fails_on_its_own() {
        let mut both = project("a", "o/a");
        both.bindings.insert(
            0,
            Binding {
                tracker: linear::TRACKER,
                host: linear::HOST.into(),
                scope: "ENG".into(),
                account: Some("2".into()),
            },
        );
        let projects = [both];
        let read = |refuse: bool| {
            list(
                &projects,
                &json!({"involvement":"assigned"}),
                &|_, query, _| match query {
                    "T3Viewer" | "T3Issues" if refuse => Err(json!({
                        "_tag":"IssueUnavailableError","tracker":"linear","detail":"no key"})),
                    "T3Viewer" => Ok(json!({"viewer":{"displayName":"ada"}})),
                    "T3Issues" => Ok(json!({"issues":{"nodes":[{"identifier":"ENG-1",
                        "updatedAt":"2026-03-01T00:00:00.500Z","state":{"type":"started"}}],
                        "pageInfo":{"hasNextPage":true,"endCursor":"c"}}})),
                    VIEWER => Ok(json!({"viewer":{"login":"me"}})),
                    _ => Ok(json!({"search":{"nodes":[{"number":1,
                        "updatedAt":"2026-03-01T00:00:00Z"}]}})),
                },
            )
        };
        let result = read(false);
        assert_eq!(result["entries"][0]["key"], "ENG-1");
        assert_eq!(result["entries"][1]["tracker"], "github");
        assert_eq!(result["viewers"]["linear.app 2"], "ada");
        assert_eq!(result["nextCursors"], json!({"linear.app 2/eng":"c"}));
        let refused = read(true);
        assert_eq!(refused["errors"][0]["message"], "no key");
        assert_eq!(refused["errors"][0]["projectTitle"], "a (ENG)");
        assert_eq!(refused["entries"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn user_text_cannot_add_search_qualifiers() {
        let input = json!({"state":"all","involvement":"assigned","query":"repo:x/y \"q",
            "labels":["a b"]});
        assert_eq!(
            search(&input, "o/r", Some("me")),
            r#"is:issue repo:o/r assignee:me label:"a b" sort:updated-desc "repo:x/y" "\"q""#
        );
    }
}
