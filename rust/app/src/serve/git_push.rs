//! Node's `GitVcsDriverCore.pushCurrentBranch`: where the checked out branch is published, when
//! there is nothing to send, and the upstream the push leaves behind.

use super::git_vcs::{git_cmd, git_cmd_timeout, git_error};
use super::{git_branch, git_fetch};
use regex::Regex;
use serde_json::{Value, json};
use std::{path::Path, sync::LazyLock, time::Duration};

/// Node gives a push no deadline; this only reaps one that hangs.
const PUSH_TIMEOUT: Duration = Duration::from_secs(60 * 60);
const PUSH: &str = "GitVcsDriver.pushCurrentBranch";

struct Upstream {
    /// `origin/main`, or the branch name of a local upstream.
    reference: String,
    remote: String,
    branch: String,
}

struct Destination {
    remote: String,
    branch: String,
    /// False only when HEAD goes to the head of its current upstream.
    publishes: bool,
    upstream: Option<Upstream>,
    /// Set when the branch goes somewhere else than it is pulled from.
    push_remote: Option<String>,
}

struct Repo<'a> {
    dir: &'a Path,
}

impl Repo<'_> {
    fn output(&self, args: &[&str]) -> Option<String> {
        match git_cmd(self.dir, args) {
            Ok((0, out, _)) => Some(out.trim().to_owned()),
            _ => None,
        }
    }

    fn ok(&self, args: &[&str]) -> bool {
        self.output(args).is_some()
    }

    fn config(&self, key: &str) -> Option<String> {
        self.output(&["config", "--get", key])
            .filter(|value| !value.is_empty())
    }

    fn remotes(&self) -> Vec<String> {
        self.output(&["remote"])
            .unwrap_or_default()
            .lines()
            .map(|line| line.trim().to_owned())
            .filter(|line| !line.is_empty())
            .collect()
    }

    fn configured_push_remote(&self, branch: &str) -> Option<String> {
        self.config(&format!("branch.{branch}.pushRemote"))
            .or_else(|| self.config("remote.pushDefault"))
    }

    fn push_remote(&self, branch: &str, fallback: Option<&str>) -> Option<String> {
        self.configured_push_remote(branch)
            .or_else(|| fallback.map(str::to_owned))
            .or_else(|| {
                let remotes = self.remotes();
                remotes
                    .iter()
                    .find(|name| *name == "origin")
                    .or_else(|| remotes.first())
                    .cloned()
            })
    }

    fn upstream(&self, branch: &str) -> Option<Upstream> {
        let spec = format!("{branch}@{{upstream}}");
        let full = self.output(&["rev-parse", "--symbolic-full-name", &spec])?;
        let reference = full
            .strip_prefix("refs/remotes/")
            .or_else(|| full.strip_prefix("refs/heads/"))
            .unwrap_or(&full)
            .to_owned();
        if reference.is_empty() || reference == spec {
            return None;
        }
        // The longest remote name wins, as remote names may hold slashes.
        let mut remotes = self.remotes();
        remotes.sort_by_key(|name| std::cmp::Reverse(name.len()));
        let (remote, head) = remotes
            .iter()
            .find_map(|remote| {
                let rest = reference.strip_prefix(remote.as_str())?.strip_prefix('/')?;
                Some((remote.clone(), rest.to_owned()))
            })
            .or_else(|| {
                let (remote, rest) = reference.split_once('/')?;
                Some((remote.to_owned(), rest.to_owned()))
            })?;
        Some(Upstream {
            reference,
            remote,
            branch: head,
        })
    }

    /// The name `branch` is published under, without a `<remote>/` it was named with.
    fn publish_name(branch: &str, remote: &str) -> String {
        branch
            .strip_prefix(remote)
            .and_then(|rest| rest.strip_prefix('/'))
            .filter(|rest| !rest.is_empty())
            .unwrap_or(branch)
            .to_owned()
    }

    fn destination(&self, branch: &str, has_upstream: bool) -> Option<Destination> {
        let configured = self.config(&format!("branch.{branch}.remote"));
        if !has_upstream {
            // A deleted upstream keeps its config: republish to it when it was this branch's own,
            // otherwise it was the base, so keep that before publishing.
            let mut gone = None;
            let mut gone_base = None;
            let merge = self.config(&format!("branch.{branch}.merge"));
            if let Some(merge) = merge.as_deref().and_then(|m| m.strip_prefix("refs/heads/"))
                && let Some(remote) = configured.as_deref().filter(|remote| *remote != ".")
            {
                let reference = format!("{remote}/{merge}");
                if is_alias_of_head(branch, merge, &reference) {
                    gone = Some((remote.to_owned(), merge.to_owned()));
                } else {
                    gone_base = Some(Upstream {
                        reference,
                        remote: remote.to_owned(),
                        branch: merge.to_owned(),
                    });
                }
            }
            let remote = self.push_remote(branch, gone.as_ref().map(|(r, _)| r.as_str()))?;
            let name = match gone {
                Some((_, name)) => name,
                // A gone local upstream still gets the full local name, as below.
                None if configured.as_deref() == Some(".") => branch.to_owned(),
                None => Self::publish_name(branch, &remote),
            };
            return Some(Destination {
                remote,
                branch: name,
                publishes: true,
                upstream: gone_base,
                push_remote: None,
            });
        }
        if configured.as_deref() == Some(".") {
            let local = self.upstream(branch).map(|u| u.reference).or_else(|| {
                self.config(&format!("branch.{branch}.merge"))
                    .and_then(|m| m.strip_prefix("refs/heads/").map(str::to_owned))
            })?;
            // A local upstream is a base; publish under the full local name so `origin/main`
            // never lands on remote `main`.
            let remote = self.push_remote(branch, None)?;
            return Some(Destination {
                remote,
                branch: branch.to_owned(),
                publishes: true,
                upstream: Some(Upstream {
                    reference: local.clone(),
                    remote: ".".into(),
                    branch: local,
                }),
                push_remote: None,
            });
        }
        let upstream = self.upstream(branch)?;
        if is_alias_of_head(branch, &upstream.branch, &upstream.reference) {
            // A fork workflow pushes to the configured push remote and keeps the upstream for
            // pulls, as plain `git push` does.
            let push_remote = self
                .configured_push_remote(branch)
                .filter(|remote| *remote != upstream.remote);
            return Some(Destination {
                remote: push_remote
                    .clone()
                    .unwrap_or_else(|| upstream.remote.clone()),
                branch: upstream.branch.clone(),
                publishes: false,
                upstream: Some(upstream),
                push_remote,
            });
        }
        let remote = self
            .push_remote(branch, None)
            .unwrap_or_else(|| upstream.remote.clone());
        Some(Destination {
            branch: Self::publish_name(branch, &remote),
            remote,
            publishes: true,
            upstream: Some(upstream),
            push_remote: None,
        })
    }

    /// A fetch reads only a remote's first url, while a push writes every push url, so a fetched
    /// ref says something about the push destination only when those are the same one.
    fn pushes_only_to_fetch_url(&self, remote: &str) -> bool {
        let urls = |args: &[&str]| match git_cmd(self.dir, args) {
            Ok((0, out, _)) => Some(out),
            _ => None,
        };
        let fetch = urls(&["remote", "get-url", "--", remote]);
        fetch.is_some() && fetch == urls(&["remote", "get-url", "--push", "--all", "--", remote])
    }

    fn contains_head(&self, remote_ref: &str, head: &str) -> bool {
        let reference = format!("refs/remotes/{remote_ref}");
        self.ok(&["merge-base", "--is-ancestor", head, &reference])
    }

    /// `push -u` exits 0 without the upstream when another writer holds the config lock.
    fn record_upstream(&self, branch: &str, remote: &str, published: &str) -> bool {
        let set =
            |key: &str, value: &str| self.ok(&["config", &format!("branch.{branch}.{key}"), value]);
        if !set("merge", &format!("refs/heads/{published}")) || !set("remote", remote) {
            return false;
        }
        let rebase = self.config("branch.autoSetupRebase");
        !matches!(rebase.as_deref(), Some("always" | "remote")) || set("rebase", "true")
    }

    fn push(&self, operation: &str, args: &[&str]) -> Result<(), Value> {
        let cwd = self.dir.to_string_lossy();
        let (code, out, err) = git_cmd_timeout(self.dir, args, PUSH_TIMEOUT)
            .map_err(|e| git_error(operation, "git", &cwd, &e, None))?;
        if code == 0 {
            return Ok(());
        }
        let reason = classify(&err);
        let detail = match reason {
            Some("push_rejected_by_remote") => {
                "The remote rejected the push. Push this branch from a terminal to see the server's message."
            }
            Some("push_rejected_non_fast_forward") => {
                "The remote has commits this branch doesn't have. Pull or rebase, then push again."
            }
            Some("config_locked") => {
                "Another Git process kept the repository's config locked. Wait for it to finish, then retry."
            }
            _ => "Git command exited with a non-zero status.",
        };
        let mut error = command_error(operation, &cwd, args.len(), detail);
        if let Some(reason) = reason {
            error["reason"] = reason.into();
        }
        error["exitCode"] = code.into();
        error["stdoutLength"] = out.encode_utf16().count().into();
        error["stderrLength"] = err.encode_utf16().count().into();
        Err(error)
    }
}

