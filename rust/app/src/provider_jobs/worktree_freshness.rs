use super::{AtomicBool, Duration, Ordering, Result, checkpoint};
use std::{
    path::Path,
    process::{Output, Stdio},
    time::Instant,
};

pub(super) fn ensure_fresh(
    cwd: &Path,
    expected_branch: Option<&str>,
    stop: &AtomicBool,
) -> Result<()> {
    ensure_fresh_inner(cwd, expected_branch, stop)
        .map_err(|error| format!("Turn paused before starting the provider: {error}").into())
}

fn ensure_fresh_inner(cwd: &Path, expected_branch: Option<&str>, stop: &AtomicBool) -> Result<()> {
    if checkpoint::root(cwd)?.is_none() {
        return Err("The attached worktree is missing or is not a Git checkout root.".into());
    }
    let git = |args: &[&str]| checkpoint::git(cwd).args(args).output();
    let head = git(&["symbolic-ref", "--quiet", "HEAD"])?;
    if !head.status.success() {
        return Err(
            "The worktree has no checked-out branch. Check out the thread branch and retry.".into(),
        );
    }
    let head = stdout(&head);
    let branch = head
        .strip_prefix("refs/heads/")
        .ok_or("HEAD does not name a branch.")?;
    if let Some(expected) = expected_branch.filter(|expected| *expected != branch) {
        return Err(
            format!("The worktree is on {branch}, but this thread expects {expected}.").into(),
        );
    }
    let config = |key: &str| -> Result<Option<String>> {
        let value = git(&["config", "--get", key])?;
        match value.status.code() {
            Some(0) => Ok(Some(stdout(&value))),
            Some(1) => Ok(None),
            _ => Err(format!("Could not read Git configuration for {key}.").into()),
        }
    };
    let base = match config(&format!("branch.{branch}.t3-merge-base-ref"))? {
        Some(base) => base,
        None => config(&format!("branch.{branch}.t3-merge-base"))?
            .ok_or("The worktree has no recorded base branch. Set its base branch and retry.")?,
    };
    let remotes = git(&["remote"])?;
    if !remotes.status.success() {
        return Err("Could not list Git remotes for the worktree.".into());
    }
    let remotes = stdout(&remotes);
    let (remote, remote_branch) = if let Some(short) = base.strip_prefix("refs/remotes/") {
        let (remote, name) = remotes
            .lines()
            .filter_map(|remote| {
                let name = short.strip_prefix(remote)?.strip_prefix('/')?;
                Some((remote, name))
            })
            .max_by_key(|(remote, _)| remote.len())
            .ok_or_else(|| format!("Could not identify the remote for base branch {base}."))?;
        (remote.into(), format!("refs/heads/{name}"))
    } else {
        let name = base.strip_prefix("refs/heads/").unwrap_or(&base);
        let remote = config(&format!("branch.{name}.remote"))?.unwrap_or_else(|| "origin".into());
        let remote_branch = config(&format!("branch.{name}.merge"))?
            .unwrap_or_else(|| format!("refs/heads/{name}"));
        (remote, remote_branch)
    };
    if !remotes.lines().any(|name| name == remote)
        || !remote_branch.starts_with("refs/heads/")
        || remote_branch == "refs/heads/HEAD"
        || !git(&["check-ref-format", &remote_branch])?.status.success()
    {
        return Err(format!("Could not resolve {base} to a fetchable remote base branch.").into());
    }
    let mut fetch = checkpoint::git(cwd);
    fetch
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "Never")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .args([
            "fetch",
            "--no-tags",
            "--no-recurse-submodules",
            "--refmap=",
            "--",
            &remote,
            &remote_branch,
        ]);
    let mut fetch = crate::provider_run::Tree::new(&mut fetch)?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let fetched = loop {
        if stop.load(Ordering::Acquire) {
            return Err("The server stopped while checking the worktree base.".into());
        }
        if let Some(status) = fetch.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            return Err(format!("Fetching the base branch {base} timed out.").into());
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    if !fetched.success() {
        return Err(format!("Could not fetch {remote}/{name}. Check the remote connection, credentials, and branch, then retry.",
            name = remote_branch.trim_start_matches("refs/heads/")).into());
    }
    let target = git(&["rev-parse", "--verify", "FETCH_HEAD^{commit}"])?;
    if !target.status.success() {
        return Err(format!("Could not read the fetched commit for {base}.").into());
    }
    let target = stdout(&target);
    let is_ancestor = |old: &str, new: &str| -> Result<bool> {
        match git(&["merge-base", "--is-ancestor", old, new])?
            .status
            .code()
        {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(format!("Could not compare the worktree with {base}.").into()),
        }
    };
    if is_ancestor(&target, "HEAD")? {
        return Ok(());
    }
    if !is_ancestor("HEAD", &target)? {
        return Err(format!(
            "The worktree has diverged from {base}. Integrate the latest base before retrying."
        )
        .into());
    }
    for state in [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "rebase-apply",
        "rebase-merge",
        "sequencer",
        "BISECT_START",
    ] {
        let path = git(&["rev-parse", "--git-path", state])?;
        if !path.status.success() {
            return Err("Could not check for an in-progress Git operation.".into());
        }
        if cwd.join(stdout(&path)).try_exists()? {
            return Err(
                "A Git operation is in progress. Finish or abort it before retrying.".into(),
            );
        }
    }
    let status = git(&[
        "status",
        "--porcelain",
        "--untracked-files=all",
        "--ignore-submodules=none",
    ])?;
    if !status.status.success() {
        return Err("Could not check the worktree for local changes.".into());
    }
    if !status.stdout.is_empty() {
        return Err(
            "The worktree has uncommitted or untracked changes. Save them before retrying.".into(),
        );
    }
    let current_head = git(&["symbolic-ref", "--quiet", "HEAD"])?;
    if !current_head.status.success() || stdout(&current_head) != head {
        return Err(
            "The checked-out branch changed during the freshness check. Retry the turn.".into(),
        );
    }
    let merged = git(&[
        "merge",
        "--ff-only",
        "--no-autostash",
        "--no-overwrite-ignore",
        &target,
    ])?;
    if !merged.status.success() {
        let detail = String::from_utf8_lossy(&merged.stderr);
        return Err(format!(
            "Could not fast-forward to {base}. {}",
            detail.trim().chars().take(500).collect::<String>()
        )
        .into());
    }
    Ok(())
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::Path, process::Command};

    fn git(cwd: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(cwd)
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {:?}", output.stderr);
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    #[test]
    fn resumes_only_with_the_latest_base_without_losing_local_work() {
        let remote = tempfile::tempdir().unwrap();
        let local = tempfile::tempdir().unwrap();
        let remote = remote.path();
        let local = local.path();
        git(remote, &["init", "-b", "main"]);
        git(remote, &["commit", "--allow-empty", "-m", "base"]);
        git(local, &["clone", remote.to_str().unwrap(), "."]);
        let worktree = local.join("thread");
        git(
            local,
            &["worktree", "add", "-b", "thread", "thread", "main"],
        );

        assert!(
            ensure_fresh(&worktree, Some("thread"), &AtomicBool::new(false))
                .unwrap_err()
                .to_string()
                .contains("base branch")
        );
        git(
            &worktree,
            &[
                "config",
                "branch.thread.t3-merge-base-ref",
                "refs/remotes/origin/main",
            ],
        );
        fs::write(remote.join("merged.txt"), "latest merged content").unwrap();
        git(remote, &["add", "merged.txt"]);
        git(remote, &["commit", "-m", "merged"]);
        let original = git(&worktree, &["rev-parse", "HEAD"]);

        fs::write(worktree.join("untracked"), "preserve me").unwrap();
        assert!(
            ensure_fresh(&worktree, Some("thread"), &AtomicBool::new(false))
                .unwrap_err()
                .to_string()
                .contains("uncommitted")
        );
        assert_eq!(git(&worktree, &["rev-parse", "HEAD"]), original);
        fs::remove_file(worktree.join("untracked")).unwrap();

        let merge_head = worktree.join(git(&worktree, &["rev-parse", "--git-path", "MERGE_HEAD"]));
        fs::write(&merge_head, format!("{original}\n")).unwrap();
        assert!(
            ensure_fresh(&worktree, Some("thread"), &AtomicBool::new(false))
                .unwrap_err()
                .to_string()
                .contains("in progress")
        );
        fs::remove_file(merge_head).unwrap();

        ensure_fresh(&worktree, Some("thread"), &AtomicBool::new(false)).unwrap();
        assert_eq!(
            git(&worktree, &["rev-parse", "HEAD"]),
            git(remote, &["rev-parse", "HEAD"])
        );
        assert_eq!(
            fs::read_to_string(worktree.join("merged.txt")).unwrap(),
            "latest merged content"
        );
        git(&worktree, &["commit", "--allow-empty", "-m", "thread work"]);
        git(
            &worktree,
            &["config", "--unset", "branch.thread.t3-merge-base-ref"],
        );
        git(
            &worktree,
            &["config", "branch.thread.t3-merge-base", "main"],
        );
        ensure_fresh(&worktree, Some("thread"), &AtomicBool::new(false)).unwrap();

        git(remote, &["commit", "--allow-empty", "-m", "another merge"]);
        let thread_tip = git(&worktree, &["rev-parse", "HEAD"]);
        assert!(
            ensure_fresh(&worktree, Some("thread"), &AtomicBool::new(false))
                .unwrap_err()
                .to_string()
                .contains("diverged")
        );
        assert_eq!(git(&worktree, &["rev-parse", "HEAD"]), thread_tip);

        git(&worktree, &["remote", "set-url", "origin", "./missing"]);
        assert!(
            ensure_fresh(&worktree, Some("thread"), &AtomicBool::new(false))
                .unwrap_err()
                .to_string()
                .contains("fetch")
        );
    }
}
