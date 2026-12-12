//! The pull request step of `git.runStackedAction`, for GitHub.

use super::git_message::{self, Range};
use super::git_vcs::{git_cmd, vcs_refresh_status};
use super::pull_requests::{github_rest, github_token};
use super::{git_pr, git_push};
use serde_json::{Value, json};
use std::path::Path;

const TEMPLATE_FILES: [&str; 2] = ["pull_request_template.md", "pull_request_template.txt"];
const TEMPLATE_MAX: usize = 8_000;

fn output(dir: &Path, args: &[&str]) -> Option<String> {
    let (0, out, _) = git_cmd(dir, args).ok()? else {
        return None;
    };
    Some(out.trim().to_owned()).filter(|out| !out.is_empty())
}

fn refused(cwd: &str, detail: &str) -> Value {
    json!({"_tag":"GitManagerError","operation":"runPrStep","cwd":cwd,"detail":detail})
}

fn provider_error(cwd: &str, operation: &str, error: &Value) -> Value {
    let detail = error["detail"]
        .as_str()
        .map_or_else(|| error.to_string(), str::to_owned);
    json!({
        "_tag":"SourceControlProviderError","provider":"github","operation":operation,
        "cwd":cwd,"detail":detail,
    })
}

/// Whether the checkout's pull requests go to GitHub.
pub(super) fn supported(dir: &Path) -> bool {
    git_pr::target(dir, "HEAD", None, None).is_some()
}

/// Whether a pull request needs `branch` pushed first.
pub(super) fn needs_push(dir: &Path, branch: Option<String>) -> bool {
    let Ok(status) = vcs_refresh_status(dir, false) else {
        return true;
    };
    status["hasUpstream"] != true
        || status["aheadCount"].as_u64().unwrap_or(0) > 0
        // A current upstream says nothing about a separate push remote, which may lack HEAD.
        || branch.is_some_and(|branch| {
            git_push::destination(dir, &branch).is_some_and(|(_, _, elsewhere)| elsewhere)
        })
}

fn upstream(dir: &Path, branch: &str) -> Option<String> {
    let spec = format!("{branch}@{{upstream}}");
    output(
        dir,
        &["rev-parse", "--abbrev-ref", "--symbolic-full-name", &spec],
    )
}

/// The branch a pull request from `branch` merges into, and the ref to compare it with.
fn base(
    dir: &Path,
    branch: &str,
    upstream: Option<&str>,
    target: &git_pr::Target,
    token: Option<&str>,
) -> (String, String) {
    let config = |key: &str| output(dir, &["config", "--get", &format!("branch.{branch}.{key}")]);
    let exists = |reference: &str| {
        output(
            dir,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                "--end-of-options",
                reference,
            ],
        )
        .is_some()
    };
    let without_remote =
        |reference: &str| reference.split_once('/').map(|(_, name)| name.to_owned());
    if let Some(recorded) = config("t3-merge-base-ref")
        && exists(&recorded)
    {
        let name = recorded
            .strip_prefix("refs/heads/")
            .map(str::to_owned)
            .or_else(|| {
                recorded
                    .strip_prefix("refs/remotes/")
                    .and_then(without_remote)
            });
        if let Some(name) = name {
            return (name, recorded);
        }
    }
    if let Some(configured) = config("t3-merge-base").or_else(|| config("gh-merge-base")) {
        if exists(&format!("refs/heads/{configured}")) {
            return (configured.clone(), configured);
        }
        let remote = format!("refs/remotes/{configured}");
        if exists(&remote)
            && let Some(name) = without_remote(&configured)
        {
            return (name, remote);
        }
        return (configured.clone(), configured);
    }
    if !target.cross()
        && let Some(upstream) = upstream
        && let Some(name) = target
            .remote()
            .and_then(|remote| upstream.strip_prefix(&format!("{remote}/")))
        && name != branch
    {
        return (name.to_owned(), name.to_owned());
    }
    let path = format!("/repos/{}/{}", target.owner, target.name);
    let from_forge = token
        .and_then(|token| github_rest("GET", &target.host, token, &path, None).ok())
        .and_then(|repository| repository["default_branch"].as_str().map(str::to_owned));
    let name = from_forge
        .or_else(|| super::git_vcs::default_branch(dir))
        .unwrap_or_else(|| "main".into());
    (name.clone(), name)
}

