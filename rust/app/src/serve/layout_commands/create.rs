//! A project's own `worktreeLayout.create`, run where Node's `TaskFolders.create` runs it: what it
//! leaves is adopted only when it is a worktree this server can later remove, and a creation that
//! fails is rolled back.

use super::Asked;
use super::run::{Cleared, FAILED, Folder, clear, run};
use rusqlite::Connection;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

/// The folder a creation is asked to lay out.
pub(crate) struct Layout<'a> {
    pub project: &'a str,
    pub root: &'a Path,
    pub project_root: &'a Path,
    /// Where the project's folder goes inside `root`.
    pub project_path: &'a Path,
    pub project_is_repository: bool,
    /// Every repository the project tracks, mapped into `root` as it maps into the anchor.
    pub tracked: &'a [(PathBuf, PathBuf)],
    /// The repositories the person selected, which the command is told about.
    pub selected: &'a [PathBuf],
    pub branch: &'a str,
    pub base_branch: &'a str,
}

/// What the command made, every checkout adopted.
#[derive(Debug, PartialEq)]
pub(crate) struct LaidOut {
    pub project_is_worktree: bool,
    /// `(repository, worktree)` for each tracked repository the command checked out.
    pub repositories: Vec<(PathBuf, PathBuf)>,
    /// Repositories that had no branch by this name before the command ran.
    pub branch_made_in: Vec<PathBuf>,
}

/// Runs the cleared command and adopts what it made. On failure everything it made is removed,
/// the project's `remove` command first when it started, and the folder at `layout.root` with it.
pub(crate) fn create(
    db: &Connection,
    cleared: Cleared,
    layout: &Layout,
    asked: impl Fn() -> Asked,
    wanted: impl FnOnce() -> bool,
) -> Result<LaidOut, String> {
    let checked_out_from: Vec<&Path> = layout
        .project_is_repository
        .then_some(layout.project_root)
        .into_iter()
        .chain(
            layout
                .tracked
                .iter()
                .map(|(repository, _)| repository.as_path()),
        )
        .collect();
    let mut made_in = Vec::new();
    let folder = Folder {
        root: layout.root,
        project_path: layout.project_path,
        branch: layout.branch,
        base_branch: layout.base_branch,
        repositories: layout.selected,
    };
    // Listed only once it is the command's turn: a branch that appeared during the wait is not
    // this attempt's to delete.
    let ran = run(db, cleared, &folder, &asked, || {
        made_in = checked_out_from
            .iter()
            .filter(|repository| !has_branch(repository, layout.branch))
            .map(|repository| repository.to_path_buf())
            .collect();
        wanted()
    });
    let started = match &ran {
        Ok(started) => *started,
        Err(error) => error.starts_with(FAILED),
    };
    // Whatever the command checked out where a repository belongs is the thread's. Adopted even
    // when the command failed, so the rollback removes it instead of leaking it.
    let mut adopted = Vec::new();
    let mut refused = Vec::new();
    for (repository, worktree) in layout.tracked {
        if !is_repository(worktree) {
            continue;
        }
        match unadoptable(repository, worktree, layout.branch) {
            None => adopted.push((repository.clone(), worktree.clone())),
            Some(reason) => refused.push(reason),
        }
    }
    let project_is_worktree = layout.project_is_repository && is_repository(layout.project_path);
    let outcome = match ran {
        Err(error) => Err(error),
        Ok(false) => Err("Missing orchestration permission".into()),
        Ok(true) if !layout.project_path.exists() => Err(format!(
            "The project's worktree layout command left no folder at {}.",
            layout.project_path.display()
        )),
        Ok(true) => {
            if project_is_worktree
                && let Some(reason) =
                    unadoptable(layout.project_root, layout.project_path, layout.branch)
            {
                refused.push(reason);
            }
            if refused.is_empty() {
                Ok(())
            } else {
                Err(format!(
                    "The project's worktree layout command must make each checkout with git worktree add on the thread's branch: {}.",
                    refused.join("; ")
                ))
            }
        }
    };
    match outcome {
        Ok(()) => Ok(LaidOut {
            project_is_worktree,
            repositories: adopted,
            branch_made_in: made_in,
        }),
        Err(error) => {
            if started {
                // Node tells the teardown about the tracked checkouts only, not the project's own.
                let told: Vec<_> = adopted
                    .iter()
                    .map(|(repository, _)| repository.clone())
                    .collect();
                let mut checkouts = adopted;
                if project_is_worktree
                    && unadoptable(layout.project_root, layout.project_path, layout.branch)
                        .is_none()
                {
                    checkouts.push((layout.project_root.into(), layout.project_path.into()));
                }
                roll_back(db, layout, &checkouts, &told, &checked_out_from, &made_in, &asked);
            }
            Err(error)
        }
    }
}