/// Node's `GitCommandError`, which never quotes what Git said: it can hold credentials.
fn command_error(operation: &str, cwd: &str, arguments: usize, detail: &str) -> Value {
    json!({
        "_tag":"GitCommandError","operation":operation,"command":"git","cwd":cwd,
        "argumentCount":arguments,"detail":detail,
    })
}

/// The reason a push failed, read from Git's own diagnostics and never from a hook's or the
/// server's text.
fn classify(stderr: &str) -> Option<&'static str> {
    static PATTERNS: LazyLock<Vec<(Regex, &str)>> = LazyLock::new(|| {
        [
            (r"(?i)could not lock config file .+: File exists", "config_locked"),
            (
                r"(?i)authentication failed|could not read Username|could not read Password|permission denied \([a-z-]+(?:,[a-z-]+)*\)|permission denied, please try again",
                "authentication_failed",
            ),
            (r"(?i)host key verification failed", "host_key_unverified"),
            (
                r"(?i)could not read from remote repository|does not appear to be a git repository|repository .+ not found",
                "remote_unreachable",
            ),
            (r"(?im)^[ 	]*![ 	]+\[remote rejected\]", "push_rejected_by_remote"),
            (
                r"(?ims)^[ 	]*![ 	]+\[rejected\][^
]*\((?:non-fast-forward|fetch first)\).*^error: failed to push some refs",
                "push_rejected_non_fast_forward",
            ),
        ]
        .into_iter()
        .filter_map(|(pattern, reason)| Some((Regex::new(pattern).ok()?, reason)))
        .collect()
    });
    static DIAGNOSTIC: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"^(?:fatal|error):|^!\s|^\s+!\s").ok());
    static SSH_REFUSAL: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(r"(?i)Permission denied \((?:publickey|password|keyboard-interactive)|Permission denied, please try again|Host key verification failed").ok()
    });
    let matches =
        |regex: &Option<Regex>, line: &str| regex.as_ref().is_some_and(|r| r.is_match(line));
    let diagnostics: Vec<&str> = stderr
        .lines()
        .filter(|line| {
            matches(&DIAGNOSTIC, line)
                || (!line.starts_with("remote:") && matches(&SSH_REFUSAL, line))
        })
        .collect();
    let diagnostics = diagnostics.join(
        "
",
    );
    PATTERNS
        .iter()
        .find(|(pattern, _)| pattern.is_match(&diagnostics))
        .map(|(_, reason)| *reason)
}

