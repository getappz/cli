use super::*;

struct Repository {
    name: String,
    path: PathBuf,
}

pub(super) struct Plan {
    root: PathBuf,
    anchor: PathBuf,
    project_is_repository: bool,
    tracked: Vec<Repository>,
    selected: Vec<usize>,
}

impl Plan {
    pub(super) fn read(
        tx: &Transaction,
        project: &str,
        root: &Path,
        strategy: &Value,
    ) -> Result<Option<Self>> {
        let folders: String = tx.query_row(
            "SELECT tracked_folders_json FROM projection_projects WHERE project_id=?1",
            [project],
            |row| row.get(0),
        )?;
        let folders: Vec<Value> = serde_json::from_str(&folders)?;
        let mut tracked = Vec::<Repository>::new();
        for folder in folders {
            let Some((name, path)) = folder["name"].as_str().zip(folder["path"].as_str()) else {
                continue;
            };
            let Ok(path) = fs::canonicalize(path) else {
                continue;
            };
            if path == root
                || tracked.iter().any(|repo| repo.path == path)
                || checkpoint::root(&path)?.is_none()
                || git_project_value(&path, &["rev-parse", "--show-superproject-working-tree"])
                    .is_ok_and(|parent| !parent.is_empty())
            {
                continue;
            }
            tracked.push(Repository {
                name: name.to_owned(),
                path,
            });
        }
        let requested = strategy["repositories"].as_array();
        if tracked.is_empty() && requested.is_none_or(Vec::is_empty) {
            return Ok(None);
        }
        let project_is_repository = checkpoint::root(root)?.is_some();
        let mut anchor = root.to_owned();
        let reachable = |path: &Path| {
            root.ancestors()
                .any(|candidate| path.starts_with(candidate))
        };
        for repository in tracked.iter().filter(|repo| reachable(&repo.path)) {
            while !repository.path.starts_with(&anchor) {
                anchor = anchor.parent().expect("same filesystem").to_owned();
            }
        }
        let mut selected = Vec::new();
        if let Some(requested) = requested {
            for request in requested {
                let path = request["path"].as_str().ok_or("Missing repository path")?;
                let canonical = fs::canonicalize(path).ok();
                let index = tracked
                    .iter()
                    .position(|repo| Some(&repo.path) == canonical.as_ref())
                    .ok_or_else(|| {
                        format!("{path:?} is not a tracked Git repository of this project")
                    })?;
                if !reachable(&tracked[index].path) {
                    return Err(
                        format!("{path:?} shares no common root with the project folder").into(),
                    );
                }
                if !selected.contains(&index) {
                    selected.push(index);
                }
            }
        } else {
            selected.extend(
                tracked
                    .iter()
                    .enumerate()
                    .filter_map(|(index, repo)| reachable(&repo.path).then_some(index)),
            );
        }
        selected.retain(|&index| revision(&tracked[index].path, "HEAD").is_ok());
        if requested.is_none() && selected.len() > 8 {
            selected.clear();
        }
        selected.sort_by_key(|&index| tracked[index].path.components().count());
        Ok(Some(Self {
            root: root.to_owned(),
            anchor,
            project_is_repository,
            tracked,
            selected,
        }))
    }

