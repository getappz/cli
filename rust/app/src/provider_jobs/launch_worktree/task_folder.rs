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