// Differently named upstreams are bases, not publish targets; pushing HEAD there would write
// features to shared branches.
fn is_alias_of_head(branch: &str, upstream_branch: &str, upstream_ref: &str) -> bool {
    branch == upstream_branch
        || (branch.ends_with(&format!("/{upstream_branch}"))
            && upstream_ref.ends_with(&format!("/{branch}")))
}

/// Where a push of `branch` goes: the remote, the branch there, and whether a push remote
/// separate from the upstream takes it.
pub(super) fn destination(dir: &Path, branch: &str) -> Option<(String, String, bool)> {
    let repo = Repo { dir };
    let has_upstream = repo.upstream(branch).is_some();
    let found = repo.destination(branch, has_upstream)?;
    let elsewhere = found.push_remote.is_some();
    Some((found.remote, found.branch, elsewhere))
}

/// Pushes the checked out branch and returns the action's `push` result.
pub(super) fn push_current_branch(dir: &Path, expected: Option<&str>) -> Result<Value, Value> {
    let repo = Repo { dir };
    let cwd = dir.to_string_lossy().into_owned();
    let refused = |detail: String| command_error(PUSH, &cwd, 1, &detail);
    git_fetch::fetch(dir);
    let head = repo.output(&["symbolic-ref", "--quiet", "--short", "HEAD"]);
    if let Some(expected) = expected
        && head.as_deref() != Some(expected)
    {
        return Err(refused(format!(
            "{expected} is no longer checked out at {cwd}. Nothing was pushed."
        )));
    }
    let Some(branch) = head.filter(|branch| !branch.is_empty()) else {
        return Err(refused("Cannot push from detached HEAD.".into()));
    };
    // The branch read above is compared and pushed by its own ref, so a checkout that changes
    // meanwhile cannot send another branch's commits.
    let source = format!("refs/heads/{branch}");
    let upstream = repo.upstream(&branch);
    let has_upstream = upstream.is_some();
    let (mut ahead, mut behind) = (0u64, 0u64);
    let range = match has_upstream {
        true => format!("{source}...{branch}@{{upstream}}"),
        false => git_branch::base(dir, &branch, false)
            .map(|base| format!("{}..{source}", base.reference))
            .unwrap_or_default(),
    };
    if has_upstream {
        if let Some(counts) = repo.output(&["rev-list", "--left-right", "--count", &range]) {
            let mut counts = counts.split_whitespace().map(|n| n.parse().unwrap_or(0));
            ahead = counts.next().unwrap_or(0);
            behind = counts.next().unwrap_or(0);
        }
    } else if !range.is_empty() {
        ahead = repo
            .output(&["rev-list", "--count", "--end-of-options", &range])
            .and_then(|n| n.parse().ok())
            .unwrap_or(0);
    }
    let destination = repo.destination(&branch, has_upstream);
    let up_to_date = |upstream_branch: Option<String>, push_remote: Option<&str>| {
        let mut result = json!({"status":"skipped_up_to_date","branch":branch});
        if let Some(name) = upstream_branch {
            result["upstreamBranch"] = name.into();
        }
        if let Some(name) = push_remote {
            result["pushRemote"] = name.into();
        }
        Ok(result)
    };
    let no_delta = ahead == 0 && behind == 0;
    if no_delta && has_upstream {
        match destination.as_ref().and_then(|d| d.push_remote.as_deref()) {
            None => {
                // A local upstream and a separate push url both leave the destination unchecked.
                if destination.as_ref().is_none_or(|d| {
                    d.upstream.as_ref().is_none_or(|u| u.remote != ".")
                        && repo.pushes_only_to_fetch_url(&d.remote)
                }) {
                    return up_to_date(upstream.map(|u| u.reference), None);
                }
            }
            Some(remote) => {
                let name = destination.as_ref().map_or("", |d| d.branch.as_str());
                let refspec = format!("+refs/heads/{name}:refs/remotes/{remote}/{name}");
                let reference = format!("{remote}/{name}");
                // The local ref can be stale when the branch was deleted or rewound elsewhere.
                if repo.pushes_only_to_fetch_url(remote)
                    && repo.ok(&["fetch", "--quiet", "--no-tags", "--", remote, &refspec])
                    && repo.contains_head(&reference, &source)
                {
                    return up_to_date(Some(reference), Some(remote));
                }
            }
        }
    } else if no_delta && git_branch::base(dir, &branch, false).is_some() {
        let Some(d) = &destination else {
            return up_to_date(None, None);
        };
        // The configured diff base can contain HEAD while the publish branch is still behind.
        if repo.contains_head(&format!("{}/{}", d.remote, d.branch), &source)
            && repo.pushes_only_to_fetch_url(&d.remote)
        {
            return up_to_date(None, None);
        }
    }
    let local_upstream = repo.config(&format!("branch.{branch}.remote")).as_deref() == Some(".");
    if destination.is_none() && (!has_upstream || local_upstream) {
        return Err(refused(
            "Cannot push because no git remote is configured for this repository.".into(),
        ));
    }
    if let Some(d) = &destination {
        let refspec = format!("{source}:refs/heads/{}", d.branch);
        let args = ["push", "--", d.remote.as_str(), refspec.as_str()];
        let published = format!("{}/{}", d.remote, d.branch);
        if d.publishes {
            // Publishing retargets the upstream, so preserve its comparison base first.
            if let Some(upstream) = &d.upstream
                && repo
                    .config(&format!("branch.{branch}.t3-merge-base"))
                    .is_none()
                && repo
                    .config(&format!("branch.{branch}.gh-merge-base"))
                    .is_none()
            {
                let key = format!("branch.{branch}.t3-merge-base");
                repo.ok(&["config", &key, &upstream.branch]);
                let key = format!("branch.{branch}.t3-merge-base-ref");
                if repo.config(&key).is_none() {
                    let reference = if upstream.remote == "." {
                        format!("refs/heads/{}", upstream.branch)
                    } else {
                        format!("refs/remotes/{}", upstream.reference)
                    };
                    repo.ok(&["config", &key, &reference]);
                }
            }
            let operation = if d.upstream.is_some() {
                "GitVcsDriver.pushCurrentBranch.pushOwnBranch"
            } else {
                "GitVcsDriver.pushCurrentBranch.pushWithUpstream"
            };
            repo.push(operation, &args)?;
            return Ok(json!({
                "status":"pushed","branch":branch,"upstreamBranch":published,
                "setUpstream":repo.record_upstream(&branch, &d.remote, &d.branch),
            }));
        }
        if let Some(upstream) = &d.upstream {
            repo.push("GitVcsDriver.pushCurrentBranch.pushUpstream", &args)?;
            let mut result = json!({
                "status":"pushed","branch":branch,"setUpstream":false,
                "upstreamBranch":upstream.reference,
            });
            if let Some(remote) = &d.push_remote {
                result["upstreamBranch"] = published.into();
                result["pushRemote"] = remote.as_str().into();
            }
            return Ok(result);
        }
    }
    if expected.is_some() {
        // A plain push sends whatever is checked out now, which may no longer be that branch.
        return Err(refused(format!(
            "Could not resolve where to push {branch}. Nothing was pushed."
        )));
    }
    repo.push("GitVcsDriver.pushCurrentBranch.push", &["push"])?;
    let mut result = json!({"status":"pushed","branch":branch,"setUpstream":false});
    if let Some(upstream) = upstream {
        result["upstreamBranch"] = upstream.reference.into();
    }
    Ok(result)
}