    pub(super) fn provision(
        &self,
        tx: &Transaction,
        project: &str,
        strategy: &Value,
        scheduled: bool,
        authorized: &dyn Fn() -> bool,
        checkout: &mut Checkout,
    ) -> Result<()> {
        if !authorized() {
            return Err("Missing orchestration permission".into());
        }
        let folder = checkout.path.clone();
        let offset = self.root.strip_prefix(&self.anchor)?;
        if !offset.as_os_str().is_empty() {
            checkout.path = folder.join(offset);
        }
        if self.project_is_repository {
            checkout.add(
                &self.root,
                checkout.path.clone(),
                strategy,
                scheduled,
                authorized,
            )?;
        } else {
            self.link_project(&self.root, &checkout.path)?;
        }
        let mut repositories = Vec::new();
        let real_folder = fs::canonicalize(&folder)?;
        for &index in &self.selected {
            let repository = &self.tracked[index];
            let path = folder.join(repository.path.strip_prefix(&self.anchor)?);
            match fs::symlink_metadata(&path) {
                Ok(metadata) if !metadata.is_dir() || fs::read_dir(&path)?.next().is_some() => {
                    continue;
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            let mut parent = path.parent().ok_or("Missing repository parent")?;
            while !parent.try_exists()? {
                parent = parent.parent().ok_or("Missing worktree folder")?;
            }
            if !fs::canonicalize(parent)?.starts_with(&real_folder) {
                return Err("A repository checkout would leave the task folder".into());
            }
            let base = repository_base(&repository.path, strategy);
            checkout.add(&repository.path, path.clone(), &base, false, authorized)?;
            repositories.push(json!({
                "repositoryPath": repository.path,
                "worktreePath": path,
                "name": repository.name,
            }));
        }
        tx.execute(
            "INSERT INTO task_folders(root,real_root,project_id,project_root,anchor,project_path,project_is_worktree,repositories_json,created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![
                folder.to_str(), real_folder.to_str(), project, self.root.to_str(), self.anchor.to_str(),
                checkout.path.to_str(), self.project_is_repository, json!(repositories).to_string(), now(),
            ],
        )?;
        Ok(())
    }

    /// A project that tracks no other repositories.
    pub(super) fn bare(root: &Path) -> Self {
        Self {
            root: root.to_owned(),
            anchor: root.to_owned(),
            project_is_repository: checkpoint::root(root).is_ok_and(|root| root.is_some()),
            tracked: Vec::new(),
            selected: Vec::new(),
        }
    }

    /// Node's creation by the project's own `worktreeLayout.create`: its command makes the
    /// checkouts, and only worktrees on the thread's branch are adopted.
    pub(super) fn lay_out(
        &self,
        tx: &Transaction,
        project: &str,
        strategy: &Value,
        cleared: crate::serve::layout_commands::run::Cleared,
        asked: Asked,
        authorized: &dyn Fn() -> bool,
        checkout: &mut Checkout,
    ) -> Result<()> {
        use crate::serve::layout_commands::create::{Layout, create};
        if !authorized() {
            return Err("Missing orchestration permission".into());
        }
        let folder = checkout.path.clone();
        let project_path = folder.join(self.root.strip_prefix(&self.anchor)?);
        let tracked: Vec<_> = self
            .tracked
            .iter()
            .filter_map(|repository| {
                let offset = repository.path.strip_prefix(&self.anchor).ok()?;
                Some((repository.path.clone(), folder.join(offset)))
            })
            .collect();
        let selected: Vec<_> = self
            .selected
            .iter()
            .map(|&index| self.tracked[index].path.clone())
            .collect();
        worktree_setup::stage(&checkout.thread, "checkout", "running", None);
        let layout = Layout {
            project,
            root: &folder,
            project_root: &self.root,
            project_path: &project_path,
            project_is_repository: self.project_is_repository,
            tracked: &tracked,
            selected: &selected,
            branch: &checkout.branch,
            base_branch: strategy["baseRef"].as_str().unwrap_or_default(),
        };
        let laid_out = create(tx, cleared, &layout, || asked, authorized)?;
        let branch = checkout.branch.clone();
        let mut adopt = |root: &Path, path: &Path| {
            // A branch the command found already there is not this thread's to delete.
            let commit = if laid_out.branch_made_in.iter().any(|made| made == root) {
                revision(root, &format!("refs/heads/{branch}")).unwrap_or_default()
            } else {
                String::new()
            };
            checkout.worktrees.push(Worktree {
                root: root.to_owned(),
                path: path.to_owned(),
                branch: branch.clone(),
                commit,
                added: true,
            });
        };
        if laid_out.project_is_worktree {
            adopt(&self.root, &project_path);
        }
        for (repository, worktree) in &laid_out.repositories {
            adopt(repository, worktree);
        }
        checkout.path = project_path;
        worktree_setup::settle(&checkout.thread, "checkout");
        let repositories: Vec<_> = laid_out
            .repositories
            .iter()
            .map(|(repository, worktree)| {
                let name = self
                    .tracked
                    .iter()
                    .find(|tracked| tracked.path == *repository);
                json!({
                    "repositoryPath": repository,
                    "worktreePath": worktree,
                    "name": name.map_or_else(String::new, |tracked| tracked.name.clone()),
                })
            })
            .collect();
        tx.execute(
            "INSERT INTO task_folders(root,real_root,project_id,project_root,anchor,project_path,project_is_worktree,repositories_json,created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![
                folder.to_str(), fs::canonicalize(&folder)?.to_str(), project, self.root.to_str(), self.anchor.to_str(),
                checkout.path.to_str(), laid_out.project_is_worktree, json!(repositories).to_string(), now(),
            ],
        )?;
        Ok(())
    }

