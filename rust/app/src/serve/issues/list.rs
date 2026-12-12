//! `issues.list`: one search per repository the live projects track, merged newest first.
use super::rpc::{actor, capabilities, message, nodes, state, translate, trimmed};
use super::{Binding, TRACKER, project_bindings, valid_scope};
use crate::serve::pull_requests;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

const DEFAULT_LIMIT: u64 = 50;
const CONCURRENCY: usize = 4;

struct Project {
    id: String,
    title: String,
    bindings: Vec<Binding>,
}

/// A GraphQL query on one host; the error is the wire error it becomes.
type Query<'a> = dyn Fn(&str, &str, Value) -> Result<Value, Value> + Sync + 'a;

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
    Ok(rows
        .into_iter()
        .filter(|(id, ..)| {
            input["projectId"]
                .as_str()
                .is_none_or(|wanted| wanted == id)
                && excluded.is_none_or(|all| !all.iter().any(|e| e == id.as_str()))
        })
        .map(|(id, title, root)| Project {
            id,
            title,
            bindings: project_bindings(&root),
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
    Ok(list(&projects, input, &|host, query, variables| {
        pull_requests::github_token(dir, host)
            .and_then(|token| pull_requests::github_graphql(host, &token, query, variables))
            .map_err(|error| translate("list", &error))
    }))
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
    // Worktrees of one repository are separate projects; read each repository once.
    let mut scopes: Vec<(String, &Project, &Binding)> = Vec::new();
    let mut hosts: BTreeMap<&str, HashSet<&str>> = BTreeMap::new();
    for project in projects {
        for binding in &project.bindings {
            hosts.entry(&binding.host).or_default().insert(&project.id);
            let key = format!("{} {}", binding.host, binding.scope);
            if wanted_host.as_ref().is_none_or(|h| *h == binding.host)
                && valid_scope(&binding.scope)
                && !scopes.iter().any(|(k, ..)| *k == key)
            {
                scopes.push((key, project, binding));
            }
        }
    }
    let mut viewers: HashMap<&str, Result<String, Value>> = HashMap::new();
    if involved {
        for (.., binding) in &scopes {
            viewers.entry(&binding.host).or_insert_with(|| {
                let data = query(&binding.host, VIEWER, json!({}))?;
                Ok(data["viewer"]["login"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned())
            });
        }
    }
    let continuing = input["cursors"].as_object();
    let wanted: Vec<_> = scopes
        .iter()
        .filter(|(key, ..)| continuing.is_none_or(|c| c.contains_key(key)))
        .collect();
    let read = |(key, _, binding): &(String, &Project, &Binding)| {
        let viewer = match viewers.get(binding.host.as_str()) {
            Some(Ok(viewer)) => Some(viewer.as_str()),
            Some(Err(error)) => return Err(error.clone()),
            None => None,
        };
        let variables = json!({"q":search(input, &binding.scope, viewer),
            "cursor":continuing.and_then(|c| c.get(key)),"rows":limit});
        query(&binding.host, SEARCH, variables)
    };
    let mut entries = Vec::new();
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
            let data = match page {
                Ok(data) => data,
                Err(error) => {
                    if let Some(cursor) = continuing.and_then(|c| c.get(key)) {
                        next.insert(key.clone(), cursor.clone());
                    }
                    if error["_tag"] == "IssueUnavailableError" {
                        unusable.insert(binding.host.as_str(), message(&error));
                    } else {
                        usable.insert(binding.host.as_str());
                    }
                    let title = if project.bindings.len() > 1 {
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
            let found = &data["search"];
            for issue in nodes(found) {
                let Some(number) = issue["number"].as_u64() else {
                    continue;
                };
                entries.push(json!({
                    "tracker":TRACKER,"host":binding.host,"scope":binding.scope,
                    "projectId":project.id,"projectTitle":project.title,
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
                }));
            }
            if found["pageInfo"]["hasNextPage"] == true {
                next.insert(key.clone(), found["pageInfo"]["endCursor"].clone());
            }
        }
    }
    let sort = if input["sort"] == "created" {
        "createdAt"
    } else {
        "updatedAt"
    };
    // GitHub writes every timestamp in one UTC shape, so text order is time order.
    entries.sort_by(|a, b| b[sort].as_str().cmp(&a[sort].as_str()));
    let trackers: Vec<Value> = hosts
        .iter()
        .map(|(host, projects)| {
            let detail = unusable.get(host).filter(|_| !usable.contains(host));
            json!({"tracker":TRACKER,"host":host,"projectCount":projects.len(),
                "capabilities":capabilities(),"configured":detail.is_none(),"detail":detail})
        })
        .collect();
    let viewers: Map<String, Value> = viewers
        .into_iter()
        .filter_map(|(host, viewer)| Some((host.to_owned(), viewer.ok()?.into())))
        .collect();
    json!({"viewers":viewers,"trackers":trackers,"entries":entries,"errors":errors,
        "nextCursors":next,
        "scopes":scopes.iter().map(|(_, project, binding)| json!({"projectId":project.id,
            "tracker":TRACKER,"host":binding.host,"scope":binding.scope})).collect::<Vec<_>>()})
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

    fn project(id: &str, scope: &str) -> Project {
        Project {
            id: id.into(),
            title: id.into(),
            bindings: vec![Binding {
                host: "github.com".into(),
                scope: scope.into(),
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
                "2026-01-01"
            } else {
                "2026-02-01"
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
    fn user_text_cannot_add_search_qualifiers() {
        let input = json!({"state":"all","involvement":"assigned","query":"repo:x/y \"q",
            "labels":["a b"]});
        assert_eq!(
            search(&input, "o/r", Some("me")),
            r#"is:issue repo:o/r assignee:me label:"a b" sort:updated-desc "repo:x/y" "\"q""#
        );
    }
}
