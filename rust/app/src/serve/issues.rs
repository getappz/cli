//! Node's `issue/IssueService.ts` for GitHub, GitLab, Azure DevOps, Forgejo, GitCafe, TanStack Source, Linear and Jira: which repositories and
//! teams a project's issues come from, which project reads a given issue, and the reads on it.
use crate::forge_urls::{self, Forge};
use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;
use standalone::Standalone;
use std::collections::HashMap;
use std::path::Path;

pub(crate) mod azure;
mod details;
pub(crate) mod forgejo;
pub(crate) mod gitcafe;
pub(crate) mod gitlab;
pub(crate) mod jira;
pub(crate) mod linear;
mod list;
pub(crate) mod mcp;
pub(crate) mod rpc;
pub(crate) mod standalone;
pub(crate) mod tanstack;
mod templates;
pub(crate) mod trackers;

pub(crate) const TRACKER: &str = "github";

/// A refusal with the code Node's tool reports.
pub(crate) type Refusal = (&'static str, String);

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Binding {
    pub tracker: &'static str,
    pub host: String,
    /// Lower case repository path, as Node's repository identity spells it, or a Linear team key.
    pub scope: String,
    /// The standalone tracker account the scope is read with; `None` for the first.
    pub account: Option<String>,
}

#[derive(Debug, PartialEq)]
pub(crate) struct Target {
    pub tracker: &'static str,
    pub project_id: String,
    pub host: String,
    pub scope: String,
    pub key: String,
    /// The URL the caller handed over, when it named the issue that way.
    pub url: Option<String>,
    pub account: Option<String>,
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
    let mut host = parsed.host.clone();
    let (tracker, scope) = match parsed.forge? {
        Forge::GitHub => {
            let (_, repository) = super::pull_requests::parse_github_remote(remote)?;
            (TRACKER, repository.to_lowercase())
        }
        // GitLab nests projects in groups, so the whole path names one.
        Forge::GitLab if parsed.path.contains('/') => (gitlab::TRACKER, parsed.path),
        Forge::Azure => (azure::TRACKER, azure::scope_of(&parsed.path)?),
        // The server's HTTP port is part of which instance it is.
        Forge::Forgejo if parsed.path.contains('/') => {
            host = parsed.change_request_host();
            (forgejo::TRACKER, parsed.path)
        }
        Forge::GitCafe if parsed.path.contains('/') => (gitcafe::TRACKER, parsed.path),
        Forge::TanStack if crate::serve::desktop_providers::tanstack_source_enabled() => {
            (tanstack::TRACKER, tanstack::repository_path(&parsed.path)?)
        }
        _ => return None,
    };
    Some(Binding {
        tracker,
        host,
        scope,
        account: None,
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

/// The standalone tracker scopes each project is bound to in settings. A binding to a tracker
/// this server has no adapter for is listed in settings and reads nothing.
fn bound(db: &Connection) -> rusqlite::Result<HashMap<String, Vec<Binding>>> {
    let mut statement = db.prepare(
        "SELECT project_id,account_id,scope,additional_scopes,tracker FROM issue_tracker_bindings",
    )?;
    let rows = statement.query_map([], |row| {
        let additional: Vec<String> =
            serde_json::from_str(&row.get::<_, String>(3)?).unwrap_or_default();
        let account: Option<String> = row.get(1)?;
        let kind = Standalone::of(&row.get::<_, String>(4)?);
        let scopes = std::iter::once(row.get::<_, String>(2)?).chain(additional);
        let bindings = scopes.filter_map(|scope| {
            let kind = kind?;
            Some(Binding {
                tracker: kind.tracker(),
                host: kind.host().to_owned(),
                scope,
                account: account.clone(),
            })
        });
        Ok((row.get::<_, String>(0)?, bindings.collect()))
    })?;
    rows.collect()
}

/// The tracker bound in settings leads, as the one the user chose for the project.
fn project_bindings(
    bound: &HashMap<String, Vec<Binding>>,
    project: &str,
    root: &str,
) -> Vec<Binding> {
    let mut all = bound.get(project).cloned().unwrap_or_default();
    all.extend(git_bindings(root));
    all
}

fn git_bindings(root: &str) -> Vec<Binding> {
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
    let bound = bound(db)?;
    rows.map(|row| {
        row.map(|(id, root)| {
            let all = project_bindings(&bound, &id, &root);
            (id, all)
        })
    })
    .collect()
}

/// A git host's issue URL, as its tracker, host, scope and number.
fn parse_issue_url(value: &str) -> Option<(&'static str, String, String, u64)> {
    if let Some((host, scope, number)) = gitlab::parse_url(value) {
        return Some((gitlab::TRACKER, host, scope, number));
    }
    if let Some((host, scope, number)) = azure::parse_url(value) {
        return Some((azure::TRACKER, host, scope, number));
    }
    if let Some((host, scope, number)) = tanstack::parse_url(value) {
        return Some((tanstack::TRACKER, host, scope, number));
    }
    let url = url::Url::parse(value.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    let [owner, repository, "issues", number] = segments[..] else {
        return None;
    };
    Some((
        TRACKER,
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
    let (tracker, host, scope, number) = forgejo::claim(url, projects)
        .map(|(host, scope, number)| (forgejo::TRACKER, host, scope, number))
        .or_else(|| parse_issue_url(url))
        .ok_or_else(|| operation("This is not a recognised issue URL."))?;
    let pick = |matches: &dyn Fn(&Binding) -> bool| {
        let found = |(_, bindings): &&(String, Vec<Binding>)| {
            bindings.iter().any(|b| b.tracker == tracker && matches(b))
        };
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
        tracker,
        project_id: project_id.clone(),
        host,
        scope,
        key: number.to_string(),
        url: Some(url.to_owned()),
        account: None,
    })
}

/// The bindings of one live project, or none for a project that is gone.
fn bindings_of(db: &Connection, project: &str) -> rusqlite::Result<Vec<Binding>> {
    let root: Option<String> = db
        .query_row(
            "SELECT workspace_root FROM projection_projects
             WHERE project_id=?1 AND deleted_at IS NULL",
            [project],
            |row| row.get(0),
        )
        .optional()?;
    let Some(root) = root else {
        return Ok(Vec::new());
    };
    Ok(project_bindings(&bound(db)?, project, &root))
}

/// Where a project's checkout is, which `glab` runs in.
fn workspace_root(dir: &Path, project: &str) -> std::path::PathBuf {
    let root = crate::serve::shell::open(dir).ok().and_then(|db| {
        db.query_row(
            "SELECT workspace_root FROM projection_projects WHERE project_id=?1",
            [project],
            |row| row.get::<_, String>(0),
        )
        .ok()
    });
    root.map_or_else(|| dir.to_path_buf(), Into::into)
}

/// An issue as a trigger or a listing gave it, read through the project binding it came from.
pub(crate) fn target_of(db: &Connection, issue: &Value) -> Result<Target, Refusal> {
    let text = |key: &str| issue[key].as_str().map(str::trim).unwrap_or_default();
    let project = text("projectId");
    let bindings = bindings_of(db, project)
        .map_err(|_| operation("Could not read this environment's projects."))?;
    let binding = given(bindings, issue).ok_or_else(|| {
        (
            "IssueProjectNotFoundError",
            format!("Project {project} was not found or has no issue tracker."),
        )
    })?;
    Ok(Target {
        tracker: binding.tracker,
        project_id: project.to_owned(),
        host: binding.host,
        scope: binding.scope,
        key: text("key").to_owned(),
        url: None,
        account: binding.account,
    })
}

/// The binding a trigger's or listing's issue was read through, which may not be the default.
fn given(bindings: Vec<Binding>, issue: &Value) -> Option<Binding> {
    let text = |key: &str| issue[key].as_str().map(str::trim).unwrap_or_default();
    bindings.into_iter().find(|b| {
        b.tracker == text("tracker")
            && b.host.eq_ignore_ascii_case(text("host"))
            && b.scope.eq_ignore_ascii_case(text("scope"))
    })
}

/// The one a key's team prefix names, else the project's default.
fn for_key(bindings: Vec<Binding>, key: &str) -> Option<Binding> {
    let key = key.to_lowercase();
    let named = bindings
        .iter()
        .position(|b| key.starts_with(&format!("{}-", b.scope.to_lowercase())));
    bindings.into_iter().nth(named.unwrap_or(0))
}

/// The reference `url`, or `key` within `project_id`'s tracker, names.
pub(crate) fn resolve(
    dir: &Path,
    db: &Connection,
    args: &Value,
    project_id: &str,
) -> Result<Target, Refusal> {
    let failed = |_| operation("Could not read this environment's projects.");
    if let Some(url) = args["url"].as_str() {
        let projects = projects(db).map_err(failed)?;
        let Some(kind) = Standalone::ALL
            .into_iter()
            .find(|kind| kind.parse_url(url).is_some())
        else {
            return resolve_url(url, &projects, project_id);
        };
        let lenders: Vec<linear::Lender> = projects
            .iter()
            .flat_map(|(id, all)| {
                all.iter()
                    .filter(|b| b.tracker == kind.tracker())
                    .map(|b| linear::Lender {
                        project_id: id.clone(),
                        scope: b.scope.clone(),
                        account: b.account.clone(),
                    })
            })
            .collect();
        return linear::resolve_url(kind, url, &lenders, project_id, &|account, key| {
            kind.detail(&*kind.api(dir, account), key)
        });
    }
    let key = args["key"].as_str().ok_or_else(|| {
        (
            "IssueTargetIncompleteError",
            "Pass either url, or key (with projectId when not running inside a T3 thread)."
                .to_owned(),
        )
    })?;
    let binding =
        for_key(bindings_of(db, project_id).map_err(failed)?, key.trim()).ok_or_else(|| {
            (
                "IssueProjectNotFoundError",
                format!("Project {project_id} was not found or has no issue tracker."),
            )
        })?;
    Ok(Target {
        tracker: binding.tracker,
        project_id: project_id.to_owned(),
        host: binding.host,
        scope: binding.scope,
        key: key.trim().to_owned(),
        url: None,
        account: binding.account,
    })
}

/// Reading the issue proves it exists and names it for the thread's row.
pub(crate) fn read_metadata(dir: &Path, target: &Target) -> Result<Metadata, Refusal> {
    let missing = || operation(format!("Issue {} was not found.", target.key));
    let adapter = if let Some(kind) = Standalone::of(target.tracker) {
        let api = kind.api(dir, target.account.as_deref());
        Some(kind.detail(&*api, &target.key))
    } else if target.tracker == gitlab::TRACKER {
        let api = gitlab::api(&target.host, &workspace_root(dir, &target.project_id));
        Some(gitlab::detail(&api, &target.scope, &target.key))
    } else if target.tracker == azure::TRACKER {
        let api = azure::api(&workspace_root(dir, &target.project_id));
        let input = serde_json::json!({"key":target.key});
        Some(azure::run(
            "detail",
            &target.host,
            &target.scope,
            &input,
            &api,
        ))
    } else if target.tracker == forgejo::TRACKER {
        let cwd = workspace_root(dir, &target.project_id);
        let api = forgejo::api(&target.host, &target.scope, &cwd);
        Some(forgejo::detail(&api, &target.scope, &target.key))
    } else if target.tracker == gitcafe::TRACKER {
        let api = gitcafe::api(dir, &target.host);
        Some(gitcafe::detail(
            &api,
            &target.host,
            &target.scope,
            &target.key,
        ))
    } else if target.tracker == tanstack::TRACKER {
        let api = tanstack::api(dir, &target.host);
        Some(tanstack::detail(&api, &target.scope, &target.key))
    } else {
        None
    };
    if let Some(read) = adapter {
        let issue = read.map_err(|error| {
            if matches!(error.reason, "unauthenticated" | "missing-tool") {
                ("IssueUnavailableError", error.detail)
            } else {
                operation(error.detail)
            }
        })?;
        let text = |key: &str| issue[key].as_str().unwrap_or_default().to_owned();
        return Ok(Metadata {
            display_key: text("displayKey"),
            title: text("title"),
            url: text("url"),
        });
    }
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
            tracker: TRACKER,
            host: host.into(),
            scope: scope.into(),
            account: None,
        }
    }

    #[test]
    fn a_fork_tracks_its_upstream_first() {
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
        assert!(bindings(None, Some("git@bitbucket.org:me/repo.git")).is_empty());
        let gitlab = |scope: &str| Binding {
            tracker: gitlab::TRACKER,
            ..at("gitlab.example", scope)
        };
        assert_eq!(
            bindings(
                Some("git@gitlab.example:Group/Sub/App.git"),
                Some("https://gitlab.example/me/app")
            ),
            vec![gitlab("group/sub/app"), gitlab("me/app")]
        );
    }

    #[test]
    fn a_listed_issue_is_read_through_the_binding_it_came_from() {
        let fork = || vec![at("github.com", "org/repo"), at("github.com", "me/repo")];
        let issue = serde_json::json!({"tracker":TRACKER,"host":"GitHub.com","scope":"Me/Repo"});
        assert_eq!(given(fork(), &issue), Some(at("github.com", "me/repo")));
        let elsewhere = serde_json::json!({"tracker":TRACKER,"host":"github.com","scope":"x/y"});
        assert_eq!(given(fork(), &elsewhere), None);
    }

    #[test]
    fn an_azure_checkout_is_bound_to_its_project() {
        for remote in [
            "git@ssh.dev.azure.com:v3/Acme/Web/api",
            "https://acme.visualstudio.com/Web/_git/api",
        ] {
            let found = bindings(Some(remote), None);
            assert_eq!(
                (
                    found[0].tracker,
                    found[0].host.as_str(),
                    found[0].scope.as_str()
                ),
                (azure::TRACKER, "dev.azure.com", "acme/web")
            );
        }
    }

    #[test]
    fn a_gitlab_url_is_read_through_a_gitlab_project_on_its_host() {
        let projects = vec![
            ("hub".to_owned(), vec![at("gitlab.com", "g/sub/app")]),
            (
                "lab".to_owned(),
                vec![Binding {
                    tracker: gitlab::TRACKER,
                    ..at("gitlab.com", "g/sub/app")
                }],
            ),
        ];
        let read = |url: &str| {
            resolve_url(url, &projects, "hub").map(|t| (t.tracker, t.project_id, t.scope, t.key))
        };
        for url in [
            "https://gitlab.com/G/Sub/App/-/issues/7#note_1",
            "https://gitlab.com/g/sub/app/-/work_items/7",
            "https://gitlab.com/g/sub/app/-/issues/incident/7",
        ] {
            assert_eq!(
                read(url).unwrap(),
                (
                    gitlab::TRACKER,
                    "lab".into(),
                    "g/sub/app".into(),
                    "7".into()
                )
            );
        }
        assert!(read("https://gitlab.com/g/sub/app/-/merge_requests/7").is_err());
        assert!(read("https://gitlab.com/groups/g/sub/-/work_items/7").is_err());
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
