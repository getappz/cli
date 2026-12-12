use super::{AtomicBool, Duration, Ordering, Result, checkpoint};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::{Output, Stdio},
    time::Instant,
};

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(super) struct RebaseWait {
    pub(super) worktree: PathBuf,
    git_dir: PathBuf,
    branch: String,
    target: String,
    base: String,
}

impl std::fmt::Display for RebaseWait {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "The rebase has conflicts against {}. Resolve and stage the conflicts, then run git rebase --continue. This turn will resume automatically. Run git rebase --abort to restore the original branch and stop this turn.",
            self.base
        )
    }
}

impl std::error::Error for RebaseWait {}

pub(super) enum RebaseProgress {
    Waiting,
    Finished,
    Aborted,
}

impl RebaseWait {
    pub(super) fn progress(&self) -> Result<RebaseProgress> {
        if self.git_dir.join("rebase-merge").try_exists()?
            || self.git_dir.join("rebase-apply").try_exists()?
        {
            return Ok(RebaseProgress::Waiting);
        }
        if checkpoint::root(&self.worktree)?.is_none() {
            return Ok(RebaseProgress::Aborted);
        }
        let git = |args: &[&str]| checkpoint::git(&self.worktree).args(args).output();
        let head = git(&["symbolic-ref", "--quiet", "HEAD"])?;
        if !head.status.success() || stdout(&head) != self.branch {
            return Ok(RebaseProgress::Aborted);
        }
        let contains = git(&["merge-base", "--is-ancestor", &self.target, "HEAD"])?;
        match contains.status.code() {
            Some(0) => Ok(RebaseProgress::Finished),
            Some(1) => Ok(RebaseProgress::Aborted),
            _ => Err("Could not verify the outcome of the rebase.".into()),
        }
    }
}

pub(super) fn ensure_fresh(
    cwd: &Path,
    expected_branch: Option<&str>,
    allow_unmanaged: bool,
    stop: &AtomicBool,
) -> Result<()> {
    ensure_fresh_inner(cwd, expected_branch, allow_unmanaged, stop).map_err(|error| {
        if error.is::<RebaseWait>() {
            error
        } else {
            format!("Turn paused before starting the provider: {error}").into()
        }
    })
}