    fn link_project(&self, source: &Path, target: &Path) -> Result<()> {
        fs::create_dir_all(target)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            let from = entry.path();
            if entry.file_name() == ".git" || self.tracked.iter().any(|repo| repo.path == from) {
                continue;
            }
            let to = target.join(entry.file_name());
            if self.tracked.iter().any(|repo| repo.path.starts_with(&from)) {
                self.link_project(&from, &to)?;
            } else {
                link(&from, &to)?;
            }
        }
        Ok(())
    }
}

pub(super) fn relink(
    tx: &Transaction,
    project: &str,
    root: &Path,
    target: &Path,
    recorded: &[PathBuf],
) -> Result<()> {
    let root = fs::canonicalize(root)?;
    let mut plan = Plan::read(tx, project, &root, &json!({}))?.unwrap_or_else(|| Plan {
        project_is_repository: false,
        ..Plan::bare(&root)
    });
    // A recorded repository the project no longer tracks still gets its worktree, never a link.
    plan.tracked.extend(
        recorded
            .iter()
            .filter_map(|path| fs::canonicalize(path).ok())
            .map(|path| Repository {
                name: String::new(),
                path,
            }),
    );
    plan.link_project(&root, target)
}

fn repository_base(root: &Path, strategy: &Value) -> Value {
    let wanted = strategy["baseRef"].as_str().unwrap_or("HEAD");
    let wanted = wanted.strip_prefix("refs/heads/").unwrap_or(wanted);
    let wanted = wanted.strip_prefix("origin/").unwrap_or(wanted);
    let exists = |name: &str| {
        revision(root, &format!("refs/heads/{name}")).is_ok()
            || revision(root, &format!("refs/remotes/origin/{name}")).is_ok()
    };
    let default = git_project_value(root, &["symbolic-ref", "refs/remotes/origin/HEAD"]).ok();
    let current = git_project_value(root, &["symbolic-ref", "--short", "HEAD"]).ok();
    let branch = (wanted != "HEAD" && exists(wanted))
        .then_some(wanted)
        .or_else(|| {
            default
                .as_deref()
                .and_then(|name| name.strip_prefix("refs/remotes/origin/"))
        })
        .or(current.as_deref());
    let base = match branch {
        Some(name) if revision(root, &format!("refs/heads/{name}")).is_ok() => name.to_owned(),
        Some(name) if revision(root, &format!("refs/remotes/origin/{name}")).is_ok() => {
            format!("origin/{name}")
        }
        _ => "HEAD".to_owned(),
    };
    json!({"baseRef":base, "startFromOrigin":base != "HEAD" && strategy["startFromOrigin"] == true})
}

#[cfg(unix)]
fn link(from: &Path, to: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(from, to)
}

#[cfg(windows)]
fn link(from: &Path, to: &Path) -> std::io::Result<()> {
    if from.is_dir() {
        std::os::windows::fs::symlink_dir(from, to)
    } else {
        std::os::windows::fs::symlink_file(from, to)
    }
}

/// Whether a folder holds anything a new worktree would cover.
fn occupied(target: &Path) -> bool {
    match fs::symlink_metadata(target) {
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
        Ok(found) if !found.is_dir() => true,
        Ok(_) => fs::read_dir(target).map_or(true, |mut entries| entries.next().is_some()),
    }
}

/// The repository that pins a submodule owns its checkout.
fn submodule(folder: &Path) -> bool {
    let Some(owner) = folder
        .ancestors()
        .skip(1)
        .find(|owner| owner.join(".git").exists())
    else {
        return false;
    };
    let Ok(inner) = folder.strip_prefix(owner) else {
        return false;
    };
    let inner = inner.to_string_lossy().replace('\\', "/");
    let args = ["config", "-f", ".gitmodules", "--get-regexp", r"\.path$"];
    git_project_value(owner, &args).is_ok_and(|declared| {
        declared
            .lines()
            .filter_map(|line| line.split_once(' '))
            .any(|(_, path)| path == inner)
    })
}

