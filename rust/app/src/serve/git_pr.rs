//! The `pr` half of VCS status: which head `GitManager` looks up for a branch, and which pull
//! request on it the status reports, on every forge Node reads.

mod forges;
mod hosted;

use super::git_vcs::{git_cmd, git_read_cancelled, remote_url};
use super::pull_requests::{github_graphql, github_read, github_token_with_cancel};
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use std::{
    cmp::Reverse,
    collections::HashMap,
    path::Path,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

const OPEN_TTL: Duration = Duration::from_secs(60);
const NO_OPEN_TTL: Duration = Duration::from_secs(5 * 60);
const FAILURE_BASE_TTL: Duration = Duration::from_secs(20);
const FAILURE_MAX_TTL: Duration = Duration::from_secs(15 * 60);
const CAPACITY: usize = 512;
const PAGE: usize = 100;

const QUERY: &str = "query($owner: String!, $name: String!, $head: String!, $states: [PullRequestState!]) {
  repository(owner: $owner, name: $name) {
    pullRequests(headRefName: $head, states: $states, first: 100, orderBy: { field: CREATED_AT, direction: DESC }) {
      nodes {
        number title url baseRefName headRefName headRefOid state isDraft mergedAt updatedAt
        isCrossRepository headRepository { nameWithOwner } headRepositoryOwner { login }
      }
    }
  }
}";

#[derive(Clone, Default)]
struct Found {
    /// The status's `pr`, or null.
    pr: Value,
    head_sha: Option<String>,
}

struct Entry {
    found: Found,
    expires: Instant,
    failures: u32,
    loading: Option<Arc<()>>,
    /// Git actions seen; a lookup that started before one does not outlive it.
    actions: u32,
}

#[derive(Default)]
struct Cache {
    entries: HashMap<String, Entry>,
    demand: HashMap<String, usize>,
}

static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Default::default);

pub(in crate::serve) struct Demand(String);

pub(in crate::serve) fn retain(cwd: &Path) -> Demand {
    let folder = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_owned());
    let folder = folder.to_string_lossy().into_owned();
    if let Ok(mut cache) = CACHE.lock() {
        *cache.demand.entry(folder.clone()).or_default() += 1;
    }
    Demand(folder)
}

impl Drop for Demand {
    fn drop(&mut self) {
        let Ok(mut cache) = CACHE.lock() else { return };
        let Some(count) = cache.demand.get_mut(&self.0) else {
            return;
        };
        *count -= 1;
        if *count != 0 {
            return;
        }
        cache.demand.remove(&self.0);
        for (key, entry) in &mut cache.entries {
            if key.split('\0').next() == Some(self.0.as_str()) {
                // Detached workers may finish, but no longer own publication or failure backoff.
                entry.loading = None;
            }
        }
    }
}

fn output(cwd: &Path, args: &[&str]) -> Option<String> {
    let (0, out, _) = git_cmd(cwd, args).ok()? else {
        return None;
    };
    Some(out.trim().to_owned()).filter(|out| !out.is_empty())
}

#[derive(Clone)]
struct Lookup {
    branch: String,
    upstream: Option<String>,
    default: Option<String>,
}

/// Where saved host tokens are read from.
pub(super) fn configure(dir: &Path) {
    hosted::configure(dir);
}

/// Fills `status.pr`. A `fresh` read asks the forge now; a stream takes what is cached and reads
/// again once a background lookup has changed it.
pub(super) fn apply(cwd: &Path, status: &mut Value, default: Option<String>, fresh: bool) {
    let Some(branch) = status["refName"].as_str().map(str::to_owned) else {
        return;
    };
    if status["hasPrimaryRemote"] != true {
        return;
    }
    let folder = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_owned());
    let cwd = folder.as_path();
    let lookup = Lookup {
        branch,
        upstream: output(
            cwd,
            &[
                "rev-parse",
                "--abbrev-ref",
                "--symbolic-full-name",
                "@{upstream}",
            ],
        ),
        default,
    };
    let key = [
        &cwd.to_string_lossy(),
        lookup.branch.as_str(),
        lookup.upstream.as_deref().unwrap_or(""),
        lookup.default.as_deref().unwrap_or(""),
    ]
    .join("\0");
    let found = if fresh {
        load(cwd, &lookup, &key)
    } else {
        cached(cwd, &lookup, &key)
    };
    // Squash and rebase merges land new commits, so HEAD never becomes reachable from the base.
    let base = found.pr["baseRef"].as_str().unwrap_or("");
    let shipped = found.pr["state"] == "merged"
        && lookup.default.as_deref().map_or_else(
            || base == "main" || base == "master",
            |default| base == default,
        )
        && found.head_sha.is_some()
        && found.head_sha == output(cwd, &["rev-parse", "HEAD"]);
    if shipped {
        status["aheadOfDefaultCount"] = 0.into();
        if status["hasUpstream"] != true {
            status["aheadCount"] = 0.into();
        }
    }
    status["pr"] = found.pr;
}

fn cached(cwd: &Path, lookup: &Lookup, key: &str) -> Found {
    let Ok(mut cache) = CACHE.lock() else {
        return Found::default();
    };
    let wanted = cache
        .demand
        .contains_key(&cwd.to_string_lossy().into_owned());
    if cache.entries.len() >= CAPACITY && !cache.entries.contains_key(key) {
        cache.entries.retain(|_, entry| entry.loading.is_some());
    }
    let entry = cache
        .entries
        .entry(key.to_owned())
        .or_insert_with(empty_entry);
    if wanted && entry.loading.is_none() && entry.expires <= Instant::now() {
        let owner = Arc::new(());
        entry.loading = Some(owner.clone());
        let seen = entry.actions;
        let (cwd, lookup, key) = (cwd.to_owned(), lookup.clone(), key.to_owned());
        let held = entry.found.pr.clone();
        std::thread::spawn(move || {
            let read = find_with_cancel(&cwd, &lookup, &|| !owns_load(&key, &owner));
            if complete(&key, &owner, seen, read).pr != held {
                super::socket::repository_changed();
            }
        });
    }
    entry.found.clone()
}

fn owns_load(key: &str, owner: &Arc<()>) -> bool {
    CACHE.lock().is_ok_and(|cache| {
        cache.entries.get(key).is_some_and(|entry| {
            entry
                .loading
                .as_ref()
                .is_some_and(|active| Arc::ptr_eq(active, owner))
        })
    })
}

fn empty_entry() -> Entry {
    Entry {
        found: Found::default(),
        expires: Instant::now(),
        failures: 0,
        loading: None,
        actions: 0,
    }
}

/// A git action ran in `cwd`: the next read asks again. Readers keep the old answer until then.
pub(super) fn forget(cwd: &str) {
    let folder = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.into());
    let cwd = folder.to_string_lossy();
    let Ok(mut cache) = CACHE.lock() else {
        return;
    };
    let now = Instant::now();
    for (key, entry) in cache.entries.iter_mut() {
        if key.split('\0').next() == Some(cwd.as_ref()) {
            entry.expires = now;
            entry.actions = entry.actions.wrapping_add(1);
        }
    }
}

/// Looks the pull request up and caches it. A failure keeps what was last known and backs off.
fn load(cwd: &Path, lookup: &Lookup, key: &str) -> Found {
    let _demand = retain(cwd);
    let owner = Arc::new(());
    let seen = {
        let Ok(mut cache) = CACHE.lock() else {
            return find(cwd, lookup).unwrap_or_default();
        };
        let entry = cache
            .entries
            .entry(key.to_owned())
            .or_insert_with(empty_entry);
        entry.loading = Some(owner.clone());
        entry.actions
    };
    complete(key, &owner, seen, find(cwd, lookup))
}

fn complete(key: &str, owner: &Arc<()>, seen: u32, read: Result<Found, String>) -> Found {
    let Ok(mut cache) = CACHE.lock() else {
        return read.unwrap_or_default();
    };
    let Some(entry) = cache.entries.get(key) else {
        return read.unwrap_or_default();
    };
    if !entry
        .loading
        .as_ref()
        .is_some_and(|active| Arc::ptr_eq(active, owner))
    {
        return entry.found.clone();
    }
    let held = cache.entries.remove(key);
    let actions = held.as_ref().map_or(0, |entry| entry.actions);
    let (found, ttl, failures) = match read {
        Ok(found) => {
            let ttl = if found.pr["state"] == "open" {
                OPEN_TTL
            } else {
                NO_OPEN_TTL
            };
            (found, ttl, 0)
        }
        Err(error) => {
            eprintln!("PR lookup failed: {error}");
            let failures = held.as_ref().map_or(0, |entry| entry.failures) + 1;
            let ttl = FAILURE_BASE_TTL
                .saturating_mul(1 << (failures - 1).min(16))
                .min(FAILURE_MAX_TTL);
            (
                held.map(|entry| entry.found).unwrap_or_default(),
                ttl,
                failures,
            )
        }
    };
    cache.entries.insert(
        key.to_owned(),
        Entry {
            found: found.clone(),
            expires: Instant::now() + if actions == seen { ttl } else { Duration::ZERO },
            failures,
            loading: None,
            actions,
        },
    );
    found
}

/// Node's `branchPullRequest` for storage cleanup: asked now, never from the cache, with the
/// head commit. Null when the branch has none.
pub(super) fn branch_pull_request(
    cwd: &Path,
    branch: &str,
    default: &str,
) -> Result<Value, String> {
    let upstream = format!("{branch}@{{upstream}}");
    let lookup = Lookup {
        branch: branch.to_owned(),
        upstream: output(
            cwd,
            &[
                "rev-parse",
                "--abbrev-ref",
                "--symbolic-full-name",
                &upstream,
            ],
        ),
        default: Some(default.to_owned()),
    };
    let Found { mut pr, head_sha } = find(cwd, &lookup)?;
    if let Some(head) = head_sha {
        pr["headSha"] = head.into();
    }
    Ok(pr)
}

/// A remote URL as `host`, the repository path and whether it goes over SSH.
fn split_remote(url: &str) -> Option<(String, String, bool)> {
    let (authority, path, ssh) = match url.split_once("://") {
        Some((scheme, rest)) => {
            let (authority, path) = rest.split_once('/')?;
            (authority, path, scheme.eq_ignore_ascii_case("ssh"))
        }
        None => {
            let (authority, path) = url.split_once(':')?;
            if authority.len() < 2 || authority.contains(['/', '\\']) {
                return None;
            }
            (authority, path, true)
        }
    };
    let host = authority.rsplit('@').next()?.to_ascii_lowercase();
    // An SSH port is not part of the API's address.
    let host = match host.split_once(':') {
        Some((name, _)) if ssh => name.to_owned(),
        _ => host,
    };
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    (!host.is_empty() && !path.is_empty()).then(|| (host, path.to_owned(), ssh))
}

/// The GitHub API host behind a remote, or `None` for another forge.
fn api_host(url: &str) -> Option<String> {
    let (host, _, ssh) = split_remote(url)?;
    if ssh {
        // SSH aliases such as `github-work` or `github.com-work` use github.com's API.
        if host.starts_with("github.com-") || (!host.contains('.') && host.contains("github")) {
            return Some("github.com".to_owned());
        }
    }
    // The status read before this has asked `gh` about an unknown host.
    (super::forge_probe::known(url)?["kind"] == "github").then_some(host)
}

#[derive(Clone, PartialEq, Debug)]
struct Repository {
    host: String,
    owner: String,
    name: String,
}

fn repository(host: &str, path: &str) -> Option<Repository> {
    let (owner, name) = path.split_once('/')?;
    (!owner.is_empty() && !name.is_empty() && !name.contains('/')).then(|| Repository {
        host: host.to_owned(),
        owner: owner.to_owned(),
        name: name.to_owned(),
    })
}

