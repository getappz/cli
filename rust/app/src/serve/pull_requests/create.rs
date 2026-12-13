//! `pull_request_create`: push the thread's branch, then open its pull request or return the open one.
use super::{github_rest, github_token};
use crate::{
    provider_jobs::pull_request_links,
    serve::{auth::McpPrincipal, git_vcs::git_cmd, pull_request_ci::Target, pull_request_update},
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

const HOOKS_SKIPPED: &str = "The repository's push hooks were not run, because this client cannot ask a person to approve them.";
const LABELS_NOT_ADDED: &str =
    "Its labels could not be added. Add them with pull_request_update, which says why if it fails.";

/// Stdout of a git command that succeeded, trimmed; `None` when it failed or said nothing.
fn git(cwd: &Path, args: &[&str]) -> Option<String> {
    git_cmd(cwd, args)
        .ok()
        .filter(|(code, _, _)| *code == 0)
        .map(|(_, out, _)| out.trim().to_owned())
        .filter(|out| !out.is_empty())
}

fn common_dir(cwd: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(cwd.join(git(cwd, &["rev-parse", "--git-common-dir"])?)).ok()
}

fn worktree_of(cwd: &Path, branch: &str) -> Result<PathBuf, String> {
    let name = format!("refs/heads/{branch}");
    let listed = git(
        cwd,
        &[
            "for-each-ref",
            "--format=%(refname)%00%(worktreepath)",
            &name,
        ],
    )
    .unwrap_or_default();
    let path = listed
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{name}\0")))
        .ok_or_else(|| {
            format!("This repository has no local branch {branch}. Nothing was pushed.")
        })?;
    if path.is_empty() {
        return Err(format!(
            "{branch} is not checked out in any worktree of this repository. Nothing was pushed. Check it out in a worktree, then try again."
        ));
    }
    let worktree = PathBuf::from(path);
    // Git keeps the path of a worktree that was moved by hand, and anything may be there now.
    if common_dir(&worktree).is_none_or(|dir| Some(dir) != common_dir(cwd)) {
        return Err(format!(
            "{path}, where Git lists {branch}, is not a worktree of this repository now. Nothing was pushed. Run git worktree repair or prune, then try again."
        ));
    }
    Ok(worktree)
}

fn push_remote(cwd: &Path, branch: &str) -> Option<String> {
    let config = |key: &str| git(cwd, &["config", "--get", key]).filter(|value| value != ".");
    config(&format!("branch.{branch}.pushRemote"))
        .or_else(|| config("remote.pushDefault"))
        .or_else(|| config(&format!("branch.{branch}.remote")))
        .or_else(|| git(cwd, &["remote", "get-url", "origin"]).map(|_| "origin".into()))
}

/// The host and `owner/name` a remote pushes to.
fn pushes_to(url: &str) -> Option<(String, String)> {
    let (host, path) = match url::Url::parse(url) {
        Ok(url) if url.has_host() => (url.host_str()?.to_owned(), url.path().to_owned()),
        _ => {
            let (host, path) = url.split_once(':')?;
            (host.rsplit('@').next()?.to_owned(), path.to_owned())
        }
    };
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    path.contains('/')
        .then(|| (host.to_ascii_lowercase(), path.to_owned()))
}

/// Pushes the branch under its own name, never to whatever else it tracks. Without `hooks` none of
/// the repository's push hooks run. `Ok(true)` when a hook that exists was left out.
fn push(cwd: &Path, remote: &str, branch: &str, hooks: bool) -> Result<bool, String> {
    let head = git(cwd, &["rev-parse", "HEAD"]);
    if head.is_some()
        && head
            == git(
                cwd,
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    &format!("refs/remotes/{remote}/{branch}"),
                ],
            )
    {
        return Ok(false);
    }
    let skipped = !hooks
        && git(cwd, &["rev-parse", "--git-path", "hooks/pre-push"])
            .is_some_and(|hook| cwd.join(hook).is_file());
    let refspec = format!("refs/heads/{branch}:refs/heads/{branch}");
    let mut args = Vec::new();
    if !hooks {
        args.extend(["-c", "core.hooksPath=/dev/null"]);
    }
    args.extend(["push", "-u"]);
    if !hooks {
        args.push("--no-verify");
    }
    args.extend([remote, &refspec]);
    let (code, _, stderr) = git_cmd(cwd, &args)?;
    if code != 0 {
        let tail: Vec<char> = stderr.trim().chars().rev().take(2000).collect();
        let tail: String = tail.into_iter().rev().collect();
        return Err(format!("Could not push {branch}: {tail}"));
    }
    Ok(skipped)
}