/// Refuses to open a pull request from the base branch itself, unless one is already open.
pub(super) fn require_head_is_not_base(
    state: &Path,
    dir: &Path,
    cwd: &str,
    branch: &str,
) -> Result<(), Value> {
    let Some((remote, published, _)) = git_push::destination(dir, branch) else {
        return Ok(());
    };
    let reference = format!("{remote}/{published}");
    let Some(target) = git_pr::target(dir, branch, Some(&reference), Some(&remote)) else {
        return Ok(());
    };
    if target.cross() {
        return Ok(());
    }
    let token = github_token(state, &target.host).ok();
    let upstream = upstream(dir, branch);
    let (name, _) = base(dir, branch, upstream.as_deref(), &target, token.as_deref());
    if name != published {
        return Ok(());
    }
    if let Some(token) = &token
        && target
            .open(token)
            .map_err(|e| provider_error(cwd, "listChangeRequests", &e))?
            .is_some()
    {
        return Ok(());
    }
    Err(json!({
        "_tag":"GitManagerError","operation":"runStackedAction","cwd":cwd,
        "detail":format!("{name} is the base branch. Check out a feature branch to create a PR."),
    }))
}

fn existing(status: &str, pr: &Value) -> Value {
    json!({
        "status":status,"url":pr["url"],"number":pr["number"],"baseBranch":pr["baseRef"],
        "headBranch":pr["headRef"],"title":pr["title"],
    })
}

/// Opens a pull request for the checked out branch and returns the action's `pr` result.
pub(super) fn open(
    state: &Path,
    project: Option<&str>,
    dir: &Path,
    cwd: &str,
    expected: Option<&str>,
    push: &Value,
    emit: &mut dyn FnMut(Value),
) -> Result<Value, Value> {
    let head = output(dir, &["symbolic-ref", "--quiet", "--short", "HEAD"]);
    if let Some(expected) = expected
        && head.as_deref() != Some(expected)
    {
        return Err(json!({
            "_tag":"GitManagerError","operation":"createPullRequest","cwd":cwd,
            "detail":format!("{expected} is no longer checked out at {cwd}. No pull request was opened. Try again."),
        }));
    }
    let Some(branch) = head else {
        return Err(refused(
            cwd,
            "Cannot create a pull request from detached HEAD.",
        ));
    };
    let upstream = upstream(dir, &branch);
    if upstream.is_none() {
        return Err(refused(
            cwd,
            "Current branch has not been pushed. Push before creating a PR.",
        ));
    }
    // A configured push remote receives the commits while the branch keeps tracking its
    // upstream, so the pull request's head is the push remote's branch.
    let pushed = push["pushRemote"]
        .as_str()
        .zip(push["upstreamBranch"].as_str());
    let (remote, reference) = match pushed {
        Some((remote, reference)) => (Some(remote), Some(reference)),
        None => (None, upstream.as_deref()),
    };
    let target = git_pr::target(dir, &branch, reference, remote)
        .ok_or_else(|| refused(cwd, "This server can only open pull requests on GitHub."))?;
    let token = github_token(state, &target.host)
        .map_err(|e| provider_error(cwd, "listChangeRequests", &e))?;
    let lookup = || {
        target
            .open(&token)
            .map_err(|e| provider_error(cwd, "listChangeRequests", &e))
    };
    if let Some(pr) = lookup()? {
        return Ok(existing("opened_existing", &pr));
    }
    if pushed.is_none() {
        let ahead = output(dir, &["rev-list", "--count", "@{upstream}..HEAD"])
            .and_then(|count| count.parse::<u64>().ok())
            .unwrap_or(0);
        if ahead > 0 {
            let plural = if ahead == 1 { "" } else { "s" };
            return Err(refused(
                cwd,
                &format!(
                    "The branch has {ahead} unpushed commit{plural}. Push before opening the PR."
                ),
            ));
        }
    }
    let (base_branch, base_ref) = base(dir, &branch, upstream.as_deref(), &target, Some(&token));
    emit(json!({"kind":"phase_started","phase":"pr","label":"Generating PR content..."}));
    let range = range_ref(dir, &base_ref);
    let settings = crate::provider_jobs::settings(state)
        .map_err(|_| refused(cwd, "Failed to get server settings."))?;
    let follow = git_message::style(&settings, project)["followChangeRequestTemplates"] != false;
    let diff = |args: &[&str]| {
        let range = format!("{range}...HEAD");
        let args = [
            &["-c", "diff.relative=false", "diff", "--no-color"][..],
            args,
            &["--end-of-options", &range],
        ]
        .concat();
        output(dir, &args).unwrap_or_default()
    };
    let commits = format!("{range}..HEAD");
    let log = [
        "log",
        "--oneline",
        "--no-color",
        "--no-decorate",
        "--no-show-signature",
        "--end-of-options",
        &commits,
    ];
    let content = Range {
        base: &base_branch,
        head: target.head_branch(),
        commits: output(dir, &log).unwrap_or_default(),
        stat: diff(&["--stat"]),
        patch: diff(&["--no-ext-diff", "--no-textconv", "--patch", "--minimal"]),
        template: follow.then(|| template(dir, &range)).flatten(),
    };
    let (title, body) = git_message::change_request(state, project, dir, &content)?;
    emit(json!({"kind":"phase_started","phase":"pr","label":"Creating pull request..."}));
    let path = format!("/repos/{}/{}/pulls", target.owner, target.name);
    let request = json!({
        "base":base_branch,"head":target.selector(),"title":title,"body":body,
        "maintainer_can_modify":true,
    });
    github_rest("POST", &target.host, &token, &path, Some(request))
        .map_err(|e| provider_error(cwd, "createChangeRequest", &e))?;
    // The pull request exists by now, so a failed lookup only loses its metadata.
    Ok(match lookup() {
        Ok(Some(pr)) => existing("created", &pr),
        _ => json!({
            "status":"created","baseBranch":base_branch,"headBranch":target.head_branch(),
            "title":title,
        }),
    })
}

