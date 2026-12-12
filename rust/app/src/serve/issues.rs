//! Node's `issue/IssueService.ts` for GitHub: which repositories a project's issues come from,
//! which project reads a given issue, and the reads on it. No other tracker is served here.
use crate::forge_urls::{self, Forge};
use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;
use std::path::Path;

mod list;
pub(crate) mod mcp;
pub(crate) mod rpc;
mod templates;
pub(crate) mod trackers;

pub(crate) const TRACKER: &str = "github";

/// A refusal with the code Node's tool reports.
pub(crate) type Refusal = (&'static str, String);

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Binding {
    pub host: String,
    /// Lower case `owner/repo`, as Node's repository identity spells it.
    pub scope: String,
}

#[derive(Debug, PartialEq)]
pub(crate) struct Target {
    pub project_id: String,
    pub host: String,
    pub scope: String,
    pub key: String,
    /// The URL the caller handed over, when it named the issue that way.
    pub url: Option<String>,
}

/// What a thread link records about the issue.
pub(crate) struct Metadata {
    pub display_key: String,
    pub title: String,
    pub url: String,
}

fn operation(detail: impl Into<String>) -> Refusal {
    ("IssueOperationError", detail.into())
}

/// The scope goes into a REST path, so it is held to what GitHub can name.
fn valid_scope(scope: &str) -> bool {
    let word = |s: &str, extra: &[u8]| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
    };
    scope.split_once('/').is_some_and(|(owner, name)| {
        word(owner, b"-") && word(name, b"-_.") && name != "." && name != ".."
    })
}

fn valid_number(key: &str) -> Option<u64> {
    key.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| key.parse().ok())?
        .filter(|n| (1..=i32::MAX as u64).contains(n))
}

fn binding(remote: &str) -> Option<Binding> {
    let parsed = forge_urls::parse_remote(remote)?;
    if parsed.forge != Some(Forge::GitHub) {
        return None;
    }
    let (_, repository) = super::pull_requests::parse_github_remote(remote)?;
    Some(Binding {
        host: parsed.host,
        scope: repository.to_lowercase(),
    })
}

/// The primary repository (`upstream`, else `origin`), then the fork `origin` names on that host.
fn bindings(upstream: Option<&str>, origin: Option<&str>) -> Vec<Binding> {
    let origin = origin.and_then(binding);
    let Some(primary) = upstream.and_then(binding) else {
        return origin.into_iter().collect();
    };
    let fork = origin.filter(|fork| fork.host == primary.host && fork.scope != primary.scope);
    std::iter::once(primary).chain(fork).collect()
}

fn project_bindings(root: &str) -> Vec<Binding> {
    let root = Path::new(root);
    bindings(
        super::git_vcs::remote_url(root, "upstream").as_deref(),
        super::git_vcs::origin_remote_url(root).as_deref(),
    )
}