fn roll_back(
    db: &Connection,
    layout: &Layout,
    checkouts: &[(PathBuf, PathBuf)],
    told: &[PathBuf],
    checked_out_from: &[&Path],
    made_in: &[PathBuf],
    asked: &impl Fn() -> Asked,
) {
    if let Some(Ok(remove)) = clear(db, layout.project, layout.project_root, "remove", asked()) {
        let folder = Folder {
            root: layout.root,
            project_path: layout.project_path,
            branch: layout.branch,
            base_branch: "",
            repositories: told,
        };
        if let Err(error) = run(db, remove, &folder, asked, || true) {
            eprintln!("{error}");
        }
    }
    // Children first: a worktree nested in another must go before the one that holds it.
    let mut checkouts: Vec<_> = checkouts.iter().collect();
    checkouts.sort_by_key(|(_, worktree)| std::cmp::Reverse(worktree.components().count()));
    for (repository, worktree) in checkouts {
        let _ = git(repository)
            .args(["worktree", "remove", "--force", "--"])
            .arg(worktree)
            .output();
    }
    // A checkout this service refused goes as files; only then may Git forget it.
    if let Err(error) = fs::remove_dir_all(layout.root)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!(
            "A failed task folder was not fully removed at {}: {error}",
            layout.root.display()
        );
    }
    for repository in checked_out_from {
        let _ = git(repository).args(["worktree", "prune"]).output();
    }
    // Only now that no checkout is registered on it.
    for repository in made_in {
        let _ = git(repository)
            .args(["branch", "-D", "--", layout.branch])
            .output();
    }
}

fn git(cwd: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(cwd)
        .args(["-c", "core.hooksPath=/dev/null"])
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    command
}

fn git_value(cwd: &Path, args: &[&str]) -> Option<String> {
    let output = git(cwd).args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn has_branch(repository: &Path, branch: &str) -> bool {
    git_value(
        repository,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )
    .is_some()
}

fn is_repository(path: &Path) -> bool {
    fs::symlink_metadata(path.join(".git")).is_ok()
}

fn real(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_owned())
}

/// The checkout's own Git directory when it is a worktree linked to `repository`.
fn linked_git_dir(repository: &Path, worktree: &Path) -> Option<PathBuf> {
    let pointer = fs::read_to_string(worktree.join(".git")).ok()?;
    let resolved = worktree.join(pointer.trim().strip_prefix("gitdir:")?.trim());
    let common = git_value(repository, &["rev-parse", "--git-common-dir"])?;
    if !real(&resolved).starts_with(real(&repository.join(common)).join("worktrees")) {
        return None;
    }
    // Git registers one path per worktree: a copy of the checkout elsewhere points here too.
    let registered = fs::read_to_string(resolved.join("gitdir")).ok()?;
    let registered = Path::new(registered.trim()).parent()?;
    (real(registered) == real(worktree)).then_some(resolved)
}

/// Why `worktree` cannot be adopted, or `None` when it is a linked worktree on `branch`.
pub(crate) fn unadoptable(repository: &Path, worktree: &Path, branch: &str) -> Option<String> {
    if linked_git_dir(repository, worktree).is_none() {
        return Some(format!(
            "{} is not a Git worktree of {}",
            worktree.display(),
            repository.display()
        ));
    }
    // Asked of Git: a reftable repository's HEAD file names no branch.
    let head = git_value(worktree, &["symbolic-ref", "--short", "-q", "HEAD"]);
    (head.as_deref() != Some(branch))
        .then(|| format!("{} is not on the branch {branch}", worktree.display()))
}

#[cfg(test)]
mod tests {
    use super::{super::approve, *};
    use serde_json::json;

    struct Fixture {
        state: tempfile::TempDir,
        repo: tempfile::TempDir,
        folders: tempfile::TempDir,
        db: Connection,
    }

    fn git_ok(cwd: &Path, args: &[&str]) {
        assert!(
            git(cwd).args(args).output().unwrap().status.success(),
            "{args:?}"
        );
    }

    fn fixture(create: &str, remove: &str) -> Fixture {
        let state = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let folders = tempfile::tempdir().unwrap();
        git_ok(repo.path(), &["init", "-q", "-b", "main"]);
        let layout = json!({"worktreeLayout":{"create":create,"remove":remove}});
        fs::write(repo.path().join("t3.json"), layout.to_string()).unwrap();
        git_ok(repo.path(), &["add", "."]);
        git_ok(
            repo.path(),
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-qm",
                "init",
            ],
        );
        let db = Connection::open(state.path().join("statev2.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE projection_projects(project_id TEXT PRIMARY KEY, workspace_root TEXT NOT NULL, deleted_at TEXT);
             CREATE TABLE layout_command_approvals(project_id TEXT NOT NULL, kind TEXT NOT NULL, command_hash TEXT NOT NULL,
               approved_at TEXT NOT NULL, PRIMARY KEY(project_id, kind));",
        )
        .unwrap();
        db.execute(
            "INSERT INTO projection_projects(project_id,workspace_root) VALUES('p1',?1)",
            [repo.path().to_str().unwrap()],
        )
        .unwrap();
        for (kind, command) in [("create", create), ("remove", remove)] {
            let payload = json!({"projectId":"p1","approvals":[{"kind":kind,"command":command}]});
            approve(state.path(), &payload).unwrap();
        }
        Fixture {
            state,
            repo,
            folders,
            db,
        }
    }