/// The base's remote copy, which a stale local branch can be behind.
fn range_ref(dir: &Path, base: &str) -> String {
    if base.starts_with("refs/") {
        return base.to_owned();
    }
    let remotes = output(dir, &["remote"]).unwrap_or_default();
    let remote = remotes
        .lines()
        .find(|name| *name == "origin")
        .or_else(|| remotes.lines().next());
    remote
        .and_then(|remote| {
            let reference = format!("refs/remotes/{remote}/{base}^{{commit}}");
            output(dir, &["rev-parse", "--verify", "--quiet", &reference])
        })
        .unwrap_or_else(|| base.to_owned())
}

/// The repository's pull request template as committed at `treeish`, when it has exactly one
/// to go by. Committed blobs only: a worktree path can be a symlink out of the checkout.
fn template(dir: &Path, treeish: &str) -> Option<String> {
    let list = |args: &[&str]| {
        output(dir, &[&["ls-tree", "-z", "--full-tree"][..], args].concat()).unwrap_or_default()
    };
    let nested = [
        "-r",
        treeish,
        "--",
        ".github",
        "docs",
        "PULL_REQUEST_TEMPLATE",
        "pull_request_template",
    ];
    let listed = format!("{}{}", list(&[treeish]), list(&nested));
    let files: Vec<(&str, &str)> = listed
        .split('\0')
        .filter_map(|record| {
            let (entry, path) = record.split_once('\t')?;
            let mut entry = entry.split(' ');
            let mode = entry.next()?;
            let object = entry.nth(1)?;
            matches!(mode, "100644" | "100755").then_some((path, object))
        })
        .collect();
    let read = |object: &str| {
        let text = output(dir, &["cat-file", "blob", object])?;
        Some(match text.char_indices().nth(TEMPLATE_MAX) {
            None => text,
            Some((end, _)) => format!("{}\n\n[truncated]", &text[..end]),
        })
    };
    for location in [".github/", "", "docs/"] {
        for name in TEMPLATE_FILES {
            let path = format!("{location}{name}");
            let found = files
                .iter()
                .filter(|(file, _)| file.eq_ignore_ascii_case(&path))
                .find_map(|(_, object)| read(object));
            if found.is_some() {
                return found;
            }
        }
    }
    for location in [".github/", "", "docs/"] {
        for name in ["PULL_REQUEST_TEMPLATE", "pull_request_template"] {
            let prefix = format!("{location}{name}/");
            let mut found = files.iter().filter_map(|(file, object)| {
                let rest = file.strip_prefix(&prefix)?.to_ascii_lowercase();
                (!rest.contains('/') && (rest.ends_with(".md") || rest.ends_with(".txt")))
                    .then(|| read(object))?
            });
            if let Some(first) = found.next() {
                return found.next().is_none().then_some(first);
            }
        }
    }
    None
}