/// Every live project with its bindings, oldest first.
fn projects(db: &Connection) -> rusqlite::Result<Vec<(String, Vec<Binding>)>> {
    let mut statement = db.prepare(
        "SELECT project_id,workspace_root FROM projection_projects
         WHERE deleted_at IS NULL ORDER BY created_at,project_id",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    rows.map(|row| row.map(|(id, root)| (id, project_bindings(&root))))
        .collect()
}

/// `https://host/owner/repo/issues/7`, as host, scope and number.
fn parse_issue_url(value: &str) -> Option<(String, String, u64)> {
    let url = url::Url::parse(value.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    let [owner, repository, "issues", number] = segments[..] else {
        return None;
    };
    Some((
        url.host_str()?.to_ascii_lowercase(),
        format!("{owner}/{repository}"),
        number.parse().ok().filter(|n| *n > 0)?,
    ))
}

/// Read through a checkout of the repository when there is one, else through any project on the
/// host; the caller's project wins a tie.
fn resolve_url(
    url: &str,
    projects: &[(String, Vec<Binding>)],
    preferred: &str,
) -> Result<Target, Refusal> {
    let (host, scope, number) =
        parse_issue_url(url).ok_or_else(|| operation("This is not a recognised issue URL."))?;
    let pick = |matches: &dyn Fn(&Binding) -> bool| {
        let found = |(_, bindings): &&(String, Vec<Binding>)| bindings.iter().any(matches);
        projects
            .iter()
            .filter(found)
            .find(|(id, _)| id == preferred)
            .or_else(|| projects.iter().find(found))
    };
    let own = pick(&|b| b.host == host && b.scope.eq_ignore_ascii_case(&scope));
    let (project_id, scope) = match own {
        Some((id, _)) => (id, scope.to_lowercase()),
        None => {
            let (id, _) = pick(&|b| b.host == host).ok_or_else(|| {
                operation(format!(
                    "No project in T3 Code is on {host}. Add any {host} project to read its issues."
                ))
            })?;
            (id, scope)
        }
    };
    Ok(Target {
        project_id: project_id.clone(),
        host,
        scope,
        key: number.to_string(),
        url: Some(url.to_owned()),
    })
}

/// The reference `url`, or `key` within `project_id`'s repository, names.
pub(crate) fn resolve(db: &Connection, args: &Value, project_id: &str) -> Result<Target, Refusal> {
    let failed = |_| operation("Could not read this environment's projects.");
    if let Some(url) = args["url"].as_str() {
        return resolve_url(url, &projects(db).map_err(failed)?, project_id);
    }
    let key = args["key"].as_str().ok_or_else(|| {
        (
            "IssueTargetIncompleteError",
            "Pass either url, or key (with projectId when not running inside a T3 thread)."
                .to_owned(),
        )
    })?;
    let binding = db
        .query_row(
            "SELECT workspace_root FROM projection_projects
             WHERE project_id=?1 AND deleted_at IS NULL",
            [project_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(failed)?
        .and_then(|root| project_bindings(&root).into_iter().next())
        .ok_or_else(|| {
            (
                "IssueProjectNotFoundError",
                format!("Project {project_id} was not found or has no issue tracker."),
            )
        })?;
    Ok(Target {
        project_id: project_id.to_owned(),
        host: binding.host,
        scope: binding.scope,
        key: key.trim().to_owned(),
        url: None,
    })
}

/// Reading the issue proves it exists and names it for the thread's row.
pub(crate) fn read_metadata(dir: &Path, target: &Target) -> Result<Metadata, Refusal> {
    let missing = || operation(format!("Issue {} was not found.", target.key));
    let number = valid_number(&target.key).ok_or_else(missing)?;
    if !valid_scope(&target.scope) {
        return Err(operation(
            "A repository was named that GitHub cannot address.",
        ));
    }
    let detail = |error: Value| {
        operation(
            error["detail"]
                .as_str()
                .unwrap_or("Could not read the issue."),
        )
    };
    let token = super::pull_requests::github_token(dir, &target.host).map_err(|error| {
        (
            "IssueUnavailableError",
            error["detail"]
                .as_str()
                .unwrap_or("This tracker has no working credentials.")
                .to_owned(),
        )
    })?;
    let issue = super::pull_requests::github_rest(
        "GET",
        &target.host,
        &token,
        &format!("/repos/{}/issues/{number}", target.scope),
        None,
    )
    .map_err(detail)?;
    // GitHub's issue endpoint answers for pull requests too.
    if !issue["pull_request"].is_null() {
        return Err(missing());
    }
    match (issue["title"].as_str(), issue["html_url"].as_str()) {
        (Some(title), Some(url)) => Ok(Metadata {
            display_key: format!("#{number}"),
            title: title.to_owned(),
            url: url.to_owned(),
        }),
        _ => Err(missing()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(host: &str, scope: &str) -> Binding {
        Binding {
            host: host.into(),
            scope: scope.into(),
        }
    }

    #[test]
    fn a_fork_tracks_its_upstream_first_and_only_github_counts() {
        assert_eq!(
            bindings(
                Some("git@github.com:Org/Repo.git"),
                Some("https://github.com/me/repo")
            ),
            vec![at("github.com", "org/repo"), at("github.com", "me/repo")]
        );
        assert_eq!(
            bindings(None, Some("ssh://git@github.com/me/repo.git")),
            vec![at("github.com", "me/repo")]
        );
        assert!(bindings(None, Some("git@gitlab.com:me/repo.git")).is_empty());
    }

    #[test]
    fn a_url_is_read_through_its_checkout_else_any_project_on_the_host() {
        let projects = vec![
            ("other".to_owned(), vec![at("github.com", "o/other")]),
            ("own".to_owned(), vec![at("github.com", "o/repo")]),
        ];
        let read = |url: &str, preferred: &str| {
            resolve_url(url, &projects, preferred).map(|t| (t.project_id, t.scope, t.key))
        };
        assert_eq!(
            read("https://github.com/O/Repo/issues/7", "other").unwrap(),
            ("own".into(), "o/repo".into(), "7".into())
        );
        assert_eq!(
            read("https://github.com/x/y/issues/3#issuecomment-1", "own").unwrap(),
            ("own".into(), "x/y".into(), "3".into())
        );
        assert!(read("https://github.com/o/repo/pull/7", "own").is_err());
        assert!(read("https://ghe.example/o/repo/issues/7", "own").is_err());
    }
}