/// gh's pick among the fetch remotes: the one `gh repo set-default` marked, else `upstream`,
/// `github`, `origin`, then the first.
fn base_repository(remotes: &[(String, String)], resolved: &str) -> Option<Repository> {
    let hosted: Vec<(&str, String, &str)> = remotes
        .iter()
        .filter_map(|(name, url)| Some((name.as_str(), api_host(url)?, url.as_str())))
        .collect();
    let host = &hosted
        .iter()
        .find(|(name, _, _)| *name == "origin")
        .or_else(|| hosted.first())?
        .1;
    let mut candidates: Vec<(&str, Repository)> = hosted
        .iter()
        .filter(|(_, other, _)| other == host)
        .filter_map(|(name, _, url)| Some((*name, repository(host, &split_remote(url)?.1)?)))
        .collect();
    for line in resolved.lines() {
        let Some((key, value)) = line.split_once(' ') else {
            continue;
        };
        let marked = candidates
            .iter()
            .find(|(name, _)| key == format!("remote.{name}.gh-resolved"));
        if let Some((_, found)) = marked {
            return if value == "base" {
                Some(found.clone())
            } else {
                repository(host, value)
            };
        }
    }
    candidates.sort_by_key(|(name, _)| {
        ["upstream", "github", "origin"]
            .iter()
            .position(|ranked| name.eq_ignore_ascii_case(ranked))
            .unwrap_or(3)
    });
    candidates.into_iter().next().map(|(_, found)| found)
}

/// The head a branch's pull request would come from.
#[derive(Debug, Default)]
struct Head {
    branch: String,
    remote: Option<String>,
    /// The head repository as `owner/name`, lowercased.
    repository: Option<String>,
    cross: bool,
}

impl Head {
    fn owner(&self) -> Option<&str> {
        self.repository.as_deref()?.split('/').next()
    }
}

struct Checkout<'a> {
    cwd: &'a Path,
    remotes: Vec<(String, String)>,
    /// The repository a GitHub checkout's pull requests go to.
    target: Option<Repository>,
}

