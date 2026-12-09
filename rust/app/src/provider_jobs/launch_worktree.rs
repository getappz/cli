use super::*;
use std::process::{Command, Stdio};
use std::time::Instant;

fn revision(root: &Path, reference: &str) -> Result<String> {
    git_project_value(
        root,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{reference}^{{commit}}"),
        ],
    )
}

fn primary_remote(root: &Path) -> Option<String> {
    let remotes = git_project_value(root, &["remote"]).ok()?;
    remotes
        .lines()
        .find(|name| *name == "origin")
        .or_else(|| remotes.lines().next())
        .map(str::to_owned)
}

pub(crate) fn scheduled_workspace_strategy(root: &Path) -> Value {
    if let Some(remote) = primary_remote(root) {
        let prefix = format!("refs/remotes/{remote}/");
        let default = git_project_value(root, &["symbolic-ref", &format!("{prefix}HEAD")]).ok();
        for branch in default
            .as_deref()
            .and_then(|name| name.strip_prefix(&prefix))
            .into_iter()
            .chain(["main", "master"])
        {
            if revision(root, &format!("{prefix}{branch}")).is_ok() {
                return json!({"type":"worktree","baseRef":format!("{remote}/{branch}"),"startFromOrigin":true});
            }
        }
    }
    let base = ["main", "master"]
        .into_iter()
        .find(|branch| revision(root, &format!("refs/heads/{branch}")).is_ok())
        .unwrap_or("main");
    json!({"type":"worktree","baseRef":base,"startFromOrigin":true})
}

pub(super) fn validate(strategy: &Value) -> Result<()> {
    if strategy.is_null() {
        return Ok(());
    }
    let valid_ref = |value: &Value| {
        value.as_str().is_some_and(|text| {
            !text.is_empty()
                && text == text.trim()
                && !text.starts_with('-')
                && !text.chars().any(char::is_control)
        })
    };
    let object = strategy.as_object().ok_or("Invalid workspace strategy")?;
    if strategy["type"] == "root"
        && object.iter().all(|(key, value)| match key.as_str() {
            "type" => true,
            "branch" => valid_ref(value),
            _ => false,
        })
    {
        return Ok(());
    }
    if strategy["type"] != "worktree"
        || !valid_ref(&strategy["baseRef"])
        || !object.iter().all(|(key, value)| match key.as_str() {
            "type" | "baseRef" => true,
            "branch" => valid_ref(value),
            "startFromOrigin" => value.is_boolean(),
            "repositories" => value.as_array().is_some_and(Vec::is_empty),
            _ => false,
        })
    {
        return Err("Unsupported workspace strategy or invalid worktree options".into());
    }
    Ok(())
}

fn checked_git(command: &mut Command, label: &str, authorized: &dyn Fn() -> bool) -> Result<()> {
    let mut child = provider_run::Tree::new(
        command
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GCM_INTERACTIVE", "Never")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    )?;
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        if let Some(status) = child.try_wait()? {
            if status.success() {
                return Ok(());
            }
            return Err(format!("{label} ({status})").into());
        }
        if !authorized() {
            return Err("Missing orchestration permission".into());
        }
        if Instant::now() >= deadline {
            return Err(format!("{label}: Git timed out").into());
        }
        thread::sleep(Duration::from_millis(25));
    }
}

fn fetch_base(
    root: &Path,
    remote: &str,
    branch: &str,
    authorized: &dyn Fn() -> bool,
) -> Result<(String, Option<String>)> {
    let remote_ref = format!("refs/remotes/{remote}/{branch}");
    checked_git(
        checkpoint::git(root).args([
            "-c",
            "core.hooksPath=/dev/null",
            "fetch",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-recurse-submodules",
            "--",
            remote,
            &format!("+refs/heads/{branch}:{remote_ref}"),
        ]),
        &format!("Could not fetch worktree base {remote}/{branch}"),
        authorized,
    )?;
    Ok((revision(root, &remote_ref)?, Some(remote_ref)))
}

