use super::*;
use crate::worktree_setup;
use std::process::{Command, Stdio};
use std::io::{Read, Seek};
use crate::serve::layout_commands::Asked;
use std::time::Instant;
use sha2::Digest;

mod task_folder;
pub(crate) use task_folder::add_repository;

pub(super) fn revision(root: &Path, reference: &str) -> Result<String> {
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

/// Node's `resolveWorktreesDirectory`: the setting, else `worktrees` beside the state folder.
/// Cleanup only removes what is inside these folders.
pub(super) fn worktrees_directory(state: &Path, settings: &Value) -> Result<PathBuf> {
    let setting = settings["worktreesDirectory"].as_str().unwrap_or("");
    if setting.is_empty() {
        let base = state.parent().ok_or("the state folder has no parent")?;
        return Ok(std::path::absolute(base.join("worktrees"))?);
    }
    let expanded = PathBuf::from(crate::serve::provider_configuration::expand_home_path(setting));
    if expanded.is_absolute() {
        let resolved = std::path::absolute(&expanded)?;
        if resolved.parent().is_some() {
            return Ok(resolved);
        }
    }
    Err(format!("The worktree location \"{setting}\" must be an absolute folder on this machine, not a drive root. Change it in Settings → Worktrees.").into())
}

/// Node's folder name: at most 23 bytes of the branch, then a hash.
fn folder_prefix(root: &Path, branch: &str) -> String {
    let mut prefix = String::new();
    for character in branch.replace('/', "-").chars() {
        if prefix.len() + character.len_utf8() > 23 {
            break;
        }
        prefix.push(character);
    }
    let hash = sha2::Sha256::digest(format!("{}\0{branch}", root.display()));
    let hash: String = hash[..8].iter().map(|byte| format!("{byte:02x}")).collect();
    format!("{prefix}-{hash}-")
}

pub(super) fn primary_remote(root: &Path) -> Option<String> {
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
    let absolute_path = |value: &Value| {
        value.as_str().is_some_and(|path| {
            path == path.trim()
                && Path::new(path).is_absolute()
                && !path.chars().any(char::is_control)
        })
    };
    if strategy["type"] == "existing_worktree"
        && absolute_path(&strategy["worktreePath"])
        && object.iter().all(|(key, value)| match key.as_str() {
            "type" | "worktreePath" => true,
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
            "repositories" => value.as_array().is_some_and(|list| {
                list.len() <= 128
                    && list.iter().all(|repo| {
                        repo.as_object().is_some_and(|entry| entry.len() == 1)
                            && absolute_path(&repo["path"])
                    })
            }),
            _ => false,
        })
    {
        return Err("Unsupported workspace strategy or invalid worktree options".into());
    }
    Ok(())
}

pub(super) fn existing(root: &Path, path: &Path) -> Result<()> {
    let invalid = "Existing worktree must be a linked checkout of the project";
    let checkout = checkpoint::root(path)?.ok_or(invalid)?;
    if checkpoint::root(root)?.is_none() || !checkout.join(".git").is_file() {
        return Err(invalid.into());
    }
    let common_dir = |cwd: &Path| -> Result<PathBuf> {
        let dir = git_project_value(
            cwd,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?;
        Ok(fs::canonicalize(dir)?)
    };
    if common_dir(root)? != common_dir(path)? {
        return Err(invalid.into());
    }
    let registered = git_project_value(root, &["worktree", "list", "--porcelain", "-z"])?;
    if !registered.split('\0').any(|field| {
        field.strip_prefix("worktree ").is_some_and(|path| {
            fs::canonicalize(path).is_ok_and(|registered_path| registered_path == checkout)
        })
    }) {
        return Err(invalid.into());
    }
    Ok(())
}

fn checked_git(command: &mut Command, label: &str, authorized: &dyn Fn() -> bool) -> Result<()> {
    match failed_git(command, label, authorized)? {
        None => Ok(()),
        Some((status, _)) => Err(format!("{label} ({status})").into()),
    }
}

/// None when Git succeeded; otherwise its exit status and what it wrote to stderr.
fn failed_git(
    command: &mut Command,
    label: &str,
    authorized: &dyn Fn() -> bool,
) -> Result<Option<(std::process::ExitStatus, String)>> {
    let mut stderr = tempfile::tempfile()?;
    let mut child = provider_run::Tree::new(
        command
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GCM_INTERACTIVE", "Never")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(stderr.try_clone()?),
    )?;
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        if let Some(status) = child.try_wait()? {
            if status.success() {
                return Ok(None);
            }
            let mut text = String::new();
            stderr.seek(std::io::SeekFrom::Start(0))?;
            stderr.take(64 * 1024).read_to_string(&mut text)?;
            return Ok(Some((status, text)));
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
) -> Result<Option<(String, Option<String>)>> {
    let remote_ref = format!("refs/remotes/{remote}/{branch}");
    let label = format!("Could not fetch worktree base {remote}/{branch}");
    let failed = failed_git(
        checkpoint::git(root).env("LC_ALL", "C").args([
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
        &label,
        authorized,
    )?;
    if let Some((status, stderr)) = failed {
        // As in Node: a remote that no longer has the branch leaves the local base to start from.
        let missing = format!("fatal: couldn't find remote ref refs/heads/{branch}");
        if stderr.lines().any(|line| line.trim_end() == missing) {
            return Ok(None);
        }
        return Err(format!("{label} ({status})").into());
    }
    Ok(Some((revision(root, &remote_ref)?, Some(remote_ref))))
}

fn base_commit(
    root: &Path,
    strategy: &Value,
    scheduled: bool,
    authorized: &dyn Fn() -> bool,
    fetching: &dyn Fn(),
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
                fetching();
                if let Some(fetched) = fetch_base(root, remote, branch, authorized)? {
                    return Ok(fetched);
                }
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

pub(super) fn asked(
    tx: &Transaction,
    dir: &Path,
    principal: Option<&crate::serve::auth::McpPrincipal>,
    browser: Option<&BrowserIds>,
    mode: &str,
    interaction: &str,
) -> Result<Asked> {
    let task_by_agent = browser
        .and_then(|browser| browser.scheduled)
        .is_some_and(|task| task.created_by == "agent");
    if principal.is_none() && !task_by_agent {
        return Ok(Asked::Permitted);
    }
    if let Some(principal) = principal
        && crate::mcp_server::link_origin::fencing(tx, principal)?.is_some()
    {
        return Ok(Asked::RequestNotPermitted);
    }
    let full_access = match principal {
        Some(principal) => crate::mcp_server::access::writes_environment(dir, principal).is_ok(),
        None => mode == "full-access" && interaction == "default",
    };
    let limited = crate::policy_cli::installed_policy()
        .ok()
        .flatten()
        .is_some_and(|(_, policy)| {
            policy["limits"]["maxRuntimeMode"].as_str().is_some_and(|max| max != "full-access")
        });
    Ok(if full_access && !limited { Asked::Permitted } else { Asked::AgentBelowFullAccess })
}

pub(super) struct Checkout {
    container: Option<tempfile::TempDir>,
    path: PathBuf,
    branch: String,
    submodules: Option<String>,
    worktrees: Vec<Worktree>,
    thread: String,
}

/// A project override that is present wins, even when null; null defers to t3.json.
pub(super) fn submodules(config: &Value, project: &str) -> Option<String> {
    config["projectSettingsOverrides"][project]
        .get("worktreeSubmodules")
        .unwrap_or(&config["worktreeSubmodules"])
        .as_str()
        .map(str::to_owned)
}

/// Links a task folder's project files again, leaving its repositories for their worktrees.
pub(super) fn relink_project(
    tx: &Transaction,
    project: &str,
    root: &Path,
    target: &Path,
    recorded: &[PathBuf],
) -> Result<()> {
    task_folder::relink(tx, project, root, target, recorded)
}

impl Checkout {
    pub(super) fn create(
        tx: &Transaction,
        dir: &Path,
        thread: &str,
        project: &str,
        root: &Path,
        strategy: &Value,
        scheduled: bool,
        asked: Asked,
        authorized: &dyn Fn() -> bool,
    ) -> Result<Self> {
        let layout = crate::serve::layout_commands::guard_create(tx, project, root, asked)?;
        let root = fs::canonicalize(root)?;
        let branch = strategy["branch"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| format!("t3-{}", &id()[..8]));
        let config = super::settings(dir)?;
        let parent = worktrees_directory(dir, &config)?
            .join(root.file_name().unwrap_or("workspace".as_ref()));
        fs::create_dir_all(&parent)?;
        // Claimed here, not just found free: two launches must not share a folder.
        let container = tempfile::Builder::new()
            .prefix(&folder_prefix(&root, &branch))
            .tempdir_in(parent)?;
        let path = container.path().to_path_buf();
        let submodules = submodules(&config, project);
        let mut checkout = Self {
            container: Some(container),
            path,
            branch,
            submodules,
            worktrees: Vec::new(),
            thread: thread.to_owned(),
        };
        worktree_setup::begin(
            thread,
            strategy["branch"].as_str(),
            strategy["baseRef"].as_str(),
            &["fetch", "checkout", "submodules", "setup-script", "agent"],
        );
        // `worktreeSetup.cancel` stops the Git steps as a lost permission does.
        let asking = authorized;
        let authorized = &|| asking() && !worktree_setup::cancelled(thread);
        let filled = match layout {
            Some(cleared) => task_folder::Plan::read(tx, project, &root, strategy)?
                .unwrap_or_else(|| task_folder::Plan::bare(&root))
                .lay_out(tx, project, strategy, cleared, asked, authorized, &mut checkout),
            None => checkout.fill(tx, project, &root, strategy, scheduled, authorized),
        };
        filled
            // Still open: a script the launch waits for can be cancelled too.
            .and_then(|()| match worktree_setup::cancelled(thread) {
                true => Err("Worktree setup cancelled.".into()),
                false => Ok(()),
            })
            .inspect_err(|error| worktree_setup::finish(thread, "failed", Some(&error.to_string())))?;
        worktree_setup::settle(thread, "submodules");
        worktree_setup::prepared(thread, &checkout.branch, &checkout.path.to_string_lossy());
        Ok(checkout)
    }

    fn fill(
        &mut self,
        tx: &Transaction,
        project: &str,
        root: &Path,
        strategy: &Value,
        scheduled: bool,
        authorized: &dyn Fn() -> bool,
    ) -> Result<()> {
        if let Some(plan) = task_folder::Plan::read(tx, project, root, strategy)? {
            return plan.provision(tx, project, strategy, scheduled, authorized, self);
        }
        let root = checkpoint::root(root)?.ok_or("Project workspace must be a Git checkout root")?;
        self.add(&root, self.path.clone(), strategy, scheduled, authorized)
    }

    fn add(
        &mut self,
        root: &Path,
        path: PathBuf,
        strategy: &Value,
        scheduled: bool,
        authorized: &dyn Fn() -> bool,
    ) -> Result<()> {
        let fetching = || worktree_setup::stage(&self.thread, "fetch", "running", None);
        let (commit, remote_base) =
            Worktree::resolve(root, &self.branch, strategy, scheduled, authorized, &fetching)?;
        worktree_setup::settle(&self.thread, "fetch");
        worktree_setup::stage(&self.thread, "checkout", "running", None);
        self.worktrees.push(Worktree {
            root: root.to_owned(),
            path,
            branch: self.branch.clone(),
            commit,
            added: false,
        });
        self.worktrees.last_mut().unwrap().provision(
            &self.thread,
            remote_base.as_deref(),
            self.submodules.as_deref(),
            authorized,
        )
    }

    pub(super) fn location(&self) -> (&Path, &str) {
        (&self.path, &self.branch)
    }

    /// The launch committed, so the checkout stays unless its setup is cancelled.
    pub(super) fn keep(mut self) -> Created {
        Created {
            folder: self.container.take().expect("worktree directory").keep(),
            worktrees: std::mem::take(&mut self.worktrees),
        }
    }
}

/// A committed launch's checkout, held so a cancelled setup can take it back.
pub(super) struct Created {
    pub(super) folder: PathBuf,
    worktrees: Vec<Worktree>,
}

impl Created {
    /// Removes it as Node's cancelled launch does, forced and with the branches it made.
    /// False when part of it stays.
    pub(super) fn remove(mut self) -> bool {
        let mut clean = true;
        for checkout in self.worktrees.iter_mut().rev() {
            // The setup script may have moved the branch on; it goes all the same.
            if !checkout.commit.is_empty()
                && let Ok(at) = revision(&checkout.root, &format!("refs/heads/{}", checkout.branch))
            {
                checkout.commit = at;
            }
            clean &= checkout.cleanup();
        }
        clean
            && fs::remove_dir_all(&self.folder).map_or_else(
                |error| error.kind() == std::io::ErrorKind::NotFound,
                |()| true,
            )
    }
}

impl Drop for Checkout {
    fn drop(&mut self) {
        if self.container.is_none() {
            return;
        }
        worktree_setup::finish(&self.thread, "failed", None);
        let mut clean = true;
        for checkout in self.worktrees.iter().rev() {
            clean &= checkout.cleanup();
        }
        if !clean && let Some(container) = self.container.take() {
            eprintln!(
                "Could not remove failed thread worktree at {}",
                container.keep().display()
            );
        }
    }
}

pub(super) struct Worktree {
    pub(super) root: PathBuf,
    pub(super) path: PathBuf,
    pub(super) branch: String,
    pub(super) commit: String,
    pub(super) added: bool,
}

impl Worktree {
    fn resolve(
        root: &Path,
        branch: &str,
        strategy: &Value,
        scheduled: bool,
        authorized: &dyn Fn() -> bool,
        fetching: &dyn Fn(),
    ) -> Result<(String, Option<String>)> {
        git_project_value(root, &["check-ref-format", "--branch", branch])
            .ok()
            .filter(|name| *name == branch)
            .ok_or("Invalid worktree branch")?;
        if revision(root, &format!("refs/heads/{branch}")).is_ok() {
            return Err(format!("Worktree branch {branch:?} already exists").into());
        }
        base_commit(root, strategy, scheduled, authorized, fetching)
    }

    fn provision(
        &mut self,
        thread: &str,
        remote_base: Option<&str>,
        submodules: Option<&str>,
        authorized: &dyn Fn() -> bool,
    ) -> Result<()> {
        fs::create_dir_all(self.path.parent().ok_or("Missing worktree parent")?)?;
        if !authorized() {
            return Err("Missing orchestration permission".into());
        }
        let result = checked_git(
            checkpoint::git(&self.root)
                .args([
                    "-c",
                    "core.hooksPath=/dev/null",
                    "worktree",
                    "add",
                    "--no-track",
                    "-b",
                    &self.branch,
                    "--",
                ])
                .arg(&self.path)
                .arg(&self.commit),
            &format!("Could not create thread worktree on branch {}", self.branch),
            authorized,
        );
        self.added = result.is_ok() || self.path.join(".git").is_file();
        result?;
        let (key, base) = match remote_base {
            Some(reference) => ("t3-merge-base-ref", reference),
            None => ("t3-project-base", self.commit.as_str()),
        };
        git_project_value(
            &self.path,
            &[
                "config",
                "--local",
                &format!("branch.{}.{key}", self.branch),
                base,
            ],
        )
        .map_err(|_| "Could not record the thread worktree base")?;
        worktree_setup::settle(thread, "checkout");
        self.update_submodules(thread, submodules, authorized)
    }

    /// `worktree add` leaves submodules empty, so they are filled the way the Node server does.
    pub(super) fn update_submodules(
        &self,
        thread: &str,
        setting: Option<&str>,
        authorized: &dyn Fn() -> bool,
    ) -> Result<()> {
        const MODES: [&str; 3] = ["recursive", "top-level", "none"];
        // HEAD, not the working tree: sparse patterns can leave .gitmodules and t3.json out.
        let Ok(listed) = git_project_value(&self.path, &["ls-tree", "HEAD", "--", ".gitmodules"])
        else {
            return Ok(());
        };
        if listed.is_empty() {
            return Ok(());
        }
        let mode = match setting.filter(|mode| MODES.contains(mode)) {
            Some(mode) => mode.to_owned(),
            None => git_project_value(&self.path, &["show", "HEAD:t3.json"])
                .ok()
                .and_then(|source| crate::theme_cli::parse_settings(&source))
                .and_then(|file| file["worktreeSubmodules"].as_str().map(str::to_owned))
                .filter(|mode| MODES.contains(&mode.as_str()))
                .unwrap_or_else(|| "recursive".into()),
        };
        if mode == "none" {
            let source = if setting.is_some_and(|mode| MODES.contains(&mode)) {
                "disabled in settings"
            } else {
                "disabled in t3.json"
            };
            worktree_setup::stage(thread, "submodules", "skipped", Some(source));
            return Ok(());
        }
        worktree_setup::stage(thread, "submodules", "running", None);
        let mut command = checkpoint::git(&self.path);
        command.args(["-c", "core.hooksPath=/dev/null", "submodule", "update", "--init"]);
        if mode == "recursive" {
            command.arg("--recursive");
        }
        checked_git(&mut command, "Could not initialize the thread worktree's submodules", authorized)
    }

    fn cleanup(&self) -> bool {
        if !self.added {
            return true;
        }
        let removed = checkpoint::git(&self.root)
            .args(["-c", "core.hooksPath=/dev/null", "worktree", "remove", "--force", "--"])
            .arg(&self.path)
            .output()
            .is_ok_and(|output| output.status.success());
        if !removed {
            return false;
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
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worktrees_go_where_cleanup_looks() {
        let home = std::env::temp_dir().join("home");
        let at = |setting: &str| {
            worktrees_directory(&home.join("userdata"), &json!({"worktreesDirectory":setting}))
        };
        assert_eq!(at("").unwrap(), home.join("worktrees"));
        let chosen = home.join("chosen");
        assert_eq!(at(chosen.to_str().unwrap()).unwrap(), chosen);
        assert!(at("relative").is_err());
        assert!(at(if cfg!(windows) { "C:\\" } else { "/" }).is_err());
        let prefix = folder_prefix(Path::new("repo"), "feature/a-very-long-branch-name-here");
        assert!(prefix.starts_with("feature-a-very-long-bra-"), "{prefix}");
    }
}