/// The repository's push hooks are its owner's code, so only a Full access thread runs them.
fn may_run_hooks(thread: &Value, principal: &McpPrincipal) -> bool {
    let origin = &thread["linkOrigin"];
    principal.runtime_mode_ceiling == "full-access"
        && thread["runtimeMode"] == "full-access"
        && thread["interactionMode"] != "plan"
        && (origin.is_null() || origin["access"] == "full-access")
}

pub(crate) fn call(dir: &Path, args: &Value, principal: &McpPrincipal) -> Result<Value, String> {
    if args["private"] == true {
        return Err("GitHub has no private pull requests. Nothing was pushed. Leave out private to open a public one.".into());
    }
    let (host, repository) = pull_request_links::thread_repository(dir, principal)?;
    let (thread, root) = pull_request_links::thread_and_root(dir, principal)?;
    let own = thread["worktreePath"].as_str().unwrap_or(&root);
    let cwd = match args["head"].as_str() {
        Some(head) => worktree_of(Path::new(own), head)?,
        None => PathBuf::from(own),
    };
    let branch = git(&cwd, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .ok_or("Cannot create a pull request from detached HEAD.")?;
    if args["head"].as_str().is_some_and(|head| head != branch) {
        return Err("The worktree changed branch. Nothing was pushed.".into());
    }
    let remote = push_remote(&cwd, &branch).ok_or("This repository has no remote to push to.")?;
    let (_, push_repository) = git(&cwd, &["remote", "get-url", "--push", &remote])
        .and_then(|url| pushes_to(&url))
        .filter(|(to, _)| *to == host || *to == format!("ssh.{host}"))
        .ok_or_else(|| {
            format!("The remote {remote} is not a repository on {host}. Nothing was pushed.")
        })?;

    let token = github_token(dir, &host).map_err(detail)?;
    let rest = |method: &str, path: &str, body: Option<Value>| {
        github_rest(method, &host, &token, path, body).map_err(detail)
    };
    let base = match args["base"].as_str().map(str::to_owned).or_else(|| {
        git(
            &cwd,
            &["config", "--get", &format!("branch.{branch}.gh-merge-base")],
        )
    }) {
        Some(base) => base,
        None => rest("GET", &format!("/repos/{repository}"), None)?["default_branch"]
            .as_str()
            .ok_or("The repository has no default branch. Pass base.")?
            .to_owned(),
    };
    let same_repository = push_repository.eq_ignore_ascii_case(&repository);
    if base == branch && same_repository {
        return Err(format!(
            "{branch} is the base branch. Check out a feature branch to create a PR."
        ));
    }
    let skipped = push(&cwd, &remote, &branch, may_run_hooks(&thread, principal))?;

    let not_opened = |why: String| {
        format!(
            "{branch} was pushed to {push_repository}, but the pull request was not opened: {why}"
        )
    };
    let owner = push_repository.split('/').next().unwrap_or_default();
    let head = format!("{owner}:{branch}");
    let query: String = url::form_urlencoded::byte_serialize(head.as_bytes()).collect();
    let listed = rest(
        "GET",
        &format!("/repos/{repository}/pulls?state=open&head={query}"),
        None,
    )
    .map_err(not_opened)?;
    let existing = listed.as_array().and_then(|found| found.first()).cloned();
    let created = existing.is_none();
    let pull = match existing {
        Some(pull) => pull,
        None => {
            let head = if same_repository {
                branch.clone()
            } else {
                head
            };
            let body = json!({"title":args["title"],"body":args["body"],"head":head,"base":base,"draft":args["draft"] == true});
            rest("POST", &format!("/repos/{repository}/pulls"), Some(body)).map_err(not_opened)?
        }
    };
    let number = pull["number"]
        .as_u64()
        .ok_or_else(|| not_opened("The host did not name it.".into()))?;
    let url = pull["html_url"].as_str().unwrap_or_default().to_owned();

    // Only the thread's own branch makes this the pull request later calls default to.
    let source = if thread["branch"] == branch.as_str() {
        "created"
    } else {
        "agent"
    };
    pull_request_links::link_opened(dir, principal, &url, source)?;

    let mut notes: Vec<String> = Vec::new();
    if skipped {
        notes.push(HOOKS_SKIPPED.into());
    }
    if let Some(labels) = args["labels"].as_array() {
        let path = format!("/repos/{repository}/issues/{number}/labels");
        if rest("POST", &path, Some(json!({"labels":labels}))).is_err() {
            notes.push(LABELS_NOT_ADDED.into());
        }
    }
    if args["draft"] == true && pull["draft"] != true {
        let target = Target {
            project_id: thread["projectId"].as_str().unwrap_or_default().to_owned(),
            host: host.clone(),
            repository: repository.clone(),
            number,
            url: url.clone(),
            expect_head: None,
        };
        if let Err(why) = pull_request_update::call(dir, &json!({"ready":false}), &target) {
            notes.push(format!(
                "It is open, and was not made a draft: {why} Say so, and leave it open."
            ));
        }
    }
    let mut result = json!({"host":host,"repository":repository,"number":number,"url":url,
        "headBranch":branch,"created":created});
    if !notes.is_empty() {
        result["note"] = notes.join(" ").into();
    }
    if thread["lineage"]["relationshipToParent"] == "subagent" {
        result["next"] = pull_request_links::CHILD_REPORT_NEXT.into();
    }
    Ok(result)
}

fn detail(error: Value) -> String {
    error["detail"]
        .as_str()
        .unwrap_or("GitHub refused the request.")
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(cwd: &Path, args: &[&str]) {
        let (code, _, stderr) = git_cmd(cwd, args).unwrap();
        assert_eq!(code, 0, "git {args:?}: {stderr}");
    }

    #[test]
    fn push_leaves_hooks_out_below_full_access_and_stays_on_its_own_branch() {
        let root = tempfile::tempdir().unwrap();
        let (bare, work) = (root.path().join("bare.git"), root.path().join("work"));
        run(
            root.path(),
            &["init", "--bare", "-b", "main", bare.to_str().unwrap()],
        );
        run(
            root.path(),
            &["clone", bare.to_str().unwrap(), work.to_str().unwrap()],
        );
        run(&work, &["config", "user.email", "a@example.com"]);
        run(&work, &["config", "user.name", "a"]);
        run(&work, &["commit", "--allow-empty", "-m", "one"]);
        run(&work, &["push", "origin", "HEAD:main"]);
        run(
            &work,
            &["checkout", "-b", "feature", "--track", "origin/main"],
        );
        run(&work, &["commit", "--allow-empty", "-m", "two"]);
        let hook = work.join(".git/hooks/pre-push");
        std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();

        assert!(
            push(&work, "origin", "feature", true)
                .unwrap_err()
                .starts_with("Could not push feature")
        );
        assert!(push(&work, "origin", "feature", false).unwrap());
        assert_eq!(
            git(&bare, &["rev-parse", "feature"]),
            git(&work, &["rev-parse", "HEAD"])
        );
        assert_ne!(
            git(&bare, &["rev-parse", "main"]),
            git(&work, &["rev-parse", "HEAD"])
        );
        // Nothing left to push, so no hook is skipped or run.
        assert!(!push(&work, "origin", "feature", true).unwrap());

        assert_eq!(
            common_dir(&worktree_of(&work, "feature").unwrap()),
            common_dir(&work)
        );
        assert!(
            worktree_of(&work, "main")
                .unwrap_err()
                .contains("not checked out")
        );
        assert!(
            worktree_of(&work, "missing")
                .unwrap_err()
                .contains("no local branch")
        );
    }

    #[test]
    fn a_push_url_names_its_host_and_repository() {
        let named = Some(("github.com".to_owned(), "o/r".to_owned()));
        for url in [
            "https://github.com/o/r.git",
            "git@github.com:o/r.git",
            "ssh://git@github.com/o/r",
        ] {
            assert_eq!(pushes_to(url), named, "{url}");
        }
        assert_eq!(pushes_to("../bare.git"), None);
    }
}