fn ensure_fresh_inner(
    cwd: &Path,
    expected_branch: Option<&str>,
    allow_unmanaged: bool,
    stop: &AtomicBool,
) -> Result<()> {
    if checkpoint::root(cwd)?.is_none() {
        return Err("The attached worktree is missing or is not a Git checkout root.".into());
    }
    let git = |args: &[&str]| checkpoint::git(cwd).args(args).output();
    let states = [
        "rebase-apply",
        "rebase-merge",
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "sequencer",
        "BISECT_START",
    ];
    let mut args = vec!["rev-parse"];
    for state in states {
        args.extend(["--git-path", state]);
    }
    let paths = git(&args)?;
    let paths_text = stdout(&paths);
    if !paths.status.success() || paths_text.lines().count() != states.len() {
        return Err("Could not check for an in-progress Git operation.".into());
    }
    for (state, path) in states.into_iter().zip(paths_text.lines()) {
        if cwd.join(path).try_exists()? {
            return Err(if state.starts_with("rebase-") {
                "A rebase is in progress. Resolve conflicts and run git rebase --continue, or run git rebase --abort before retrying."
            } else {
                "A Git operation is in progress. Finish or abort it before retrying."
            }.into());
        }
    }
    let head = git(&["symbolic-ref", "--quiet", "HEAD"])?;
    if !head.status.success() {
        if head.status.code() == Some(1) && allow_unmanaged && expected_branch.is_none() {
            return Ok(());
        }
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
    let branch_configs = {
        let output = git(&["config", "--get-regexp", "--null", "^branch\\."])?;
        let mut map = HashMap::new();
        match output.status.code() {
            Some(0) => {
                for entry in output.stdout.split(|&b| b == 0).filter(|e| !e.is_empty()) {
                    let text = String::from_utf8(entry.to_vec())
                        .map_err(|_| "Could not decode Git branch configuration.")?;
                    if let Some((key, value)) = text.split_once('\n') {
                        map.insert(key.to_owned(), value.trim().to_owned());
                    }
                }
            }
            Some(1) => {}
            _ => return Err("Could not read Git branch configuration.".into()),
        }
        map
    };
    let config = |key: &str| -> Result<Option<String>> { Ok(branch_configs.get(key).cloned()) };
    if let Some(base) = config(&format!("branch.{branch}.t3-project-base"))? {
        if !matches!(base.len(), 40 | 64)
            || !base.bytes().all(|b| b.is_ascii_hexdigit())
            || !git(&["merge-base", "--is-ancestor", &base, "HEAD"])?
                .status
                .success()
        {
            return Err(
                "The project worker branch no longer contains its approved base commit.".into(),
            );
        }
        return Ok(());
    }
    let base = config(&format!("branch.{branch}.t3-merge-base-ref"))?
        .or(config(&format!("branch.{branch}.t3-merge-base"))?);
    let Some(base) = base else {
        // An attached checkout can belong to the user and have no T3 base metadata.
        return if allow_unmanaged {
            Ok(())
        } else {
            Err("The worktree has no recorded base branch. Set its base branch and retry.".into())
        };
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
    let fast_forward = is_ancestor("HEAD", &target)?;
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
    if !fast_forward {
        if !git(&["merge-base", "HEAD", &target])?.status.success() {
            return Err(format!("Could not find a common ancestor with {base}. Integrate the base manually before retrying.").into());
        }
        check_ignored_rebase_paths(cwd, &target)?;
    }
    let current_head = git(&["symbolic-ref", "--quiet", "HEAD"])?;
    if !current_head.status.success() || stdout(&current_head) != head {
        return Err(
            "The checked-out branch changed during the freshness check. Retry the turn.".into(),
        );
    }
    let (action, result) = if fast_forward {
        (
            "fast-forward",
            git(&[
                "merge",
                "--ff-only",
                "--no-autostash",
                "--no-overwrite-ignore",
                &target,
            ])?,
        )
    } else {
        let result = checkpoint::git(cwd)
            .env("GIT_EDITOR", "true")
            .args([
                "rebase",
                "--rebase-merges",
                "--no-fork-point",
                "--no-autostash",
                "--no-autosquash",
                "--no-update-refs",
                "--no-rerere-autoupdate",
                &target,
            ])
            .output()?;
        if !result.status.success() {
            let unmerged = git(&["ls-files", "--unmerged", "-z"])?;
            if unmerged.status.success() && !unmerged.stdout.is_empty() {
                let git_dir = git(&["rev-parse", "--absolute-git-dir"])?;
                if !git_dir.status.success() {
                    return Err("The rebase has conflicts, but the Git directory could not be read. Finish or abort the rebase before retrying.".into());
                }
                return Err(RebaseWait {
                    worktree: cwd.to_owned(),
                    git_dir: PathBuf::from(stdout(&git_dir)),
                    branch: head,
                    target,
                    base,
                }
                .into());
            }
        }
        ("rebase", result)
    };
    if !result.status.success() {
        let detail = String::from_utf8_lossy(&result.stderr);
        return Err(format!(
            "Could not {action} onto {base}. {}",
            detail.trim().chars().take(500).collect::<String>()
        )
        .into());
    }
    Ok(())
}

fn check_ignored_rebase_paths(cwd: &Path, target: &str) -> Result<()> {
    // Git rebase may overwrite ignored files while checking out the base or replaying commits.
    let ignored = checkpoint::git(cwd)
        .args([
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "-z",
        ])
        .output()?;
    if !ignored.status.success() {
        return Err("Could not check for ignored files before rebasing.".into());
    }
    if ignored.stdout.is_empty() {
        return Ok(());
    }
    let changed = checkpoint::git(cwd)
        .args([
            "log",
            "--format=",
            "--name-only",
            "--no-renames",
            "--full-history",
            "-m",
            "-z",
            &format!("{target}...HEAD"),
            "--",
        ])
        .output()?;
    if !changed.status.success() {
        return Err("Could not check which paths the rebase may change.".into());
    }
    let changed = String::from_utf8_lossy(&changed.stdout).to_lowercase();
    let changed: std::collections::BTreeSet<_> = changed.split_terminator('\0').collect();
    for path in String::from_utf8_lossy(&ignored.stdout).split_terminator('\0') {
        let normalized = path.trim_end_matches('/').to_lowercase();
        let prefix = format!("{normalized}/");
        if changed.contains(normalized.as_str())
            || normalized
                .match_indices('/')
                .any(|(index, _)| changed.contains(&normalized[..index]))
            || changed
                .range(prefix.as_str()..)
                .next()
                .is_some_and(|entry| entry.starts_with(&prefix))
        {
            return Err(format!("The rebase could overwrite the ignored path {path:?}. Move it out of the worktree before retrying.").into());
        }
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
        git(local, &["config", "user.name", "Test"]);
        git(local, &["config", "user.email", "test@example.com"]);
        let worktree = local.join("thread");
        git(
            local,
            &["worktree", "add", "-b", "thread", "thread", "main"],
        );

        assert!(
            ensure_fresh(&worktree, Some("thread"), false, &AtomicBool::new(false))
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
            ensure_fresh(&worktree, Some("thread"), false, &AtomicBool::new(false))
                .unwrap_err()
                .to_string()
                .contains("uncommitted")
        );
        assert_eq!(git(&worktree, &["rev-parse", "HEAD"]), original);
        fs::remove_file(worktree.join("untracked")).unwrap();

        let merge_head = worktree.join(git(&worktree, &["rev-parse", "--git-path", "MERGE_HEAD"]));
        fs::write(&merge_head, format!("{original}\n")).unwrap();
        assert!(
            ensure_fresh(&worktree, Some("thread"), false, &AtomicBool::new(false))
                .unwrap_err()
                .to_string()
                .contains("in progress")
        );
        fs::remove_file(merge_head).unwrap();

        ensure_fresh(&worktree, Some("thread"), false, &AtomicBool::new(false)).unwrap();
        assert_eq!(
            git(&worktree, &["rev-parse", "HEAD"]),
            git(remote, &["rev-parse", "HEAD"])
        );
        assert_eq!(
            fs::read_to_string(worktree.join("merged.txt")).unwrap(),
            "latest merged content"
        );
        fs::write(worktree.join("thread.txt"), "thread work").unwrap();
        git(&worktree, &["add", "thread.txt"]);
        git(&worktree, &["commit", "-m", "thread work"]);
        git(
            &worktree,
            &["config", "--unset", "branch.thread.t3-merge-base-ref"],
        );
        git(
            &worktree,
            &["config", "branch.thread.t3-merge-base", "main"],
        );
        ensure_fresh(&worktree, Some("thread"), false, &AtomicBool::new(false)).unwrap();

        let exclude = worktree.join(git(&worktree, &["rev-parse", "--git-path", "info/exclude"]));
        fs::write(exclude, "/local-cache\n").unwrap();
        fs::write(worktree.join("local-cache"), "important ignored data").unwrap();
        fs::write(remote.join("local-cache"), "upstream content").unwrap();
        git(remote, &["add", "local-cache"]);
        git(remote, &["commit", "-m", "another merge"]);
        let thread_tip = git(&worktree, &["rev-parse", "HEAD"]);
        assert!(
            ensure_fresh(&worktree, Some("thread"), false, &AtomicBool::new(false))
                .unwrap_err()
                .to_string()
                .contains("could overwrite the ignored path")
        );
        assert_eq!(
            fs::read_to_string(worktree.join("local-cache")).unwrap(),
            "important ignored data"
        );
        assert_eq!(git(&worktree, &["rev-parse", "HEAD"]), thread_tip);
        fs::remove_file(worktree.join("local-cache")).unwrap();
        git(&worktree, &["branch", "keep-original", &thread_tip]);
        git(&worktree, &["config", "rebase.updateRefs", "true"]);
        ensure_fresh(&worktree, Some("thread"), false, &AtomicBool::new(false)).unwrap();
        let rebased = git(&worktree, &["rev-parse", "HEAD"]);
        assert_ne!(rebased, thread_tip);
        assert_eq!(git(&worktree, &["rev-parse", "keep-original"]), thread_tip);
        assert_eq!(
            git(&worktree, &["rev-parse", "HEAD^"]),
            git(remote, &["rev-parse", "HEAD"])
        );
        assert_eq!(
            fs::read_to_string(worktree.join("thread.txt")).unwrap(),
            "thread work"
        );

        for (cwd, content) in [
            (worktree.as_path(), "thread edit"),
            (remote, "upstream edit"),
        ] {
            fs::write(cwd.join("merged.txt"), content).unwrap();
            git(cwd, &["commit", "-am", content]);
        }
        let before_conflict = git(&worktree, &["rev-parse", "thread"]);
        assert!(
            ensure_fresh(&worktree, Some("thread"), false, &AtomicBool::new(false))
                .unwrap_err()
                .to_string()
                .contains("rebase has conflicts")
        );
        assert_eq!(git(&worktree, &["rev-parse", "thread"]), before_conflict);
        assert_eq!(
            git(&worktree, &["diff", "--name-only", "--diff-filter=U"]),
            "merged.txt"
        );
        assert!(
            ensure_fresh(&worktree, Some("thread"), false, &AtomicBool::new(false))
                .unwrap_err()
                .to_string()
                .contains("rebase is in progress")
        );
        git(&worktree, &["rebase", "--abort"]);
        assert_eq!(git(&worktree, &["rev-parse", "HEAD"]), before_conflict);

        git(&worktree, &["remote", "set-url", "origin", "./missing"]);
        assert!(
            ensure_fresh(&worktree, Some("thread"), false, &AtomicBool::new(false))
                .unwrap_err()
                .to_string()
                .contains("fetch")
        );
    }
}