    fn attempt(fixture: &Fixture) -> (PathBuf, Result<LaidOut, String>) {
        let _ = &fixture.state;
        let root = fixture.folders.path().join("task");
        fs::create_dir_all(&root).unwrap();
        let project_path = root.join("project");
        let layout = Layout {
            project: "p1",
            root: &root,
            project_root: fixture.repo.path(),
            project_path: &project_path,
            project_is_repository: true,
            tracked: &[],
            selected: &[],
            branch: "feature",
            base_branch: "main",
        };
        let cleared = clear(
            &fixture.db,
            "p1",
            fixture.repo.path(),
            "create",
            Asked::Permitted,
        )
        .unwrap()
        .unwrap();
        let created = create(&fixture.db, cleared, &layout, || Asked::Permitted, || true);
        (root, created)
    }

    #[test]
    fn a_worktree_on_the_branch_is_adopted() {
        let create = if cfg!(windows) {
            "git worktree add -q -b %T3_WORKTREE_BRANCH% %T3_WORKTREE_PROJECT_PATH%"
        } else {
            "git worktree add -q -b \"$T3_WORKTREE_BRANCH\" \"$T3_WORKTREE_PROJECT_PATH\""
        };
        let fixture = fixture(create, "exit 0");
        let (_, created) = attempt(&fixture);
        let laid_out = created.unwrap();
        assert!(laid_out.project_is_worktree);
        assert_eq!(
            laid_out.branch_made_in,
            vec![fixture.repo.path().to_path_buf()]
        );
    }

    #[test]
    fn a_checkout_off_the_branch_is_refused_and_rolled_back() {
        let create = if cfg!(windows) {
            "git worktree add -q -b other %T3_WORKTREE_PROJECT_PATH%"
        } else {
            "git worktree add -q -b other \"$T3_WORKTREE_PROJECT_PATH\""
        };
        let fixture = fixture(create, "exit 0");
        let (root, created) = attempt(&fixture);
        let error = created.unwrap_err();
        assert!(error.contains("is not on the branch feature"), "{error}");
        assert!(!root.exists());
        let listed = git_value(fixture.repo.path(), &["worktree", "list", "--porcelain"]).unwrap();
        assert_eq!(listed.matches("worktree ").count(), 1, "{listed}");
    }

    #[test]
    fn a_failed_command_removes_what_it_made_and_the_branch() {
        let create = if cfg!(windows) {
            "git worktree add -q -b %T3_WORKTREE_BRANCH% %T3_WORKTREE_PROJECT_PATH% && exit 4"
        } else {
            "git worktree add -q -b \"$T3_WORKTREE_BRANCH\" \"$T3_WORKTREE_PROJECT_PATH\" && exit 4"
        };
        let fixture = fixture(create, "exit 0");
        let (root, created) = attempt(&fixture);
        assert!(created.unwrap_err().contains("exit code 4"));
        assert!(!root.exists());
        assert!(!has_branch(fixture.repo.path(), "feature"));
    }

    #[test]
    fn a_rollback_teardown_gets_the_branch_and_no_project_repository() {
        let (create, remove) = if cfg!(windows) {
            (
                "git worktree add -q -b %T3_WORKTREE_BRANCH% %T3_WORKTREE_PROJECT_PATH% && exit 4",
                "set T3_WORKTREE_ > %T3_PROJECT_ROOT%\\removed.txt",
            )
        } else {
            (
                "git worktree add -q -b \"$T3_WORKTREE_BRANCH\" \"$T3_WORKTREE_PROJECT_PATH\" && exit 4",
                "env | grep ^T3_WORKTREE_ > \"$T3_PROJECT_ROOT/removed.txt\"",
            )
        };
        let fixture = fixture(create, remove);
        let (_, created) = attempt(&fixture);
        assert!(created.is_err());
        let told = fs::read_to_string(fixture.repo.path().join("removed.txt")).unwrap();
        assert!(told.contains("T3_WORKTREE_BRANCH=feature"), "{told}");
        assert!(
            told.lines()
                .filter(|line| line.starts_with("T3_WORKTREE_REPOSITORIES="))
                .all(|line| line.trim() == "T3_WORKTREE_REPOSITORIES="),
            "{told}"
        );
    }

    #[test]
    fn a_command_that_leaves_no_project_folder_fails() {
        let fixture = fixture("exit 0", "exit 0");
        let (_, created) = attempt(&fixture);
        assert!(created.unwrap_err().contains("left no folder at"));
    }
}