impl Checkout<'_> {
    fn config_with_cancel(
        &self,
        key: &str,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<String>, String> {
        self.output_with_cancel(&["config", "--get", key], cancelled)
    }

    fn output_with_cancel(
        &self,
        args: &[&str],
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<String>, String> {
        match git_read_cancelled(self.cwd, args, cancelled) {
            Ok(output) if output.status.success() => {
                let out = String::from_utf8_lossy(&output.stdout);
                Ok(Some(out.trim().to_owned()).filter(|out| !out.is_empty()))
            }
            _ if cancelled() => Err("git command canceled".into()),
            _ => Ok(None),
        }
    }

    fn path_of(
        &self,
        remote: &str,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<String>, String> {
        Ok(self
            .output_with_cancel(&["remote", "get-url", remote], cancelled)?
            .and_then(|url| split_remote(&url))
            .map(|(_, path, _)| path.to_ascii_lowercase()))
    }

    fn head(&self, branch: &str, upstream: Option<&str>, remote: Option<&str>) -> Head {
        self.head_with_cancel(branch, upstream, remote, &|| false)
            .expect("uncanceled head read")
    }

    fn head_with_cancel(
        &self,
        branch: &str,
        upstream: Option<&str>,
        remote: Option<&str>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Head, String> {
        let configured = match remote {
            Some(remote) => Some(remote.to_owned()),
            None => self.config_with_cancel(&format!("branch.{branch}.remote"), cancelled)?,
        };
        let local = configured.as_deref() == Some(".");
        let remote = configured.filter(|name| name != ".");
        let head_branch = upstream
            .filter(|_| !local)
            .and_then(|upstream| match &remote {
                Some(remote) => upstream.strip_prefix(&format!("{remote}/")),
                None => upstream.split_once('/').map(|(_, rest)| rest),
            })
            .unwrap_or(branch);
        let repository = remote
            .as_deref()
            .map(|name| self.path_of(name, cancelled))
            .transpose()?
            .flatten();
        let origin = self.path_of("origin", cancelled)?;
        let remote_url = remote
            .as_deref()
            .filter(|_| self.target.is_some())
            .map(|name| self.output_with_cancel(&["remote", "get-url", name], cancelled))
            .transpose()?
            .flatten();
        // Only GitHub can open a pull request somewhere else than the remote a branch is on.
        let targets = self.target.as_ref().is_none_or(|target| {
            let target = format!("{}/{}", target.owner, target.name).to_ascii_lowercase();
            remote_url
                .as_deref()
                .filter(|url| api_host(url).is_some())
                .is_none_or(|_| repository.as_deref() == Some(target.as_str()))
        });
        let other = remote.as_deref().is_some_and(|name| name != "origin");
        // With one remote and no origin, a branch on it is not a fork.
        let only = other && origin.is_none() && self.remotes.len() == 1 && targets;
        let differs = match (&repository, &origin) {
            (Some(repository), Some(origin)) => repository != origin,
            _ => other && !only && repository.is_some(),
        };
        let cross = differs || (remote.is_some() && !only && repository.is_some() && !targets);
        Ok(Head {
            branch: head_branch.to_owned(),
            remote,
            repository,
            cross,
        })
    }

    /// The remote carrying a branch of this name, preferring `preferred`, then origin.
    fn tracking_remote(
        &self,
        branch: &str,
        preferred: Option<&str>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<String>, String> {
        let mut matching = Vec::new();
        for (name, _) in &self.remotes {
            let reference = format!("refs/remotes/{name}/{branch}");
            if self
                .output_with_cancel(
                    &["for-each-ref", "--format=%(refname)", &reference],
                    cancelled,
                )?
                .is_some_and(|refs| refs.lines().any(|line| line == reference))
            {
                matching.push(name.as_str());
            }
        }
        Ok(preferred
            .filter(|name| matching.contains(name))
            .or_else(|| matching.contains(&"origin").then_some("origin"))
            .or_else(|| matching.first().copied())
            .map(str::to_owned))
    }

    /// The one remote a branch without an upstream was evidently pushed to.
    fn published_remote(
        &self,
        branch: &str,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<String>, String> {
        let commit = |reference: &str| {
            self.output_with_cancel(&["rev-parse", "--verify", "--quiet", reference], cancelled)
        };
        let Some(local) = commit(&format!("refs/heads/{branch}"))? else {
            return Ok(None);
        };
        let mut pushed = Vec::new();
        for (name, _) in &self.remotes {
            if let Some(oid) = commit(&format!("refs/remotes/{name}/{branch}"))? {
                pushed.push((name.as_str(), oid));
            }
        }
        let exact: Vec<&str> = pushed
            .iter()
            .filter(|(_, oid)| *oid == local)
            .map(|(name, _)| *name)
            .collect();
        let found = if exact.is_empty() {
            let mut behind = Vec::new();
            for (name, oid) in &pushed {
                let code = git_read_cancelled(
                    self.cwd,
                    &["merge-base", "--is-ancestor", oid, &local],
                    cancelled,
                )
                .ok()
                .and_then(|output| output.status.code());
                match code {
                    Some(0) => behind.push(*name),
                    Some(1) => {}
                    _ if cancelled() => return Err("git command canceled".into()),
                    _ => return Ok(None),
                }
            }
            behind
        } else {
            exact
        };
        Ok(match found[..] {
            [name] => Some(name.to_owned()),
            _ => None,
        })
    }

    /// The head to look up, or `None` when the branch cannot have a pull request of its own.
    fn lookup_head(
        &self,
        lookup: &Lookup,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<Head>, String> {
        let branch = lookup.branch.as_str();
        let head = self.head_with_cancel(branch, lookup.upstream.as_deref(), None, cancelled)?;
        if (lookup.upstream.is_none() || head.remote.is_none())
            && let Some(remote) = self.published_remote(branch, cancelled)?
            && head.remote.as_deref() != Some(remote.as_str())
        {
            return self
                .head_with_cancel(branch, None, Some(&remote), cancelled)
                .map(Some);
        }
        let tracks_fork = head.cross
            && (head.remote.as_deref() != Some("origin") || is_pull_request_branch(branch));
        if head.branch == branch || tracks_fork {
            return Ok(Some(head));
        }
        let default = lookup.default.as_deref();
        let upstream_is_base = default == Some(head.branch.as_str())
            || (default.is_none() && matches!(head.branch.as_str(), "main" | "master"))
            || match self
                .config_with_cancel(&format!("branch.{branch}.t3-merge-base"), cancelled)?
            {
                Some(base) => Some(base),
                None => {
                    self.config_with_cancel(&format!("branch.{branch}.gh-merge-base"), cancelled)?
                }
            }
            .is_some_and(|base| base == head.branch);
        if !upstream_is_base {
            return Ok(Some(head));
        }
        let Some(remote) = self.tracking_remote(branch, head.remote.as_deref(), cancelled)? else {
            return Ok(None);
        };
        self.head_with_cancel(branch, None, Some(&remote), cancelled)
            .map(Some)
    }

    /// A branch never pushed, in a repository that does track remotes.
    fn unpublished(
        &self,
        local: &str,
        head: &Head,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<bool, String> {
        let remote = self.config_with_cancel(&format!("branch.{local}.remote"), cancelled)?;
        if remote.is_some_and(|remote| remote != ".")
            && self
                .config_with_cancel(&format!("branch.{local}.merge"), cancelled)?
                .is_some()
        {
            return Ok(false);
        }
        Ok(self
            .output_with_cancel(&["for-each-ref", "--count=1", "refs/remotes"], cancelled)?
            .is_some()
            && self
                .tracking_remote(&head.branch, None, cancelled)?
                .is_none())
    }
}

/// The local names a fork pull request's worktree gets: `t3code/pr-<n>/...`.
fn is_pull_request_branch(branch: &str) -> bool {
    branch
        .strip_prefix("t3code/pr-")
        .or_else(|| branch.strip_prefix("t3code-pr-"))
        .is_some_and(|rest| {
            let digits = rest.chars().take_while(char::is_ascii_digit).count();
            digits > 0 && matches!(rest.as_bytes().get(digits), Some(b'/' | b'-'))
        })
}

struct Candidate {
    number: u64,
    head: String,
    repository: Option<String>,
    owner: Option<String>,
    cross: Option<bool>,
    state: &'static str,
    updated: Option<DateTime<Utc>>,
    pr: Value,
    head_sha: Option<String>,
}

/// One pull request in GraphQL's shape.
fn candidate(node: &Value) -> Option<Candidate> {
    let text = |value: &Value| {
        value
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    let number = node["number"].as_u64().filter(|number| *number > 0)?;
    let head = text(&node["headRefName"])?;
    let updated = node["updatedAt"]
        .as_str()
        .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
        .map(|at| at.with_timezone(&Utc));
    let state = match node["state"].as_str()? {
        _ if text(&node["mergedAt"]).is_some() => "merged",
        "OPEN" => "open",
        "MERGED" => "merged",
        _ => "closed",
    };
    let owner = text(&node["headRepositoryOwner"]["login"]).map(|owner| owner.to_ascii_lowercase());
    let mut pr = json!({
        "number": number,
        "title": text(&node["title"])?,
        "url": text(&node["url"])?,
        "baseRef": text(&node["baseRefName"])?,
        "headRef": head,
        "state": state,
        "updatedAt": updated.map(|at| at.to_rfc3339_opts(SecondsFormat::Millis, true)),
    });
    if node["isDraft"] == true {
        pr["isDraft"] = true.into();
    }
    Some(Candidate {
        number,
        repository: text(&node["headRepository"]["nameWithOwner"])
            .map(|name| name.to_ascii_lowercase()),
        owner,
        cross: node["isCrossRepository"].as_bool(),
        state,
        updated,
        head_sha: text(&node["headRefOid"]),
        head,
        pr,
    })
}

fn matches(found: &Candidate, head: &Head) -> bool {
    if found.head != head.branch {
        return false;
    }
    let (repository, owner) = (head.repository.as_deref(), head.owner());
    let theirs = found.repository.as_deref();
    let their_owner = found.owner.as_deref().or_else(|| theirs?.split('/').next());
    // A same-repository head may still carry that repository's name from before a rename.
    let same = !head.cross && found.cross == Some(false);
    if !same && repository.is_some() && theirs.is_some() && repository != theirs {
        return false;
    }
    if owner.is_some() && their_owner.is_some() && owner != their_owner {
        return false;
    }
    let unknown = theirs.is_none() && their_owner.is_none();
    if head.cross {
        return found.cross != Some(false)
            && !((repository.is_some() || owner.is_some()) && unknown);
    }
    found.cross != Some(true) || !(repository.is_none() || unknown)
}

/// The most recently updated open match, else the most recently updated one.
fn latest(mut found: Vec<Candidate>, head: &Head) -> Option<Candidate> {
    found.retain(|candidate| matches(candidate, head));
    found.sort_by_key(|candidate| {
        (
            candidate.state != "open",
            Reverse(candidate.updated),
            candidate.number,
        )
    });
    found.into_iter().next()
}

/// A REST pull request in GraphQL's shape.
fn from_rest(entry: &Value) -> Value {
    json!({
        "number": entry["number"],
        "title": entry["title"],
        "url": entry["html_url"],
        "baseRefName": entry["base"]["ref"],
        "headRefName": entry["head"]["ref"],
        "headRefOid": entry["head"]["sha"],
        "state": entry["state"].as_str().map(str::to_ascii_uppercase),
        "isDraft": entry["draft"],
        "mergedAt": entry["merged_at"],
        "updatedAt": entry["updated_at"],
        "isCrossRepository": entry["head"]["repo"]["full_name"] != entry["base"]["repo"]["full_name"],
        "headRepository": { "nameWithOwner": entry["head"]["repo"]["full_name"] },
        "headRepositoryOwner": { "login": entry["head"]["repo"]["owner"]["login"] },
    })
}

fn fetch_remotes_with_cancel(
    cwd: &Path,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<(String, String)>, String> {
    let out = match git_read_cancelled(cwd, &["remote", "-v"], cancelled) {
        Ok(output) if output.status.success() => output.stdout,
        _ if cancelled() => return Err("git command canceled".into()),
        _ => return Ok(Vec::new()),
    };
    Ok(String::from_utf8_lossy(&out)
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let (name, url) = (parts.next()?, parts.next()?);
            (parts.next()? == "(fetch)").then(|| (name.to_owned(), url.to_owned()))
        })
        .collect())
}

/// Node's `selectProviderContext`: the forge of `origin`, else of the first remote whose forge is
/// known, with that remote's URL.
fn selected(remotes: &[(String, String)]) -> Option<(String, &str)> {
    let named: Vec<(&str, String, &str)> = remotes
        .iter()
        .filter_map(|(name, url)| {
            let kind = match api_host(url) {
                Some(_) => "github".to_owned(),
                None => super::forge_probe::known(url)?["kind"].as_str()?.to_owned(),
            };
            Some((name.as_str(), kind, url.as_str()))
        })
        .collect();
    named
        .iter()
        .find(|(name, _, _)| *name == "origin")
        .or_else(|| named.iter().find(|(_, kind, _)| kind != "unknown"))
        .or_else(|| named.first())
        .map(|(_, kind, url)| (kind.clone(), *url))
}

/// The checkout's remotes and the GitHub repository its pull requests go to.
fn checkout(cwd: &Path) -> Option<Checkout<'_>> {
    checkout_with_cancel(cwd, &|| false).ok().flatten()
}

fn checkout_with_cancel<'a>(
    cwd: &'a Path,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<Checkout<'a>>, String> {
    let remotes = fetch_remotes_with_cancel(cwd, cancelled)?;
    let read = super::git_vcs::git_run_cancelled(
        cwd,
        &["config", "--get-regexp", r"^remote\..*\.gh-resolved$"],
        None,
        None,
        Duration::from_secs(60),
        cancelled,
    );
    let resolved = match read {
        Ok((0, out, _)) => out,
        _ if cancelled() => return Err("git command canceled".into()),
        _ => String::new(),
    };
    Ok(
        base_repository(&remotes, resolved.trim()).map(|target| Checkout {
            cwd,
            remotes,
            target: Some(target),
        }),
    )
}

/// The head a new pull request would come from, and the repository it would be opened in.
pub(super) struct Target {
    pub(super) host: String,
    pub(super) owner: String,
    pub(super) name: String,
    /// The head repository's owner, as the remote spells it.
    head_owner: Option<String>,
    head: Head,
}

/// `None` unless the checkout's pull requests go to GitHub.
pub(super) fn target(
    cwd: &Path,
    branch: &str,
    upstream: Option<&str>,
    remote: Option<&str>,
) -> Option<Target> {
    let checkout = checkout(cwd)?;
    let head = checkout.head(branch, upstream, remote);
    let head_owner = head
        .remote
        .as_deref()
        .and_then(|name| remote_url(cwd, name))
        .and_then(|url| split_remote(&url))
        .and_then(|(_, path, _)| path.split_once('/').map(|(owner, _)| owner.to_owned()));
    let Repository { host, owner, name } = checkout.target?;
    Some(Target {
        host,
        owner,
        name,
        head_owner,
        head,
    })
}

impl Target {
    pub(super) fn head_branch(&self) -> &str {
        &self.head.branch
    }

    pub(super) fn remote(&self) -> Option<&str> {
        self.head.remote.as_deref()
    }

    pub(super) fn cross(&self) -> bool {
        self.head.cross
    }

    /// What GitHub's `head` takes: `owner:branch` from a fork, else the branch.
    pub(super) fn selector(&self) -> String {
        match self.head_owner.as_deref().filter(|_| self.head.cross) {
            Some(owner) => format!("{owner}:{}", self.head.branch),
            None => self.head.branch.clone(),
        }
    }

    /// The open pull request from this head, in the status's `pr` shape.
    pub(super) fn open(&self, token: &str) -> Result<Option<Value>, Value> {
        let variables = json!({
            "owner":self.owner,"name":self.name,"head":self.head.branch,"states":["OPEN"],
        });
        let data = github_graphql(&self.host, token, QUERY, variables)?;
        let nodes = data["repository"]["pullRequests"]["nodes"].as_array();
        let found = nodes.map(|nodes| nodes.iter().filter_map(candidate).collect());
        Ok(latest(found.unwrap_or_default(), &self.head)
            .filter(|found| found.state == "open")
            .map(|found| found.pr))
    }
}

fn find(cwd: &Path, lookup: &Lookup) -> Result<Found, String> {
    find_with_cancel(cwd, lookup, &|| false)
}

fn find_with_cancel(
    cwd: &Path,
    lookup: &Lookup,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Found, String> {
    let remotes = fetch_remotes_with_cancel(cwd, cancelled)?;
    let Some((forge, url)) = selected(&remotes) else {
        return Ok(Found::default());
    };
    let checkout = match forge.as_str() {
        "github" => checkout_with_cancel(cwd, cancelled)?,
        "gitlab" | "azure-devops" => Some(Checkout {
            cwd,
            remotes: remotes.clone(),
            target: None,
        }),
        _ => split_remote(url)
            .filter(|(host, _, _)| hosted::serves(&forge, host))
            .map(|_| Checkout {
                cwd,
                remotes: remotes.clone(),
                target: None,
            }),
    };
    let Some(checkout) = checkout else {
        return Ok(Found::default());
    };
    let Some(head) = checkout.lookup_head(lookup, cancelled)? else {
        return Ok(Found::default());
    };
    if (lookup.upstream.is_none() || head.remote.is_none())
        && checkout.unpublished(&lookup.branch, &head, cancelled)?
    {
        return Ok(Found::default());
    }
    let found = match &checkout.target {
        Some(target) => find_github(cwd, lookup, &head, target, cancelled)?,
        None if forge == "gitlab" => {
            let run = gitlab_cli(cwd, url, &remotes, cancelled);
            pick(&head, PAGE, |open| {
                forges::gitlab(&run, &head.branch, open, head.cross)
            })?
        }
        None if forge == "azure-devops" => {
            let run =
                |args: Vec<String>| super::issues::azure::list_pull_requests(cwd, &args, cancelled);
            pick(&head, PAGE, |open| {
                forges::azure(&run, url, &head.branch, open)
            })?
        }
        None => {
            let (host, repository, _) = split_remote(url).ok_or("Unreadable remote.")?;
            pick(&head, hosted::PAGE, |open| {
                hosted::list(
                    cwd,
                    &forge,
                    &host,
                    &repository,
                    &head.branch,
                    open,
                    cancelled,
                )
            })?
        }
    };
    let on_default = lookup.default.as_deref() == Some(lookup.branch.as_str());
    Ok(found
        // Merged or closed matches on the default branch are reverse-merge history.
        .filter(|found| !on_default || found.state == "open")
        .map_or_else(Found::default, |found| Found {
            pr: found.pr,
            head_sha: found.head_sha,
        }))
}

/// The match among a head's pull requests in every state, `list(true)` asking for open ones only.
fn pick(
    head: &Head,
    page: usize,
    list: impl Fn(bool) -> Result<Vec<Value>, String>,
) -> Result<Option<Candidate>, String> {
    let nodes = list(false)?;
    let full = nodes.len() >= page;
    let mut found = latest(nodes.iter().filter_map(candidate).collect(), head);
    // Forks reusing the head name can fill the page before the branch's own open one.
    if full && found.as_ref().is_none_or(|found| found.state != "open") {
        let open = list(true)?;
        found = latest(open.iter().filter_map(candidate).collect(), head).or(found);
    }
    Ok(found)
}

/// `glab` in the checkout. The environment's tokens are the login for glab's default host, so a
/// checkout with a remote on another host runs without them.
fn gitlab_cli<'a>(
    cwd: &'a Path,
    url: &str,
    remotes: &[(String, String)],
    cancelled: &'a (dyn Fn() -> bool + Sync),
) -> impl Fn(Vec<String>) -> Result<String, String> + use<'a> {
    let default = std::env::var("GITLAB_HOST")
        .ok()
        .filter(|host| !host.trim().is_empty())
        .unwrap_or_else(|| "gitlab.com".into());
    let default = default.trim().to_ascii_lowercase();
    let default = default
        .split_once("://")
        .map_or(default.as_str(), |(_, rest)| rest);
    let default = default
        .split(['/', ':'])
        .next()
        .unwrap_or_default()
        .to_owned();
    let elsewhere = remotes
        .iter()
        .map(|(_, url)| url.as_str())
        .chain([url])
        .filter_map(split_remote)
        .any(|(host, _, _)| host.split(':').next() != Some(default.as_str()));
    move |args| crate::serve::issues::gitlab::cli(cwd, &args, elsewhere, cancelled)
}

fn find_github(
    cwd: &Path,
    lookup: &Lookup,
    head: &Head,
    target: &Repository,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<Candidate>, String> {
    let Repository { host, owner, name } = target;
    let detail = |error: Value| {
        error["detail"]
            .as_str()
            .map_or_else(|| error.to_string(), str::to_owned)
    };
    let token = github_token_with_cancel(cwd, host, cancelled).map_err(|error| {
        if cancelled() {
            "git command canceled".into()
        } else {
            detail(error)
        }
    })?;
    // GraphQL cannot filter heads by owner, and names like a fork's `main` match thousands.
    let by_owner = head
        .owner()
        .filter(|_| lookup.default.as_deref() == Some(head.branch.as_str()));
    let list = |open: bool| -> Result<Vec<Value>, String> {
        if let Some(by_owner) = by_owner {
            let query = url::form_urlencoded::Serializer::new(String::new())
                .append_pair("head", &format!("{by_owner}:{}", head.branch))
                .append_pair("state", if open { "open" } else { "all" })
                .append_pair("sort", "created")
                .append_pair("direction", "desc")
                .append_pair("per_page", &PAGE.to_string())
                .finish();
            let path = format!("/repos/{owner}/{name}/pulls?{query}");
            let body = github_read(host, &token, Some(&path), None, cancelled).map_err(detail)?;
            let entries = body.as_array().ok_or("GitHub returned an invalid list.")?;
            return Ok(entries.iter().map(from_rest).collect());
        }
        let states = open.then(|| vec!["OPEN"]);
        let variables = json!({"owner":owner,"name":name,"head":head.branch,"states":states});
        let data = github_read(
            host,
            &token,
            None,
            Some(json!({"query": QUERY, "variables": variables})),
            cancelled,
        )
        .map_err(detail)?;
        let nodes = data["repository"]["pullRequests"]["nodes"].as_array();
        Ok(nodes.ok_or("The repository could not be read.")?.clone())
    };
    pick(head, PAGE, list)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forgejo_lookup_resolves_offline_credentials_and_transport() {
        run_hosted_lookup_fixtures([
            "fj",
            "gt",
            "gt-survivor",
            "gt-cancel",
            "gt-mutation",
            "cafe-auth-cancel",
            "cafe-auth-survivor",
            "cafe-http",
            "cafe-http-survivor",
            "cafe-http-cancel",
            "tanstack-auth-survivor",
            "tanstack-auth-cancel",
            "tanstack-http-survivor",
            "tanstack-http-cancel",
            "fj-auth-cancel",
            "gt-auth-cancel",
            "fj-http-cancel",
            "fj-http-survivor",
        ]);
    }

    #[test]
    fn gitcafe_auth_output_drain_cancels_on_final_release() {
        run_hosted_lookup_fixtures(["cafe-auth-output-cancel"]);
    }

    #[test]
    fn forgejo_gt_output_drain_cancels_on_final_release() {
        run_hosted_lookup_fixtures(["gt-output-cancel"]);
    }

    #[test]
    fn forgejo_git_remote_output_drain_cancels_on_final_release() {
        run_hosted_lookup_fixtures(["gt-git-remote-output-cancel"]);
    }

    #[test]
    fn pre_provider_remote_output_drain_cancels_on_final_release() {
        run_hosted_lookup_fixtures(["gt-pre-provider-remote-output-cancel"]);
    }

    #[test]
    fn forgejo_gt_auth_output_drain_cancels_on_final_release() {
        run_hosted_lookup_fixtures(["gt-auth-output-cancel"]);
    }

    #[test]
    fn forgejo_gt_version_output_drain_cancels_on_final_release() {
        run_hosted_lookup_fixtures(["gt-version-output-cancel"]);
    }

    #[test]
    fn forgejo_fj_version_output_drain_cancels_on_final_release() {
        run_hosted_lookup_fixtures([
            "fj-version-output-cancel",
            "fj-ambiguous-version-output-cancel",
        ]);
    }

    #[test]
    fn forgejo_fj_auth_output_drain_cancels_on_final_release() {
        run_hosted_lookup_fixtures(["fj-auth-output-cancel"]);
    }

    #[test]
    fn tanstack_auth_output_drain_cancels_on_final_release() {
        run_hosted_lookup_fixtures(["tanstack-auth-output-cancel"]);
    }

    #[test]
    fn origin_auth_output_drain_cancels_on_final_release() {
        run_hosted_lookup_fixtures(["origin-auth-output-cancel"]);
    }

    #[cfg(windows)]
    #[test]
    fn checkout_remote_url_drain_cancels_on_final_release() {
        run_hosted_lookup_fixtures(["checkout-remote-url-output-cancel"]);
    }

    #[cfg(windows)]
    #[test]
    fn published_ancestry_drain_cancels_on_final_release() {
        run_hosted_lookup_fixtures(["published-ancestry-output-cancel"]);
    }

    #[test]
    fn forgejo_history_wait_cancels_on_final_release() {
        run_hosted_lookup_fixtures(["fj-history-lock"]);
    }

    #[test]
    fn tanstack_detail_reads_cancel_together() {
        run_hosted_lookup_fixtures(["tanstack-http-details-fail", "tanstack-http-details-cancel"]);
    }

    fn run_hosted_lookup_fixtures(modes: impl IntoIterator<Item = &'static str>) {
        let dir = tempfile::tempdir().unwrap();
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pr_lookup_git.rs");
        let exe = dir
            .path()
            .join(format!("git{}", std::env::consts::EXE_SUFFIX));
        assert!(
            std::process::Command::new("rustc")
                .args(["--edition", "2024"])
                .arg(source)
                .arg("-o")
                .arg(&exe)
                .status()
                .unwrap()
                .success()
        );
        for name in ["fj", "gt", "cafe", "src", "origin"] {
            std::fs::copy(
                &exe,
                dir.path()
                    .join(format!("{name}{}", std::env::consts::EXE_SUFFIX)),
            )
            .unwrap();
        }
        for mode in modes {
            if matches!(
                mode,
                "checkout-remote-url-output-cancel" | "published-ancestry-output-cancel"
            ) {
                std::fs::copy(
                    &exe,
                    dir.path()
                        .join(format!("glab{}", std::env::consts::EXE_SUFFIX)),
                )
                .unwrap();
            }
            let home = tempfile::tempdir().unwrap();
            std::fs::write(
                dir.path().join("fixture-target"),
                home.path().to_str().unwrap(),
            )
            .unwrap();
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command.env_clear();
            for name in ["SystemRoot", "WINDIR", "TEMP", "TMP"] {
                if let Some(value) = std::env::var_os(name) {
                    command.env(name, value);
                }
            }
            if mode.starts_with("cafe-http") {
                command.env("CAFE_TOKEN", "fixture-token");
            } else if mode.starts_with("tanstack-") {
                command.env("T3CODE_FEATURE_FLAGS", "tanstack_source");
                if mode.starts_with("tanstack-http") {
                    command.env("SRC_TOKEN", "fixture-token");
                }
            }
            let result = command
                .args([
                    "--ignored",
                    "--exact",
                    "serve::git_pr::tests::forgejo_lookup_child_fixture",
                    "--nocapture",
                ])
                .env("PATH", dir.path())
                .env("HOME", home.path())
                .env("USERPROFILE", home.path())
                .env("APPDATA", home.path())
                .env("XDG_DATA_HOME", home.path())
                .env("T3_A2_FORGEJO_FIXTURE", mode)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{mode}: {}\n{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
        }
    }

    #[test]
    #[ignore = "process-isolated child of forgejo_lookup_resolves_offline_credentials_and_transport"]
    fn forgejo_lookup_child_fixture() {
        use std::io::{Read, Write};
        let Ok(mode) = std::env::var("T3_A2_FORGEJO_FIXTURE") else {
            return;
        };
        if matches!(
            mode.as_str(),
            "checkout-remote-url-output-cancel" | "published-ancestry-output-cancel"
        ) {
            output_drain_fixture(
                if mode == "published-ancestry-output-cancel" {
                    "gitlab-ancestry-output"
                } else {
                    "gitlab-head-url-output"
                },
                "GitLab CLI is not authenticated. Run `glab auth login` and retry.",
            );
            return;
        }
        if mode == "origin-auth-output-cancel" {
            output_drain_fixture(
                "origin-output",
                "Not signed in to Cursor Origin. Run `origin auth login`.",
            );
            return;
        }
        let cancel_final = mode.ends_with("-cancel");
        let credential = mode.contains("-auth-");
        let ambiguous = mode == "fj-ambiguous-version-output-cancel";
        let output_stage = match mode.as_str() {
            "fj-auth-output-cancel" => Some("fj-auth"),
            "fj-version-output-cancel" | "fj-ambiguous-version-output-cancel" => Some("fj-version"),
            "gt-auth-output-cancel" => Some("gt-auth"),
            "gt-version-output-cancel" => Some("gt-version"),
            "gt-output-cancel" => Some("gt-api"),
            "gt-git-remote-output-cancel" => Some("git-remote"),
            "gt-pre-provider-remote-output-cancel" => Some("pre-provider-remote"),
            "tanstack-auth-output-cancel" => Some("src-auth"),
            "cafe-auth-output-cancel" => Some("cafe-auth"),
            _ => None,
        };
        let tanstack_auth = mode.starts_with("tanstack-auth-");
        let http_held = mode.starts_with("fj-http-");
        let history_wait = mode == "fj-history-lock";
        let mutation = mode == "gt-mutation";
        let held = credential
            || output_stage == Some("fj-version")
            || (mode.starts_with("gt-") && !mutation);
        let mode = if tanstack_auth {
            "tanstack-source"
        } else if mode.starts_with("cafe-") {
            "cafe"
        } else if mode.starts_with("fj-") {
            "fj"
        } else if held || mutation {
            "gt"
        } else {
            mode.as_str()
        };
        let folder = std::fs::canonicalize(std::env::home_dir().unwrap()).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        if mode.starts_with("tanstack-http-") {
            tls_lookup_fixture(
                &folder,
                listener,
                "tanstack-source",
                "source.tanstack.com",
                "/api/v1",
                mode,
            );
            return;
        }
        let address = listener.local_addr().unwrap();
        let base = if ambiguous {
            format!("http://localhost:{}", address.port())
        } else {
            format!("http://{address}")
        };
        std::fs::write(
            folder.join("blocked-stage"),
            match mode {
                "cafe" => "gitcafe".to_owned(),
                "tanstack-source" => mode.to_owned(),
                _ => format!("forgejo-{mode}"),
            },
        )
        .unwrap();
        std::fs::write(folder.join("forgejo-base"), &base).unwrap();
        let keys = if mode == "fj" {
            let relative = if cfg!(windows) {
                "forgejo-cli/forgejo-cli/data"
            } else if cfg!(target_os = "macos") {
                "Library/Application Support/forgejo-cli.forgejo-cli"
            } else {
                "forgejo-cli"
            };
            let directory = folder.join(relative);
            std::fs::create_dir_all(&directory).unwrap();
            let keys = directory.join("keys.json");
            std::fs::write(&keys, json!({"hosts":{base.strip_prefix("http://").unwrap():{"token":"offline-fixture"}}}).to_string()).unwrap();
            Some(keys)
        } else {
            None
        };
        let (forge, origin) = match mode {
            "cafe" => ("gitcafe", "https://git.cafe"),
            "tanstack-source" => (mode, "https://source.tanstack.com"),
            _ => ("forgejo", base.as_str()),
        };
        let remote = format!("{origin}/fixture/repository.git");
        assert_eq!(
            super::super::forge_probe::provider_info(&folder, &remote).unwrap()["kind"],
            forge
        );
        if history_wait {
            forgejo_history_wait_fixture(&folder, listener);
            return;
        }
        if mode == "cafe" && !credential {
            tls_lookup_fixture(
                &folder,
                listener,
                "gitcafe",
                "git.cafe",
                "/api",
                if cancel_final { "cancel" } else { "survivor" },
            );
            return;
        }
        if credential && output_stage.is_none() {
            std::fs::write(folder.join("hold-auth"), b"expected").unwrap();
        }
        if let Some(stage) = output_stage {
            std::fs::write(folder.join("hold-output"), stage).unwrap();
        }
        if output_stage == Some("fj-version") {
            let keys = keys.as_ref().unwrap();
            if ambiguous {
                let mut stored: Value =
                    serde_json::from_slice(&std::fs::read(keys).unwrap()).unwrap();
                let alias = base.strip_prefix("http://").unwrap().to_ascii_uppercase();
                stored["hosts"][alias] = json!({"token":"offline-fixture"});
                std::fs::write(keys, stored.to_string()).unwrap();
            } else {
                std::fs::write(keys, b"invalid").unwrap();
            }
        }
        if mutation {
            std::fs::write(folder.join("mutation"), b"expected").unwrap();
            let api = super::super::issues::forgejo::api_with_cancel(
                base.strip_prefix("http://").unwrap(),
                "fixture/repository",
                &folder,
                &|| true,
            );
            let answer = api(
                "repos/fixture/repository/issues",
                json!({"method":"POST","body":{"title":"fixture"}}),
            )
            .unwrap();
            assert_eq!(answer["body"].as_str().unwrap().trim(), "[]");
            assert!(folder.join("gt-api").exists());
            return;
        }
        let key = format!("{}\0child\0origin/child\0", folder.display());
        let first = retain(&folder);
        let survivor = retain(&folder);
        let owner = Arc::new(());
        let mut entry = empty_entry();
        entry.loading = Some(owner.clone());
        if cancel_final {
            entry.found = Found {
                pr: json!({"number": 37}),
                head_sha: Some("remembered".into()),
            };
            entry.failures = 2;
        }
        let previous_expires = entry.expires;
        CACHE.lock().unwrap().entries.insert(key.clone(), entry);
        let child_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        if held {
            std::fs::write(
                folder.join("child-address"),
                child_listener.local_addr().unwrap().to_string(),
            )
            .unwrap();
        }
        let worker_key = key.clone();
        let worker_folder = folder.clone();
        let lookup = Lookup {
            branch: "child".into(),
            upstream: Some("origin/child".into()),
            default: None,
        };
        let worker_lookup = lookup.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result = find_with_cancel(&worker_folder, &worker_lookup, &|| {
                !owns_load(&worker_key, &owner)
            });
            let canceled = result
                .as_ref()
                .is_err_and(|error| error == "git command canceled");
            complete(&worker_key, &owner, 0, result);
            done_tx.send(canceled).unwrap();
        });
        if held {
            child_listener.set_nonblocking(true).unwrap();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let listener = {
                let _guard = runtime.enter();
                tokio::net::TcpListener::from_std(child_listener).unwrap()
            };
            let accept = || {
                let socket = runtime
                    .block_on(async {
                        tokio::time::timeout(Duration::from_secs(5), listener.accept()).await
                    })
                    .expect("fixture CLI did not start")
                    .unwrap()
                    .0
                    .into_std()
                    .unwrap();
                socket.set_nonblocking(false).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                socket
            };
            if output_stage.is_some() {
                let closed = accept().read(&mut [0]);
                assert!(
                    matches!(closed, Ok(0))
                        || closed.is_err_and(|e| e.kind() == std::io::ErrorKind::ConnectionReset),
                    "{forge} CLI did not exit"
                );
            }
            let mut socket = accept();
            let mut started = [0; 7];
            socket.read_exact(&mut started).unwrap();
            assert_eq!(&started, b"started");
            drop(first);
            assert!(CACHE.lock().unwrap().entries[&key].loading.is_some());
            socket.write_all(b"p").unwrap();
            let mut alive = [0; 5];
            socket.read_exact(&mut alive).unwrap();
            assert_eq!(&alive, b"alive");
            assert!(matches!(
                done_rx.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ));
            let result = if cancel_final {
                drop(survivor);
                let result = done_rx.recv_timeout(Duration::from_secs(5));
                if result.is_err() {
                    let _ = socket.write_all(b"x");
                }
                result
            } else {
                socket.write_all(b"x").unwrap();
                let result = done_rx.recv_timeout(Duration::from_secs(5));
                drop(survivor);
                result
            };
            worker.join().unwrap();
            let mut eof = [0];
            let closed = socket.read(&mut eof);
            assert!(
                matches!(closed, Ok(0))
                    || closed
                        .is_err_and(|error| error.kind() == std::io::ErrorKind::ConnectionReset),
                "{forge} child retained its socket"
            );
            assert_eq!(
                result.expect("lookup did not finish while the fixture CLI was held"),
                cancel_final
            );
            let cache = CACHE.lock().unwrap();
            let entry = &cache.entries[&key];
            assert_eq!(
                entry.failures,
                if cancel_final {
                    2
                } else {
                    u32::from(mode == "cafe" || tanstack_auth)
                }
            );
            assert!(entry.loading.is_none());
            if cancel_final {
                assert_eq!(entry.expires, previous_expires);
                assert_eq!(entry.found.pr, json!({"number": 37}));
                assert_eq!(entry.found.head_sha.as_deref(), Some("remembered"));
            }
            drop(cache);
            if output_stage == Some("fj-auth") {
                std::fs::remove_file(folder.join("hold-output")).unwrap();
                std::fs::write(folder.join("retry"), b"expected").unwrap();
                assert_eq!(load(&folder, &lookup, &key).pr, json!({"number": 37}));
                assert!(folder.join("fj-retried").exists());
                assert_eq!(CACHE.lock().unwrap().entries[&key].failures, 3);
                assert_eq!(
                    find(&folder, &lookup).err().as_deref(),
                    Some("Forgejo CLI command failed.")
                );
            } else if output_stage == Some("fj-version") {
                assert!(!folder.join("whoami").exists());
                assert!(!folder.join("gt-api").exists());
                std::fs::remove_file(folder.join("hold-output")).unwrap();
                std::fs::write(
                    folder.join("fj-version-retry"),
                    if ambiguous { b"0" } else { b"1" },
                )
                .unwrap();
                assert_eq!(load(&folder, &lookup, &key).pr, json!({"number": 37}));
                assert!(folder.join("fj-version-retried").exists());
                assert_eq!(CACHE.lock().unwrap().entries[&key].failures, 3);
                assert_eq!(
                    find(&folder, &lookup).err().as_deref(),
                    Some(if ambiguous {
                        "Multiple fj logins match this repository. Specify its full server URL."
                    } else {
                        "fj authentication storage is invalid. Authenticate again with fj."
                    })
                );
                std::fs::remove_file(keys.unwrap()).unwrap();
                std::fs::remove_file(folder.join("child-address")).unwrap();
                std::fs::write(folder.join("blocked-stage"), b"forgejo-gt").unwrap();
                assert!(load(&folder, &lookup, &key).pr.is_null());
                assert!(folder.join("gt-api").exists());
                assert_eq!(CACHE.lock().unwrap().entries[&key].failures, 0);
            } else if output_stage == Some("cafe-auth") {
                std::fs::remove_file(folder.join("hold-output")).unwrap();
                assert_eq!(load(&folder, &lookup, &key).pr, json!({"number": 37}));
                assert!(folder.join("cafe-retried").exists());
                assert_eq!(CACHE.lock().unwrap().entries[&key].failures, 3);
                assert_eq!(
                    find(&folder, &lookup).err().as_deref(),
                    Some(
                        "No GitCafe credential for git.cafe: run `cafe auth login --host https://git.cafe/api`."
                    )
                );
            } else if tanstack_auth && cancel_final {
                let marker = if output_stage.is_some() {
                    "hold-output"
                } else {
                    "hold-auth"
                };
                std::fs::remove_file(folder.join(marker)).unwrap();
                assert_eq!(load(&folder, &lookup, &key).pr, json!({"number": 37}));
                assert!(folder.join("src-retried").exists());
                assert_eq!(CACHE.lock().unwrap().entries[&key].failures, 3);
                if output_stage.is_some() {
                    assert_eq!(
                        find(&folder, &lookup).err().as_deref(),
                        Some(
                            "No TanStack Source credential for source.tanstack.com: run `src auth login --web --hostname source.tanstack.com`."
                        )
                    );
                }
            } else if let Some(stage) = output_stage {
                let auth_output_held = matches!(stage, "gt-auth" | "gt-version");
                let api_started = stage == "gt-api";
                assert_eq!(folder.join("gt-api").exists(), api_started);
                for file in ["hold-output", "child-address"] {
                    std::fs::remove_file(folder.join(file)).unwrap();
                }
                if api_started {
                    std::fs::remove_file(folder.join("gt-api")).unwrap();
                }
                assert!(load(&folder, &lookup, &key).pr.is_null());
                assert!(folder.join("gt-api").exists());
                assert_eq!(CACHE.lock().unwrap().entries[&key].failures, 0);
                let (marker, error) = if auth_output_held {
                    (
                        "gt-auth-error",
                        "`gt auth status` failed. Run it on the T3 Code server to see what gt reports.",
                    )
                } else {
                    (
                        "gt-api-error",
                        "Forgejo API request failed (HTTP 500): fixture error",
                    )
                };
                std::fs::write(folder.join(marker), b"expected").unwrap();
                assert_eq!(
                    find_with_cancel(&folder, &lookup, &|| false)
                        .err()
                        .as_deref(),
                    Some(error)
                );
                if stage == "gt-version" {
                    std::fs::write(folder.join("gt-version-error"), b"expected").unwrap();
                    assert_eq!(
                        find(&folder, &lookup).err().as_deref(),
                        Some(
                            "The `gt` on this server's PATH is not the Gitea CLI. Install Forgejo CLI (`fj` 0.6 or later) or Gitea CLI (`gt` 2.0 or later) and retry."
                        )
                    );
                }
            }
            return;
        }
        if mode == "fj" {
            listener.set_nonblocking(true).unwrap();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let mut socket = runtime.block_on(async {
                tokio::time::timeout(
                    Duration::from_secs(5),
                    tokio::net::TcpListener::from_std(listener)
                        .unwrap()
                        .accept(),
                )
                .await
                .unwrap()
                .unwrap()
                .0
                .into_std()
                .unwrap()
            });
            socket.set_nonblocking(false).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                socket.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            let request = String::from_utf8(request).unwrap();
            assert!(
                request.starts_with("GET /api/v1/repos/fixture/repository/pulls?"),
                "{request}"
            );
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains("authorization: token offline-fixture\r\n")
            );
            if http_held {
                socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[",
                    )
                    .unwrap();
                drop(first);
                assert!(CACHE.lock().unwrap().entries[&key].loading.is_some());
                assert!(matches!(
                    done_rx.try_recv(),
                    Err(std::sync::mpsc::TryRecvError::Empty)
                ));
                let result = if cancel_final {
                    drop(survivor);
                    let result = done_rx.recv_timeout(Duration::from_secs(5));
                    if result.is_err() {
                        let _ = socket.write_all(b"]");
                    }
                    result
                } else {
                    socket.write_all(b"]").unwrap();
                    let result = done_rx.recv_timeout(Duration::from_secs(5));
                    drop(survivor);
                    result
                };
                worker.join().unwrap();
                let mut eof = [0];
                let closed = socket.read(&mut eof);
                assert!(
                    matches!(closed, Ok(0))
                        || closed.is_err_and(|e| e.kind() == std::io::ErrorKind::ConnectionReset)
                );
                let entry = CACHE.lock().unwrap().entries.remove(&key).unwrap();
                assert_eq!(result.unwrap(), cancel_final);
                assert!(entry.loading.is_none());
                assert_eq!(entry.failures, if cancel_final { 2 } else { 0 });
                if cancel_final {
                    assert_eq!(entry.expires, previous_expires);
                    assert_eq!(entry.found.pr, json!({"number":37}));
                    assert_eq!(entry.found.head_sha.as_deref(), Some("remembered"));
                }
                return;
            }
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]")
                .unwrap();
            assert!(folder.join("whoami").exists());
        }
        worker.join().unwrap();
        assert!(!done_rx.recv().unwrap());
        drop(first);
        drop(survivor);
        let entry = CACHE.lock().unwrap().entries.remove(&key).unwrap();
        assert_eq!(entry.failures, 0);
        assert_eq!(folder.join("gt-api").exists(), mode == "gt");
    }

    fn forgejo_history_wait_fixture(folder: &Path, listener: std::net::TcpListener) {
        use std::io::{Read, Write};
        use std::sync::mpsc;

        let waiter = folder.join("waiter");
        std::fs::create_dir(&waiter).unwrap();
        let waiter = std::fs::canonicalize(waiter).unwrap();
        for name in ["blocked-stage", "forgejo-base"] {
            std::fs::copy(folder.join(name), waiter.join(name)).unwrap();
        }
        let lookup = Lookup {
            branch: "child".into(),
            upstream: Some("origin/child".into()),
            default: None,
        };
        let key = format!("{}\0child\0origin/child\0", waiter.display());
        let first = retain(&waiter);
        let survivor = retain(&waiter);
        let owner = Arc::new(());
        let mut entry = empty_entry();
        entry.loading = Some(owner.clone());
        entry.found.pr = json!({"number":37});
        entry.found.head_sha = Some("remembered".into());
        entry.failures = 2;
        let expires = entry.expires;
        CACHE.lock().unwrap().entries.insert(key.clone(), entry);

        listener.set_nonblocking(true).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let listener = runtime
            .block_on(async { tokio::net::TcpListener::from_std(listener) })
            .unwrap();
        let limit = Duration::from_secs(5);
        let request = |query: &str| {
            let mut socket = runtime
                .block_on(async { tokio::time::timeout(limit, listener.accept()).await })
                .unwrap()
                .unwrap()
                .0
                .into_std()
                .unwrap();
            socket.set_nonblocking(false).unwrap();
            socket.set_read_timeout(Some(limit)).unwrap();
            let mut headers = Vec::new();
            while !headers.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                socket.read_exact(&mut byte).unwrap();
                headers.push(byte[0]);
            }
            let headers = String::from_utf8(headers).unwrap();
            assert!(
                headers.starts_with(&format!(
                    "GET /api/v1/repos/fixture/repository/pulls?{query} HTTP/"
                )),
                "{headers}"
            );
            socket
        };
        let reply = |mut socket: std::net::TcpStream, body: &str| {
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        };
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        std::thread::scope(|scope| {
            let holder = scope.spawn(|| find(folder, &lookup));
            reply(
                request("state=all&head=child&sort=recentupdate&limit=50&page=1"),
                r#"[{"number":1,"head":{"ref":"other"},"updated_at":"2026-01-01T00:00:00Z"}]"#,
            );
            let held_scan = request("state=all&sort=recentupdate&limit=50&page=2");
            let worker = scope.spawn(|| {
                hosted::HISTORY_LOCK_STARTED.with(|started| started.set(Some(started_tx)));
                let result = find_with_cancel(&waiter, &lookup, &|| !owns_load(&key, &owner));
                let canceled = result
                    .as_ref()
                    .is_err_and(|error| error == "git command canceled");
                complete(&key, &owner, 0, result);
                done_tx.send(canceled).unwrap();
            });
            started_rx.recv_timeout(limit).unwrap();
            drop(first);
            assert!(owns_load(&key, &owner));
            assert_eq!(done_rx.try_recv(), Err(mpsc::TryRecvError::Empty));
            drop(survivor);
            let released = done_rx.recv_timeout(limit);
            reply(held_scan, "[]");
            assert!(holder.join().unwrap().unwrap().pr.is_null());
            worker.join().unwrap();
            assert_eq!(released, Ok(true), "waiter stayed behind the live scan");

            {
                let cache = CACHE.lock().unwrap();
                let entry = &cache.entries[&key];
                assert!(entry.loading.is_none());
                assert_eq!(entry.expires, expires);
                assert_eq!(entry.failures, 2);
                assert_eq!(entry.found.pr, json!({"number":37}));
                assert_eq!(entry.found.head_sha.as_deref(), Some("remembered"));
            }
            let retry = scope.spawn(|| load(&waiter, &lookup, &key));
            reply(request("state=all&sort=recentupdate&limit=50&page=1"), "[]");
            assert!(retry.join().unwrap().pr.is_null());
            assert_eq!(CACHE.lock().unwrap().entries[&key].failures, 0);
        });
    }

    fn tls_lookup_fixture(
        folder: &Path,
        listener: std::net::TcpListener,
        forge: &str,
        host: &'static str,
        prefix: &str,
        mode: &str,
    ) {
        use crate::serve::issues::gitcafe::{FIXTURE_AGENT, FIXTURE_CLIENT};
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
        use std::io::{Read, Write};
        let cancel_final = mode.ends_with("cancel");
        let details = mode.contains("-details-");
        let certificate =
            CertificateDer::from(include_bytes!("../../tests/fixtures/gitcafe-cert.der").to_vec());
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut roots = rustls::RootCertStore::empty();
        roots.add(certificate.clone()).unwrap();
        let tls = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let address = listener.local_addr().unwrap();
        if forge == "tanstack-source" {
            std::fs::write(folder.join("blocked-stage"), forge).unwrap();
            let remote = format!("https://{host}/fixture/repository.git");
            assert_eq!(
                super::super::forge_probe::provider_info(folder, &remote).unwrap()["kind"],
                forge,
            );
        }
        let authority = format!("{host}:443");
        let agent = ureq::AgentBuilder::new()
            .redirects(0)
            .timeout(Duration::from_secs(5))
            .resolver(move |resolved: &str| {
                assert_eq!(resolved, authority);
                Ok(vec![address])
            })
            .tls_config(Arc::new(tls.clone()))
            .build();
        assert!(FIXTURE_AGENT.set(agent).is_ok());
        let client = reqwest::Client::builder()
            .no_proxy()
            .tls_backend_preconfigured(tls)
            .resolve(host, address)
            .timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        assert!(FIXTURE_CLIENT.set(client).is_ok());
        let server = Arc::new(
            rustls::ServerConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![certificate],
                    PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
                        include_bytes!("../../tests/fixtures/gitcafe-key.der").to_vec(),
                    )),
                )
                .unwrap(),
        );
        let folder = folder.to_path_buf();
        let key = format!("{}\0child\0\0", folder.display());
        let first = retain(&folder);
        let survivor = retain(&folder);
        let owner = Arc::new(());
        let mut entry = empty_entry();
        entry.loading = Some(owner.clone());
        entry.found = Found {
            pr: json!({"number":37}),
            head_sha: Some("remembered".into()),
        };
        entry.failures = 2;
        let expires = entry.expires;
        CACHE.lock().unwrap().entries.insert(key.clone(), entry);
        let worker_key = key.clone();
        let worker_folder = folder.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result = find_with_cancel(
                &worker_folder,
                &Lookup {
                    branch: "child".into(),
                    upstream: Some("origin/child".into()),
                    default: None,
                },
                &|| !owns_load(&worker_key, &owner),
            );
            let outcome = result.as_ref().map(|_| ()).map_err(Clone::clone);
            complete(&worker_key, &owner, 0, result);
            tx.send(outcome).unwrap();
        });
        listener.set_nonblocking(true).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let listener = runtime
            .block_on(async { tokio::net::TcpListener::from_std(listener) })
            .unwrap();
        let request = || {
            let socket = runtime
                .block_on(async {
                    tokio::time::timeout(Duration::from_secs(10), listener.accept()).await
                })
                .expect("canonical request not received")
                .unwrap()
                .0
                .into_std()
                .unwrap();
            socket.set_nonblocking(false).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            socket
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut socket = rustls::StreamOwned::new(
                rustls::ServerConnection::new(server.clone()).unwrap(),
                socket,
            );
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                socket.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            assert_eq!(socket.conn.server_name(), Some(host));
            let request = String::from_utf8(request).unwrap();
            let path = request.split_whitespace().nth(1).unwrap().to_owned();
            assert!(request.starts_with(&format!("GET {prefix}/repos/fixture/repository/pulls")));
            let headers = request.to_ascii_lowercase();
            assert!(headers.contains(&format!("\r\nhost: {host}\r\n")));
            assert!(headers.contains("\r\nauthorization: bearer fixture-token\r\n"));
            (path, socket)
        };
        let closed = |mut socket: rustls::StreamOwned<_, std::net::TcpStream>| {
            // TLS may send a close alert before the underlying transport reaches EOF.
            let mut trailing = Vec::new();
            let closed = (&mut socket.sock).take(65_536).read_to_end(&mut trailing);
            assert!(
                matches!(closed, Ok(n) if n < 65_536)
                    || closed.is_err_and(|e| e.kind() == std::io::ErrorKind::ConnectionReset)
            );
        };
        let reply =
            |mut socket: rustls::StreamOwned<_, std::net::TcpStream>, status: &str, body: &str| {
                write!(
                    socket,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
                socket.flush().unwrap();
            };
        let (path, socket) = request();
        assert!(path.contains("/pulls?"));
        assert!(!path.contains("state=open"));
        if forge == "tanstack-source" {
            assert!(path.contains("head=child"));
        }
        let (mut socket, mut peer) = if details {
            reply(
                socket,
                "200 OK",
                r#"{"items":[{"head":"child","number":1},{"head":"child","number":2}]}"#,
            );
            let (one_path, one) = request();
            let (two_path, two) = request();
            let (held, failure) = if one_path.ends_with("/1") {
                assert!(two_path.ends_with("/2"));
                (one, two)
            } else {
                assert!(one_path.ends_with("/2") && two_path.ends_with("/1"));
                (two, one)
            };
            (held, Some(failure))
        } else {
            (socket, None)
        };
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\nConnection: close\r\n\r\n{\"items\":[",
            )
            .unwrap();
        socket.flush().unwrap();
        drop(first);
        assert!(CACHE.lock().unwrap().entries[&key].loading.is_some());
        assert_eq!(rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty));
        if cancel_final {
            drop(survivor);
            assert_eq!(
                rx.recv_timeout(Duration::from_secs(2)),
                Ok(Err("git command canceled".into()))
            );
        } else if let Some(peer) = peer.take() {
            reply(peer, "500 Internal Server Error", "{}");
            let outcome = rx.recv_timeout(Duration::from_secs(2));
            drop(survivor);
            assert_eq!(
                outcome,
                Ok(Err("TanStack Source answered HTTP 500.".into())),
                "failed detail left a sibling reading"
            );
        } else {
            socket.write_all(b"]}").unwrap();
            socket.flush().unwrap();
            let outcome = rx.recv_timeout(Duration::from_secs(2));
            drop(survivor);
            assert_eq!(outcome, Ok(Ok(())));
        }
        worker.join().unwrap();
        closed(socket);
        if cancel_final && let Some(peer) = peer {
            closed(peer);
        }
        {
            let cache = CACHE.lock().unwrap();
            let entry = &cache.entries[&key];
            assert!(entry.loading.is_none());
            if cancel_final {
                assert_eq!(entry.failures, 2);
                assert_eq!(entry.expires, expires);
                assert_eq!(entry.found.pr, json!({"number":37}));
                assert_eq!(entry.found.head_sha.as_deref(), Some("remembered"));
            } else if details {
                assert_eq!(entry.failures, 3);
                assert_eq!(entry.found.pr, json!({"number":37}));
                assert_eq!(entry.found.head_sha.as_deref(), Some("remembered"));
            } else {
                assert_eq!(entry.failures, 0);
                assert!(entry.found.pr.is_null());
            }
        }
        if details {
            std::thread::scope(|scope| {
                let retry = scope.spawn(|| {
                    load(
                        &folder,
                        &Lookup {
                            branch: "child".into(),
                            upstream: Some("origin/child".into()),
                            default: None,
                        },
                        &key,
                    )
                });
                let (path, socket) = request();
                assert!(path.ends_with("/pulls?head=child"));
                reply(socket, "200 OK", r#"{"items":[]}"#);
                assert!(retry.join().unwrap().pr.is_null());
            });
            assert_eq!(CACHE.lock().unwrap().entries[&key].failures, 0);
        }
    }

    #[test]
    fn started_lookup_git_child_obeys_shared_demand() {
        let dir = tempfile::tempdir().unwrap();
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pr_lookup_git.rs");
        let exe = dir
            .path()
            .join(format!("git{}", std::env::consts::EXE_SUFFIX));
        assert!(
            std::process::Command::new("rustc")
                .args(["--edition", "2024"])
                .arg(source)
                .arg("-o")
                .arg(&exe)
                .status()
                .unwrap()
                .success()
        );
        std::fs::copy(
            &exe,
            dir.path()
                .join(format!("glab{}", std::env::consts::EXE_SUFFIX)),
        )
        .unwrap();
        std::fs::copy(
            &exe,
            dir.path()
                .join(format!("az{}", std::env::consts::EXE_SUFFIX)),
        )
        .unwrap();
        std::fs::copy(
            &exe,
            dir.path()
                .join(format!("gh{}", std::env::consts::EXE_SUFFIX)),
        )
        .unwrap();
        std::fs::copy(
            &exe,
            dir.path()
                .join(format!("origin{}", std::env::consts::EXE_SUFFIX)),
        )
        .unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "serve::git_pr::tests::lookup_git_child_fixture",
                "--nocapture",
            ])
            .env("PATH", dir.path())
            .env("T3_A2_LOOKUP_FIXTURE", "1")
            .env("T3CODE_GITHUB_API_BASE_URL", "http://127.0.0.1:1")
            .env_remove("GH_TOKEN")
            .env_remove("GITHUB_TOKEN")
            .env_remove("GH_ENTERPRISE_TOKEN")
            .env_remove("GITHUB_ENTERPRISE_TOKEN")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
    }

    #[test]
    #[ignore = "process-isolated fixture for started_lookup_git_child_obeys_shared_demand"]
    fn lookup_git_child_fixture() {
        use std::io::{Read, Write};
        if std::env::var_os("T3_A2_LOOKUP_FIXTURE").is_none() {
            return;
        }
        hosted_http_lookup_fixture();
        output_drain_fixture(
            "gitlab-output",
            "GitLab CLI is not authenticated. Run `glab auth login` and retry.",
        );
        output_drain_fixture(
            "azure-output",
            "Azure DevOps CLI is not authenticated. Run `az devops login` and retry.",
        );
        #[cfg(windows)]
        output_drain_fixture(
            "github-output",
            &json!({
                "_tag": "PullRequestUnavailableError",
                "reason": "cli-unauthenticated",
                "provider": "github",
                "requirement": "No GitHub credential for github.com: run `gh auth login --hostname github.com`.",
            })
            .to_string(),
        );
        for (stage, cancel_final) in [
            ("origin-token", true),
            ("origin-token", false),
            ("github-token", false),
            ("github-token", true),
            ("azure-list", false),
            ("azure-list", true),
            ("gitlab-list", false),
            ("gitlab-list", true),
            ("remote", false),
            ("remote", true),
            ("config", false),
            ("config", true),
            ("head", false),
            ("head", true),
            ("base", false),
            ("base", true),
            ("legacy-base", false),
            ("legacy-base", true),
            ("head-url", false),
            ("head-url", true),
            ("tracking", false),
            ("tracking", true),
            ("unpublished-remote", false),
            ("unpublished-remote", true),
            ("unpublished-merge", false),
            ("unpublished-merge", true),
            ("unpublished-refs", false),
            ("unpublished-refs", true),
            ("published-local", false),
            ("published-local", true),
            ("published-remote", false),
            ("published-remote", true),
            ("published-ancestor", false),
            ("published-ancestor", true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let folder = std::fs::canonicalize(dir.path()).unwrap();
            std::fs::write(folder.join("blocked-stage"), stage).unwrap();
            let fixture_dir = std::env::split_paths(&std::env::var_os("PATH").unwrap())
                .next()
                .unwrap();
            std::fs::write(fixture_dir.join("fixture-target"), folder.to_str().unwrap()).unwrap();
            let key = format!("{}\0child\0\0", folder.display());
            let first = retain(&folder);
            let survivor = retain(&folder);
            let owner = Arc::new(());
            let mut entry = empty_entry();
            entry.loading = Some(owner.clone());
            CACHE.lock().unwrap().entries.insert(key.clone(), entry);
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            std::fs::write(
                folder.join("child-address"),
                listener.local_addr().unwrap().to_string(),
            )
            .unwrap();
            let worker_key = key.clone();
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                let read = find_with_cancel(
                    &folder,
                    &Lookup {
                        branch: "child".into(),
                        upstream: (!stage.starts_with("unpublished-")
                            && !stage.starts_with("published-"))
                        .then(|| {
                            if matches!(stage, "base" | "legacy-base" | "head-url" | "tracking") {
                                "origin/other"
                            } else {
                                "origin/child"
                            }
                            .into()
                        }),
                        default: None,
                    },
                    &|| !owns_load(&worker_key, &owner),
                );
                let canceled = read
                    .as_ref()
                    .is_err_and(|error| error == "git command canceled");
                complete(&worker_key, &owner, 0, read.map(|_| Found::default()));
                done_tx.send(canceled).unwrap();
            });
            let (mut socket, _) = listener.accept().unwrap();
            let mut started = [0; 7];
            socket.read_exact(&mut started).unwrap();
            assert_eq!(&started, b"started");
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            drop(first);
            assert!(CACHE.lock().unwrap().entries[&key].loading.is_some());
            socket.write_all(b"p").unwrap();
            let mut alive = [0; 5];
            socket.read_exact(&mut alive).unwrap();
            assert_eq!(&alive, b"alive");
            assert!(matches!(
                done_rx.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ));
            let result = if cancel_final {
                drop(survivor);
                let result = done_rx.recv_timeout(Duration::from_secs(5));
                // Release a broken negative-control child before joining its worker.
                if result.is_err() {
                    let _ = socket.write_all(b"x");
                }
                result
            } else {
                socket.write_all(b"x").unwrap();
                let result = done_rx.recv_timeout(Duration::from_secs(5));
                drop(survivor);
                result
            };
            worker.join().unwrap();
            let mut eof = [0];
            let closed = socket.read(&mut eof);
            assert!(
                matches!(closed, Ok(0))
                    || closed
                        .is_err_and(|error| error.kind() == std::io::ErrorKind::ConnectionReset),
                "Git child retained its socket"
            );
            let mut cache = CACHE.lock().unwrap();
            let entry = cache.entries.remove(&key).unwrap();
            assert_eq!(result.unwrap(), cancel_final, "started child cancellation");
            assert_eq!(
                entry.failures,
                u32::from(matches!(stage, "github-token" | "origin-token") && !cancel_final)
            );
            assert!(entry.loading.is_none());
            if cancel_final {
                assert!(entry.expires <= Instant::now());
            }
        }
    }

    fn output_drain_fixture(stage: &str, auth_failure: &str) {
        use std::io::{Read, Write};
        use std::sync::mpsc;

        let dir = tempfile::tempdir().unwrap();
        let folder = std::fs::canonicalize(dir.path()).unwrap();
        let wait_for_parent = matches!(
            stage,
            "github-output" | "gitlab-head-url-output" | "gitlab-ancestry-output"
        );
        if stage == "github-output" {
            let fixture_dir = std::env::split_paths(&std::env::var_os("PATH").unwrap())
                .next()
                .unwrap();
            std::fs::write(fixture_dir.join("fixture-target"), folder.to_str().unwrap()).unwrap();
        }
        let upstream = (stage != "gitlab-ancestry-output").then(|| "origin/child".to_owned());
        let key = format!(
            "{}\0child\0{}\0",
            folder.display(),
            upstream.as_deref().unwrap_or_default()
        );
        let lookup = Lookup {
            branch: "child".into(),
            upstream,
            default: None,
        };
        let first = retain(&folder);
        let survivor = retain(&folder);
        let owner = Arc::new(());
        let mut entry = empty_entry();
        entry.loading = Some(owner.clone());
        entry.found.pr = json!({"number":37});
        entry.failures = 2;
        let expires = entry.expires;
        CACHE.lock().unwrap().entries.insert(key.clone(), entry);

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let listener = runtime
            .block_on(async { tokio::net::TcpListener::bind("127.0.0.1:0").await })
            .unwrap();
        std::fs::write(folder.join("blocked-stage"), stage).unwrap();
        std::fs::write(
            folder.join("child-address"),
            listener.local_addr().unwrap().to_string(),
        )
        .unwrap();
        let limit = Duration::from_secs(5);
        let (done_tx, done_rx) = mpsc::channel();
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let release_checks = std::sync::atomic::AtomicUsize::new(0);
                let result = find_with_cancel(&folder, &lookup, &|| {
                    !owns_load(&key, &owner)
                        // After the fake CLI has exited, the old loop can check once before
                        // try_wait and once before draining. Let both checks race the release.
                        && (!wait_for_parent
                            || release_checks.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 2)
                });
                let canceled = result
                    .as_ref()
                    .is_err_and(|error| error == "git command canceled");
                complete(&key, &owner, 0, result);
                done_tx.send(canceled).unwrap();
            });
            let accept = || {
                let socket = runtime
                    .block_on(async { tokio::time::timeout(limit, listener.accept()).await })
                    .unwrap()
                    .unwrap()
                    .0
                    .into_std()
                    .unwrap();
                socket.set_nonblocking(false).unwrap();
                socket.set_read_timeout(Some(limit)).unwrap();
                socket
            };
            #[cfg(windows)]
            if wait_for_parent {
                use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
                use windows_sys::Win32::{
                    Foundation::WAIT_OBJECT_0,
                    System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
                };
                let mut parent = accept();
                let mut pid = [0; 4];
                parent.read_exact(&mut pid).unwrap();
                let handle =
                    unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, u32::from_le_bytes(pid)) };
                assert!(!handle.is_null());
                let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
                parent.write_all(b"x").unwrap();
                assert_eq!(
                    unsafe {
                        WaitForSingleObject(handle.as_raw_handle(), limit.as_millis() as u32)
                    },
                    WAIT_OBJECT_0
                );
            }
            let mut socket = accept();
            let mut started = [0; 7];
            socket.read_exact(&mut started).unwrap();
            assert_eq!(&started, b"started");
            drop(first);
            assert!(owns_load(&key, &owner));
            socket.write_all(b"p").unwrap();
            let mut alive = [0; 5];
            socket.read_exact(&mut alive).unwrap();
            assert_eq!(&alive, b"alive");
            assert_eq!(done_rx.try_recv(), Err(mpsc::TryRecvError::Empty));
            drop(survivor);
            let released = done_rx.recv_timeout(limit);
            if released.is_err() {
                let _ = socket.write_all(b"x");
            }
            worker.join().unwrap();
            assert_eq!(
                released,
                Ok(true),
                "{stage} read kept draining inherited output"
            );
            let closed = socket.read(&mut [0]);
            assert!(
                matches!(closed, Ok(0))
                    || closed.is_err_and(|e| e.kind() == std::io::ErrorKind::ConnectionReset)
            );
        });
        {
            let cache = CACHE.lock().unwrap();
            let entry = &cache.entries[&key];
            assert!(entry.loading.is_none());
            assert_eq!(entry.expires, expires);
            assert_eq!(entry.failures, 2);
            assert_eq!(entry.found.pr, json!({"number":37}));
        }
        std::fs::write(folder.join("retry"), "denied").unwrap();
        assert_eq!(find(&folder, &lookup).err().as_deref(), Some(auth_failure));
        if matches!(stage, "github-output" | "origin-output") {
            let forge = stage.strip_suffix("-output").unwrap();
            assert!(folder.join(format!("{forge}-retried")).exists());
            return;
        }
        std::fs::write(folder.join("retry"), "success").unwrap();
        assert!(load(&folder, &lookup, &key).pr.is_null());
        assert_eq!(CACHE.lock().unwrap().entries[&key].failures, 0);
    }

    #[test]
    fn started_http_read_obeys_shared_demand() {
        use std::io::{Read, Write};
        for body_started in [false, true] {
            for cancel_final in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let folder = std::fs::canonicalize(dir.path()).unwrap();
                let key = format!("{}\0http\0\0", folder.display());
                let first = retain(&folder);
                let survivor = retain(&folder);
                let owner = Arc::new(());
                let mut entry = empty_entry();
                entry.loading = Some(owner.clone());
                CACHE.lock().unwrap().entries.insert(key.clone(), entry);
                let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let url = format!("http://{}/read", listener.local_addr().unwrap());
                let worker_key = key.clone();
                let (done_tx, done_rx) = std::sync::mpsc::channel();
                let worker = std::thread::spawn(move || {
                    let result = super::super::pull_requests::read_http::request(
                        &url,
                        "fixture",
                        None,
                        &|| !owns_load(&worker_key, &owner),
                    );
                    let canceled = result.as_ref().is_err_and(|e| e == "git command canceled");
                    complete(&worker_key, &owner, 0, result.map(|_| Found::default()));
                    done_tx.send(canceled).unwrap();
                });
                listener.set_nonblocking(true).unwrap();
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                let mut socket = runtime.block_on(async {
                    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                    tokio::time::timeout(Duration::from_secs(5), listener.accept())
                        .await
                        .unwrap()
                        .unwrap()
                        .0
                        .into_std()
                        .unwrap()
                });
                socket.set_nonblocking(false).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    socket.read_exact(&mut byte).unwrap();
                    request.push(byte[0]);
                }
                assert!(
                    String::from_utf8(request)
                        .unwrap()
                        .starts_with("GET /read HTTP/1.1")
                );
                if body_started {
                    socket
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{",
                        )
                        .unwrap();
                }
                drop(first);
                assert!(CACHE.lock().unwrap().entries[&key].loading.is_some());
                assert!(matches!(
                    done_rx.try_recv(),
                    Err(std::sync::mpsc::TryRecvError::Empty)
                ));
                let answer = if cancel_final {
                    drop(survivor);
                    let answer = done_rx.recv_timeout(Duration::from_secs(5));
                    if answer.is_err() {
                        let _ = socket.shutdown(std::net::Shutdown::Both);
                    }
                    answer
                } else {
                    socket
                        .write_all(if body_started {
                            b"}"
                        } else {
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}"
                        })
                        .unwrap();
                    let answer = done_rx.recv_timeout(Duration::from_secs(5));
                    drop(survivor);
                    answer
                };
                worker.join().unwrap();
                let mut byte = [0];
                let eof = socket.read(&mut byte);
                assert!(
                    matches!(eof, Ok(0))
                        || eof.is_err_and(|e| matches!(
                            e.kind(),
                            std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::ConnectionAborted
                        ))
                );
                let entry = CACHE.lock().unwrap().entries.remove(&key).unwrap();
                assert_eq!(answer.unwrap(), cancel_final);
                assert_eq!(entry.failures, 0);
                assert!(entry.loading.is_none());
                if cancel_final {
                    assert!(entry.expires <= Instant::now());
                }
            }
        }
    }

    fn hosted_http_lookup_fixture() {
        use std::io::{Read, Write};
        for body_started in [false, true] {
            for cancel_final in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let folder = std::fs::canonicalize(dir.path()).unwrap();
                let key = format!("{}\0http\0\0", folder.display());
                let first = retain(&folder);
                let survivor = retain(&folder);
                let owner = Arc::new(());
                let mut entry = empty_entry();
                entry.loading = Some(owner.clone());
                CACHE.lock().unwrap().entries.insert(key.clone(), entry);
                let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let url = format!("http://{}/2.0", listener.local_addr().unwrap());
                // This runs only in the single-test child process, before its worker starts.
                unsafe {
                    std::env::set_var("T3CODE_BITBUCKET_API_BASE_URL", url);
                }
                std::fs::write(folder.join("blocked-stage"), "bitbucket-http").unwrap();
                let worker_key = key.clone();
                let (done_tx, done_rx) = std::sync::mpsc::channel();
                let worker = std::thread::spawn(move || {
                    let result = find_with_cancel(
                        &folder,
                        &Lookup {
                            branch: "child".into(),
                            upstream: Some("origin/child".into()),
                            default: None,
                        },
                        &|| !owns_load(&worker_key, &owner),
                    );
                    let canceled = result.as_ref().is_err_and(|e| e == "git command canceled");
                    complete(&worker_key, &owner, 0, result.map(|_| Found::default()));
                    done_tx.send(canceled).unwrap();
                });
                listener.set_nonblocking(true).unwrap();
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                let mut socket = runtime.block_on(async {
                    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                    tokio::time::timeout(Duration::from_secs(5), listener.accept())
                        .await
                        .unwrap()
                        .unwrap()
                        .0
                        .into_std()
                        .unwrap()
                });
                socket.set_nonblocking(false).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    socket.read_exact(&mut byte).unwrap();
                    request.push(byte[0]);
                }
                assert!(
                    String::from_utf8(request)
                        .unwrap()
                        .starts_with("GET /2.0/repositories/fixture/repository/pullrequests?")
                );
                if body_started {
                    socket
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\nConnection: close\r\n\r\n{",
                        )
                        .unwrap();
                }
                drop(first);
                assert!(CACHE.lock().unwrap().entries[&key].loading.is_some());
                assert!(matches!(
                    done_rx.try_recv(),
                    Err(std::sync::mpsc::TryRecvError::Empty)
                ));
                let answer = if cancel_final {
                    drop(survivor);
                    let answer = done_rx.recv_timeout(Duration::from_secs(5));
                    if answer.is_err() {
                        let _ = socket.shutdown(std::net::Shutdown::Both);
                    }
                    answer
                } else {
                    socket
                        .write_all(if body_started {
                            b"\"values\":[]}"
                        } else {
                            b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\nConnection: close\r\n\r\n{\"values\":[]}"
                        })
                        .unwrap();
                    let answer = done_rx.recv_timeout(Duration::from_secs(5));
                    drop(survivor);
                    answer
                };
                worker.join().unwrap();
                let mut byte = [0];
                let eof = socket.read(&mut byte);
                assert!(
                    matches!(eof, Ok(0))
                        || eof.is_err_and(|e| matches!(
                            e.kind(),
                            std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::ConnectionAborted
                        ))
                );
                let entry = CACHE.lock().unwrap().entries.remove(&key).unwrap();
                assert_eq!(answer.unwrap(), cancel_final);
                assert_eq!(entry.failures, 0);
                assert!(entry.loading.is_none());
                if cancel_final {
                    assert!(entry.expires <= Instant::now());
                }
            }
        }
    }

    #[test]
    fn shared_loader_release_is_neutral_and_stale_completion_cannot_publish() {
        let dir = tempfile::tempdir().unwrap();
        let folder = std::fs::canonicalize(dir.path()).unwrap();
        let key = format!("{}\0feature\0\0", folder.display());
        let first = retain(&folder);
        let survivor = retain(&folder);
        let old = Arc::new(());
        {
            let mut cache = CACHE.lock().unwrap();
            let mut entry = empty_entry();
            entry.loading = Some(old.clone());
            cache.entries.insert(key.clone(), entry);
        }
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (finish_tx, finish_rx) = std::sync::mpsc::channel();
        let worker_key = key.clone();
        let worker_owner = old.clone();
        let worker = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            finish_rx.recv().unwrap();
            complete(&worker_key, &worker_owner, 0, Err("released worker".into()));
        });
        started_rx.recv().unwrap();
        drop(first);
        assert!(CACHE.lock().unwrap().entries[&key].loading.is_some());
        let found = complete(
            &key,
            &old,
            0,
            Ok(Found {
                pr: json!({"state":"open", "number":7}),
                head_sha: None,
            }),
        );
        assert_eq!(found.pr["number"], 7);
        {
            let mut cache = CACHE.lock().unwrap();
            let entry = cache.entries.get_mut(&key).unwrap();
            assert_eq!(entry.found.pr["number"], 7);
            entry.expires = Instant::now();
            entry.loading = Some(old.clone());
        }
        // An ordinary fresh caller retains the same folder while a subscription leaves.
        let ordinary = retain(&folder);
        drop(survivor);
        assert!(CACHE.lock().unwrap().entries[&key].loading.is_some());
        drop(ordinary);
        {
            let cache = CACHE.lock().unwrap();
            let entry = &cache.entries[&key];
            assert!(entry.loading.is_none(), "final release kept loading");
            assert_eq!(entry.failures, 0);
            assert!(entry.expires <= Instant::now());
        }
        let newer = Arc::new(());
        CACHE.lock().unwrap().entries.get_mut(&key).unwrap().loading = Some(newer.clone());
        finish_tx.send(()).unwrap();
        worker.join().unwrap();
        {
            let cache = CACHE.lock().unwrap();
            let entry = &cache.entries[&key];
            assert!(Arc::ptr_eq(entry.loading.as_ref().unwrap(), &newer));
            assert_eq!(entry.failures, 0);
        }
        complete(&key, &newer, 0, Err("genuine failure".into()));
        {
            let mut cache = CACHE.lock().unwrap();
            let entry = cache.entries.get_mut(&key).unwrap();
            assert!(entry.loading.is_none());
            assert_eq!(entry.failures, 1);
            assert!(entry.expires > Instant::now());
            entry.expires = Instant::now();
            entry.loading = Some(newer.clone());
        }
        complete(
            &key,
            &newer,
            0,
            Ok(Found {
                pr: json!({"state":"open"}),
                head_sha: None,
            }),
        );
        let entry = CACHE.lock().unwrap().entries.remove(&key).unwrap();
        assert_eq!(entry.failures, 0);
        assert_eq!(entry.found.pr["state"], "open");
    }

    #[test]
    fn a_git_action_expires_what_that_folder_holds() {
        let later = Instant::now() + NO_OPEN_TTL;
        for key in ["forget/here\0main\0\0", "forget/there\0main\0\0"] {
            let entry = Entry {
                found: Found::default(),
                expires: later,
                failures: 0,
                loading: None,
                actions: 0,
            };
            CACHE.lock().unwrap().entries.insert(key.to_owned(), entry);
        }
        forget("forget/here");
        let cache = CACHE.lock().unwrap();
        assert!(cache.entries["forget/here\0main\0\0"].expires < later);
        assert_eq!(cache.entries["forget/there\0main\0\0"].expires, later);
    }

    fn node(number: u64, state: &str, updated: &str, repository: &str, cross: bool) -> Candidate {
        let owner = repository.split('/').next().unwrap();
        candidate(&json!({
            "number": number, "title": "t", "url": "u", "baseRefName": "main",
            "headRefName": "feature", "state": state, "updatedAt": updated,
            "isCrossRepository": cross, "headRepository": {"nameWithOwner": repository},
            "headRepositoryOwner": {"login": owner},
        }))
        .unwrap()
    }

    fn head(repository: &str, cross: bool) -> Head {
        Head {
            branch: "feature".into(),
            repository: Some(repository.into()),
            cross,
            ..Head::default()
        }
    }

    #[test]
    fn an_open_match_wins_over_a_newer_merged_one_and_forks_are_left_out() {
        let found = latest(
            vec![
                node(1, "MERGED", "2026-03-01T00:00:00Z", "acme/app", false),
                node(2, "OPEN", "2026-01-01T00:00:00Z", "Acme/App", false),
                node(3, "OPEN", "2026-02-01T00:00:00Z", "other/app", true),
            ],
            &head("acme/app", false),
        )
        .unwrap();
        assert_eq!(found.number, 2);
        assert_eq!(found.pr["updatedAt"], "2026-01-01T00:00:00.000Z");
        assert!(found.pr.get("isDraft").is_none());
    }

    #[test]
    fn a_fork_head_matches_only_its_own_repository() {
        let fork = head("me/app", true);
        assert!(matches(
            &node(1, "OPEN", "2026-01-01T00:00:00Z", "me/app", true),
            &fork
        ));
        assert!(!matches(
            &node(2, "OPEN", "2026-01-01T00:00:00Z", "me/app", false),
            &fork
        ));
        assert!(!matches(
            &node(3, "OPEN", "2026-01-01T00:00:00Z", "you/app", true),
            &fork
        ));
    }

    #[test]
    fn the_target_is_the_marked_remote_else_upstream() {
        let remotes = [
            (
                "origin".to_owned(),
                "git@github.com-work:me/app.git".to_owned(),
            ),
            (
                "upstream".to_owned(),
                "https://github.com/acme/app".to_owned(),
            ),
        ];
        assert_eq!(base_repository(&remotes, "").unwrap().owner, "acme");
        let marked = "remote.origin.gh-resolved base";
        assert_eq!(base_repository(&remotes, marked).unwrap().owner, "me");
        let local = [("origin".to_owned(), "../app.git".to_owned())];
        assert_eq!(base_repository(&local, ""), None);
    }
}