/// Replaces the links down to `relative` with real folders that link their other entries, so a
/// worktree can go there without reaching into the project.
fn open_linked(source: &Path, target: &Path, relative: &Path) -> std::io::Result<bool> {
    let plan = Plan {
        root: source.to_owned(),
        anchor: source.to_owned(),
        project_is_repository: false,
        tracked: vec![Repository {
            name: String::new(),
            path: source.join(relative),
        }],
        selected: Vec::new(),
    };
    let (mut source, mut target) = (source.to_owned(), target.to_owned());
    let count = relative.components().count();
    for (index, segment) in relative.components().enumerate() {
        source.push(segment);
        target.push(segment);
        let last = index + 1 == count;
        if let Ok(linked) = fs::read_link(&target) {
            let linked = target.parent().expect("inside the task folder").join(linked);
            if fs::canonicalize(linked).ok() != fs::canonicalize(&source).ok() {
                return Ok(false);
            }
            // A folder link is removed as a folder on Windows.
            fs::remove_file(&target).or_else(|_| fs::remove_dir(&target))?;
            if !last {
                plan.link_project(&source, &target)
                    .map_err(std::io::Error::other)?;
            }
        } else if !last {
            fs::create_dir_all(&target)?;
        }
    }
    Ok(true)
}

/// Node's `addRepository`: a worktree of one more tracked folder in the thread's task folder.
/// An error is the `TaskFolderError` detail.
pub(crate) fn add_repository(
    dir: &Path,
    thread_id: &str,
    repository: &str,
    authorized: &dyn Fn() -> bool,
) -> std::result::Result<Value, String> {
    const UNREAD: &str = "Could not read the thread";
    let mut db = super::super::open(dir).map_err(|_| UNREAD)?;
    // Held across the checkout, so two adds of one folder cannot both pass the checks.
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| UNREAD)?;
    let thread = super::super::organize::read_thread(&tx, thread_id).map_err(|_| UNREAD)?;
    let (Some(worktree), Some(recorded)) =
        (thread["worktreePath"].as_str(), thread["branch"].as_str())
    else {
        return Err("This thread does not work in a worktree.".into());
    };
    let found = crate::project_cli::task_folder(&tx, Path::new(worktree))
        .map_err(|_| "Could not read the task folder")?;
    if found.is_null() {
        return Err(format!("\"{worktree}\" is not inside a task folder."));
    }
    let text = |key: &str| PathBuf::from(found[key].as_str().unwrap_or_default());
    let (root, anchor) = (text("root"), text("anchor"));
    let (project_root, project_path) = (text("projectRoot"), text("projectPath"));
    let project_is_worktree = found["projectIsWorktree"] == true;
    let mut repositories = found["repositories"].as_array().cloned().unwrap_or_default();
    // The thread's record lags a rename of its branch, so a checkout says which one it is.
    let checked_out = if project_is_worktree {
        Some(project_path.clone())
    } else {
        repositories
            .first()
            .and_then(|entry| entry["worktreePath"].as_str())
            .map(PathBuf::from)
    };
    let branch = checked_out
        .and_then(|path| git_project_value(&path, &["symbolic-ref", "--short", "HEAD"]).ok())
        .unwrap_or_else(|| recorded.to_owned());
    let project = found["projectId"].as_str().unwrap_or_default();
    const NO_PROJECT: &str = "Could not read the project";
    let folders: String = tx
        .query_row(
            "SELECT tracked_folders_json FROM projection_projects WHERE project_id=?1",
            [project],
            |row| row.get(0),
        )
        .map_err(|_| NO_PROJECT)?;
    let folders: Vec<Value> = serde_json::from_str(&folders).map_err(|_| NO_PROJECT)?;
    let wanted = fs::canonicalize(repository).ok();
    let (name, path) = folders
        .iter()
        .filter_map(|folder| folder["name"].as_str().zip(folder["path"].as_str()))
        .find(|(_, path)| wanted.is_some() && fs::canonicalize(path).ok() == wanted)
        .ok_or_else(|| format!("\"{repository}\" is not a tracked folder of the project."))?;
    let path = PathBuf::from(path);
    // Rows Node wrote hold plain paths; Rust's hold resolved ones. Compare what they resolve to.
    let resolved = |path: &Path| fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let real = resolved(&path);
    if checkpoint::root(&real).ok().flatten().is_none() {
        return Err(format!("\"{repository}\" is not a Git repository."));
    }
    if submodule(&path) {
        return Err(format!("{name} is a submodule, so it comes with its repository."));
    }
    if repositories.iter().any(|entry| {
        entry["repositoryPath"]
            .as_str()
            .is_some_and(|other| resolved(Path::new(other)) == real)
    }) {
        return Err(format!("{name} already has a worktree in this thread."));
    }
    let Ok(offset) = real.strip_prefix(resolved(&anchor)) else {
        return Err(format!(
            "{name} lies outside the folders this thread's worktree was laid out for. Start a new worktree thread to include it."
        ));
    };
    let target = root.join(offset);
    let inside = real
        .strip_prefix(resolved(&project_root))
        .ok()
        .filter(|inner| !project_is_worktree && !inner.as_os_str().is_empty());
    // The link can be the path itself or a folder above it.
    let was_linked = inside.is_some() && fs::canonicalize(&target).ok().as_ref() == Some(&real);
    let opened = match inside {
        Some(inner) => open_linked(&project_root, &project_path, inner)
            .map_err(|_| "Could not prepare the folder")?,
        None => true,
    };
    if !opened || occupied(&target) {
        return Err(format!(
            "{} already holds files, so no worktree can go there.",
            target.display()
        ));
    }
    // The link the worktree took the place of comes back when the worktree does not stay.
    let relink = || {
        if was_linked {
            let _ = fs::remove_dir(&target);
            if let Err(error) = link(&path, &target) {
                eprintln!("Could not link {} again: {error}", target.display());
            }
        }
    };
    let config = super::super::settings(dir).map_err(|_| "Could not read settings")?;
    let from_origin = config["projectSettingsOverrides"][project]
        .get("newWorktreesStartFromOrigin")
        .unwrap_or(&config["newWorktreesStartFromOrigin"])
        .as_bool()
        .unwrap_or(true);
    let created = checkout(&path, &target, &branch, from_origin, thread_id, authorized);
    let Ok(created) = created else {
        relink();
        return Err(format!("Could not create the {name} worktree"));
    };
    repositories.push(json!({"repositoryPath":path,"worktreePath":target,"name":name}));
    let saved = tx
        .execute(
            "UPDATE task_folders SET repositories_json=?2 WHERE root=?1",
            params![found["root"].as_str(), json!(repositories).to_string()],
        )
        .and_then(|_| tx.commit());
    if saved.is_err() {
        created.cleanup();
        relink();
        return Err("Could not save the task folder".into());
    }
    let mut folder = found.clone();
    folder["repositories"] = json!(repositories);
    Ok(folder)
}