fn base_commit(
    root: &Path,
    strategy: &Value,
    scheduled: bool,
    authorized: &dyn Fn() -> bool,
) -> Result<(String, Option<String>)> {
    let base = strategy["baseRef"]
        .as_str()
        .ok_or("Missing worktree base ref")?;
    if strategy["startFromOrigin"] == true {
        let remotes = git_project_value(root, &["remote"])?;
        let reference = base.strip_prefix("refs/remotes/").unwrap_or(base);
        let explicit = remotes
            .lines()
            .filter_map(|remote| {
                let branch = reference.strip_prefix(remote)?.strip_prefix('/')?;
                Some((remote, branch))
            })
            .max_by_key(|(remote, _)| remote.len());
        let local = base.strip_prefix("refs/heads/").unwrap_or(base);
        let local_ref = format!("refs/heads/{local}");
        let upstream = git_project_value(
            root,
            &[
                "for-each-ref",
                "--format=%(refname)%09%(upstream:remotename)%09%(upstream:remoteref)",
                &local_ref,
            ],
        )
        .unwrap_or_default();
        let tracking = upstream.lines().find_map(|line| {
            let (name, rest) = line.split_once('\t')?;
            let (remote, branch) = rest.split_once('\t')?;
            if name != local_ref || !remotes.lines().any(|name| name == remote) {
                return None;
            }
            Some((remote, branch.strip_prefix("refs/heads/")?))
        });
        let remote = explicit.or(tracking).or_else(|| {
            remotes
                .lines()
                .find(|name| *name == "origin")
                .map(|remote| (remote, local))
        });
        if let Some((remote, branch)) = remote.filter(|(_, branch)| {
            *branch != "HEAD"
                && git_project_value(root, &["check-ref-format", &format!("refs/heads/{branch}")])
                    .is_ok()
        }) {
            if explicit.is_some()
                || tracking.is_some()
                || revision(root, &format!("refs/remotes/{remote}/{branch}")).is_ok()
            {
                return fetch_base(root, remote, branch, authorized);
            }
        }
    }
    if let Ok(commit) = revision(root, base) {
        return Ok((commit, None));
    }
    if scheduled && let Ok(commit) = revision(root, "HEAD") {
        return Ok((commit, None));
    }
    Err(format!("Could not resolve worktree base {base:?}").into())
}

pub(super) struct Checkout {
    root: PathBuf,
    path: PathBuf,
    branch: String,
    commit: String,
    container: Option<tempfile::TempDir>,
    added: bool,
}

impl Checkout {
    pub(super) fn create(
        dir: &Path,
        root: &Path,
        strategy: &Value,
        scheduled: bool,
        authorized: &dyn Fn() -> bool,
    ) -> Result<Self> {
        let root =
            checkpoint::root(root)?.ok_or("Project workspace must be a Git checkout root")?;
        let branch = strategy["branch"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| format!("t3-{}", &id()[..8]));
        git_project_value(&root, &["check-ref-format", "--branch", &branch])
            .ok()
            .filter(|name| *name == branch)
            .ok_or("Invalid worktree branch")?;
        if revision(&root, &format!("refs/heads/{branch}")).is_ok() {
            return Err(format!("Worktree branch {branch:?} already exists").into());
        }
        let (commit, remote_base) = base_commit(&root, strategy, scheduled, authorized)?;
        let parent = std::path::absolute(dir.join("worktrees"))?;
        fs::create_dir_all(&parent)?;
        let container = tempfile::Builder::new()
            .prefix("thread-")
            .tempdir_in(parent)?;
        let mut checkout = Self {
            root,
            path: container.path().join("checkout"),
            branch,
            commit,
            container: Some(container),
            added: false,
        };
        if !authorized() {
            return Err("Missing orchestration permission".into());
        }
        let result = checked_git(
            checkpoint::git(&checkout.root)
                .args([
                    "-c",
                    "core.hooksPath=/dev/null",
                    "worktree",
                    "add",
                    "--no-track",
                    "-b",
                    &checkout.branch,
                    "--",
                ])
                .arg(&checkout.path)
                .arg(&checkout.commit),
            &format!(
                "Could not create thread worktree on branch {}",
                checkout.branch
            ),
            authorized,
        );
        checkout.added = result.is_ok() || checkout.path.join(".git").is_file();
        result?;
        let (key, base) = match remote_base.as_deref() {
            Some(reference) => ("t3-merge-base-ref", reference),
            None => ("t3-project-base", checkout.commit.as_str()),
        };
        git_project_value(
            &checkout.path,
            &[
                "config",
                "--local",
                &format!("branch.{}.{key}", checkout.branch),
                base,
            ],
        )
        .map_err(|_| "Could not record the thread worktree base")?;
        Ok(checkout)
    }

    pub(super) fn location(&self) -> (&Path, &str) {
        (&self.path, &self.branch)
    }

    pub(super) fn keep(mut self) {
        if let Some(container) = self.container.take() {
            let _ = container.keep();
        }
    }
}

impl Drop for Checkout {
    fn drop(&mut self) {
        if self.container.is_none() || !self.added {
            return;
        }
        let removed = checkpoint::git(&self.root)
            .args(["-c", "core.hooksPath=/dev/null", "worktree", "remove", "--"])
            .arg(&self.path)
            .output()
            .is_ok_and(|output| output.status.success());
        if !removed {
            if let Some(container) = self.container.take() {
                eprintln!(
                    "Could not remove failed thread worktree at {}",
                    container.keep().display()
                );
            }
            return;
        }
        if revision(&self.root, &format!("refs/heads/{}", self.branch))
            .as_deref()
            .ok()
            == Some(self.commit.as_str())
        {
            let _ = checkpoint::git(&self.root)
                .args([
                    "-c",
                    "core.hooksPath=/dev/null",
                    "branch",
                    "-D",
                    "--",
                    &self.branch,
                ])
                .output();
        }
    }
}