/// The thread's branch in `repository` at `target`, started from the default branch when the
/// repository does not have it yet.
fn checkout(
    repository: &Path,
    target: &Path,
    branch: &str,
    from_origin: bool,
    thread: &str,
    authorized: &dyn Fn() -> bool,
) -> Result<Worktree> {
    let worktree = |commit| Worktree {
        root: repository.to_owned(),
        path: target.to_owned(),
        branch: branch.to_owned(),
        commit,
        added: false,
    };
    fs::create_dir_all(target.parent().ok_or("Missing worktree parent")?)?;
    let (made, result) = if revision(repository, &format!("refs/heads/{branch}")).is_ok() {
        // Checked out, not started again. No commit, so cleanup never deletes this branch.
        let mut made = worktree(String::new());
        let added = checked_git(
            checkpoint::git(repository)
                .args(["-c", "core.hooksPath=/dev/null", "worktree", "add", "--"])
                .arg(target)
                .arg(branch),
            &format!("Could not create thread worktree on branch {branch}"),
            authorized,
        );
        made.added = added.is_ok() || target.join(".git").is_file();
        let result = added.and_then(|()| made.update_submodules(thread, None, authorized));
        (made, result)
    } else {
        let start = repository_base(repository, &json!({"startFromOrigin":from_origin}));
        let (commit, remote_base) =
            Worktree::resolve(repository, branch, &start, false, authorized, &|| {})?;
        let mut made = worktree(commit);
        let result = made.provision(thread, remote_base.as_deref(), None, authorized);
        (made, result)
    };
    if let Err(error) = result {
        made.cleanup();
        return Err(error);
    }
    Ok(made)
}
