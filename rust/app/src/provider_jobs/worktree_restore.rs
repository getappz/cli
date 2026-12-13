//! Node's `restoreMissingWorktree`: storage cleanup removes idle folders, and the thread's next
//! send, terminal or turn puts them back. Only a turn runs the worktree's setup.
use super::launch_worktree::{Worktree, primary_remote, relink_project, revision, submodules};
use super::*;
use crate::serve::layout_commands::{Asked, run};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

/// Threads sharing a folder restore it and run its setup one at a time.
static FOLDERS: Mutex<Option<HashMap<PathBuf, Arc<Mutex<()>>>>> = Mutex::new(None);

// `git worktree remove` skips pnpm junctions on Windows, leaving these behind without a checkout.
const LEFTOVERS: [&str; 2] = ["node_modules", ".next"];
// Kept in the worktree's Git admin folder, as Node's is, so an interrupted checkout is finished.
const PENDING_SUBMODULES: &str = "t3-submodules-pending";

struct Restore<'a> {
    db: &'a Connection,
    dir: &'a Path,
    thread: &'a str,
    project: String,
    branch: String,
    authorized: &'a dyn Fn() -> bool,
    /// The run whose turn start this is, which runs any setup still owed.
    setup: Option<&'a str>,
}

/// Turn start: the folder comes back and runs any setup it is still owed.
pub(super) fn restore(
    db: &Connection,
    dir: &Path,
    thread: &str,
    run: &str,
    authorized: &dyn Fn() -> bool,
) -> Result<()> {
    recreate(db, dir, thread, authorized, Some(run))
}

/// Whether the thread's worktree, or possibly a piece of its task folder, needs putting back.
pub(super) fn missing(db: &Connection, thread: &str) -> Result<bool> {
    let Some(path) = worktree_of(db, thread)? else {
        return Ok(false);
    };
    Ok(!path.exists()
        || is_leftover(&path)
        || admin_file(&path, PENDING_SUBMODULES).is_some_and(|mark| mark.exists())
        || !crate::project_cli::task_folder(db, &path)?.is_null())
}

/// Puts the folder back for a send or a terminal, leaving its setup to the next turn. Returns
/// without waiting when nothing is gone, so a running setup holds up neither.
pub(super) fn checkout(
    db: &Connection,
    dir: &Path,
    thread: &str,
    authorized: &dyn Fn() -> bool,
) -> Result<()> {
    if !missing(db, thread)? {
        return Ok(());
    }
    recreate(db, dir, thread, authorized, None)
}

/// The workspace lease of the thread's worktree, which cleanup removes it under. Not reentrant.
pub(super) fn lease(
    db: &Connection,
    thread: &str,
) -> Result<Option<crate::workspace_lease::Lease>> {
    Ok(worktree_of(db, thread)?.map(|path| crate::workspace_lease::acquire(&path)))
}

/// Node's `makePrepareTerminalLaunch`: a terminal inside the thread's worktree is launched as that
/// worktree's, which also names its lease. `None` leaves the launch as it is.
pub(crate) fn terminal_launch(dir: &Path, input: &Value) -> Option<Value> {
    let db = super::open(dir).ok()?;
    let thread = input["threadId"].as_str()?.trim();
    let worktree = worktree_of(&db, thread).ok()??;
    let cwd = input["cwd"]
        .as_str()
        .map_or(worktree.as_path(), |cwd| Path::new(cwd.trim()));
    let within = std::path::absolute(cwd)
        .ok()?
        .starts_with(std::path::absolute(&worktree).ok()?);
    if !within {
        return None;
    }
    let mut input = input.clone();
    input["worktreePath"] = json!(worktree);
    Some(input)
}

/// Puts the worktree back for a launch that found its folder gone. True when it can be tried again.
pub(crate) fn recreate_for_terminal(dir: &Path, launch: &Value) -> bool {
    let restore = || -> Result<()> {
        let db = super::open(dir)?;
        let thread = launch["threadId"].as_str().unwrap_or_default().trim();
        let _lease = launch["worktreePath"]
            .as_str()
            .map(|path| crate::workspace_lease::acquire(Path::new(path)));
        checkout(&db, dir, thread, &|| true)
    };
    restore()
        .inspect_err(|error| eprintln!("failed to recreate missing worktree: {error}"))
        .is_ok()
}

fn worktree_of(db: &Connection, thread: &str) -> Result<Option<PathBuf>> {
    let path: Option<Option<String>> = db
        .query_row(
            "SELECT json_extract(payload_json,'$.worktreePath')
             FROM orchestration_v2_projection_threads WHERE thread_id=?1",
            [thread],
            |row| row.get(0),
        )
        .optional()?;
    Ok(path
        .flatten()
        .map(PathBuf::from)
        .filter(|path| path.is_absolute()))
}

fn recreate(
    db: &Connection,
    dir: &Path,
    thread: &str,
    authorized: &dyn Fn() -> bool,
    setup: Option<&str>,
) -> Result<()> {
    let Some(path) = worktree_of(db, thread)? else {
        return Ok(());
    };
    let (project, branch): (String, Option<String>) = db.query_row(
        "SELECT project_id, json_extract(payload_json,'$.branch')
         FROM orchestration_v2_projection_threads WHERE thread_id=?1",
        [thread],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let folder = FOLDERS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get_or_insert_default()
        .entry(path.clone())
        .or_default()
        .clone();
    let _folder = folder
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(branch) = branch else {
        recreate_scratch(db, dir, &project, &path);
        return Ok(());
    };
    let restore = Restore {
        db,
        dir,
        thread,
        project,
        branch,
        authorized,
        setup,
    };
    restore.run(&path).map_err(|error| {
        Unrestored {
            summary: format!(
                "Could not recreate the worktree for branch '{}' at {}.",
                restore.branch,
                path.display()
            ),
            cause: error.to_string(),
        }
        .into()
    })
}

/// A worktree that could not be put back. Node words a refused send with the summary alone.
#[derive(Debug)]
pub(super) struct Unrestored {
    pub(super) summary: String,
    cause: String,
}

impl std::fmt::Display for Unrestored {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(out, "{} {}", self.summary, self.cause)
    }
}

impl std::error::Error for Unrestored {}

/// Cleanup also prunes idle No project folders, which have no branch to restore from. An empty
/// folder, only directly inside the No project's own root, lets the thread run again.
fn recreate_scratch(db: &Connection, dir: &Path, project: &str, folder: &Path) {
    let root: Option<String> = db
        .query_row(
            "SELECT workspace_root FROM projection_projects WHERE project_id=?1",
            [project],
            |row| row.get(0),
        )
        .ok();
    let Some((scratch, root)) = crate::serve::managed_projects::scratch_root(dir).zip(root) else {
        return;
    };
    let real = fs::canonicalize(&scratch).unwrap_or_else(|_| scratch.clone());
    if !folder.exists()
        && folder.parent() == Some(Path::new(&root))
        && folder
            .parent()
            .is_some_and(|parent| parent == scratch || parent == real)
    {
        // Turn start reports a folder that is still missing.
        let _ = fs::create_dir_all(folder);
    }
}

fn is_leftover(folder: &Path) -> bool {
    !folder.join(".git").exists()
        && fs::read_dir(folder).is_ok_and(|mut entries| {
            entries.all(|entry| {
                entry.is_ok_and(|entry| {
                    LEFTOVERS.iter().any(|name| entry.file_name() == *name) && entry.path().is_dir()
                })
            })
        })
}

/// Only folders holding nothing but leftovers are cleared, never user files.
fn clear_leftovers(folder: &Path) -> Result<()> {
    if is_leftover(folder) {
        for entry in fs::read_dir(folder)? {
            fs::remove_dir_all(entry?.path())?;
        }
    }
    Ok(())
}

fn ignored_repositories(project_root: &Path) -> Vec<PathBuf> {
    let config = fs::read_to_string(project_root.join("t3.json"))
        .ok()
        .and_then(|source| crate::theme_cli::parse_settings(&source))
        .unwrap_or_default();
    config["ignoreRepositories"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(|entry| std::path::absolute(project_root.join(entry)).ok())
        .collect()
}

fn admin_file(worktree: &Path, name: &str) -> Option<PathBuf> {
    if !worktree.join(".git").is_file() {
        return None;
    }
    let admin = git_project_value(worktree, &["rev-parse", "--absolute-git-dir"]).ok()?;
    Some(Path::new(&admin).join(name))
}

impl Restore<'_> {
    fn run(&self, path: &Path) -> Result<()> {
        let record = crate::project_cli::task_folder(self.db, path)?;
        if !record.is_null() {
            return self.task_folder(&record);
        }
        let marker = self.setup_marker(path)?;
        if !path.exists() || is_leftover(path) {
            if !self.managed(path)? {
                return Ok(());
            }
            let root: String = self.db.query_row(
                "SELECT workspace_root FROM projection_projects WHERE project_id=?1",
                [&self.project],
                |row| row.get(0),
            )?;
            let added = self.add(Path::new(&root), path);
            // Marked even when the add failed partway, so the next turn still sets it up.
            if path.join(".git").is_file() {
                fs::create_dir_all(marker.parent().ok_or("Missing state folder")?)?;
                fs::write(&marker, "")?;
            }
            added?;
        } else {
            self.finish_submodules(path)?;
        }
        if let Some(run) = self.setup
            && marker.exists()
        {
            super::setup_script::rerun(self.db, self.dir, &self.project, self.thread, path, run)?;
            fs::remove_file(marker)?;
        }
        Ok(())
    }

    /// Node's `pending-worktree-setup` marker: a failed or stopped setup runs again next turn.
    fn setup_marker(&self, path: &Path) -> Result<PathBuf> {
        let resolved = std::path::absolute(path)?;
        let hash = Sha256::digest(resolved.to_string_lossy().as_bytes());
        Ok(self
            .dir
            .join("pending-worktree-setup")
            .join(format!("{hash:x}")))
    }

    /// Node's `isManagedWorktreePath`: `<managed folder>/<repository>/<worktree>`.
    fn managed(&self, path: &Path) -> Result<bool> {
        let mut existing = path;
        let mut missing = Vec::new();
        while !existing.exists() {
            let Some((parent, name)) = existing.parent().zip(existing.file_name()) else {
                return Ok(false);
            };
            missing.push(name);
            existing = parent;
        }
        let mut real = fs::canonicalize(existing)?;
        real.extend(missing.iter().rev());
        let roots = crate::serve::storage_cleanup::managed_worktree_roots(self.dir)?;
        Ok(roots.iter().any(|root| {
            fs::canonicalize(root).is_ok_and(|root| {
                real.strip_prefix(root)
                    .is_ok_and(|rest| rest.components().count() == 2)
            })
        }))
    }

    /// Checks the thread's branch out at `path` again. A branch that is gone comes back from where
    /// it was pushed, else from the project's current commit.
    fn add(&self, root: &Path, path: &Path) -> Result<()> {
        clear_leftovers(path)?;
        fs::create_dir_all(path.parent().ok_or("Missing worktree parent")?)?;
        git_project_value(root, &["worktree", "prune"])?;
        let branch = self.branch.as_str();
        let text = path.to_str().ok_or("Invalid worktree path")?;
        let mut base = None;
        let mut args = vec!["-c", "core.hooksPath=/dev/null", "worktree", "add"];
        let start;
        if revision(root, &format!("refs/heads/{branch}")).is_ok() {
            args.extend(["--", text, branch]);
        } else {
            let remote = primary_remote(root);
            let pushed = remote
                .as_ref()
                .map(|remote| format!("refs/remotes/{remote}/{branch}"))
                .filter(|name| revision(root, name).is_ok());
            start = match pushed {
                Some(pushed) => pushed,
                None => {
                    let current = git_project_value(root, &["symbolic-ref", "--quiet", "HEAD"]);
                    let head = remote.and_then(|remote| {
                        let head = format!("refs/remotes/{remote}/HEAD");
                        git_project_value(root, &["symbolic-ref", "--quiet", &head]).ok()
                    });
                    let start = current
                        .as_ref()
                        .ok()
                        .or(head.as_ref())
                        .cloned()
                        .unwrap_or_else(|| "HEAD".into());
                    let commit = revision(root, &start)?;
                    // A base without a remote cannot be fetched, so it is pinned to its commit.
                    base = Some(match head {
                        Some(head) => ("t3-merge-base-ref", head),
                        None => ("t3-project-base", commit.clone()),
                    });
                    commit
                }
            };
            args.extend(["-b", branch, "--", text, &start]);
        }
        git_project_value(root, &args)?;
        if let Some((key, value)) = base {
            let key = format!("branch.{branch}.{key}");
            git_project_value(path, &["config", "--local", &key, &value])?;
        }
        if let Some(mark) = admin_file(path, PENDING_SUBMODULES) {
            fs::write(mark, "")?;
        }
        self.finish_submodules(path)
    }

    fn finish_submodules(&self, path: &Path) -> Result<()> {
        let Some(mark) = admin_file(path, PENDING_SUBMODULES).filter(|mark| mark.exists()) else {
            return Ok(());
        };
        let checkout = Worktree {
            root: path.to_owned(),
            path: path.to_owned(),
            branch: self.branch.clone(),
            commit: String::new(),
            added: false,
        };
        let setting = submodules(&super::settings(self.dir)?, &self.project);
        checkout.update_submodules(self.thread, setting.as_deref(), self.authorized)?;
        fs::remove_file(mark)?;
        Ok(())
    }

    /// Node's `TaskFolders.restore`.
    fn task_folder(&self, record: &Value) -> Result<()> {
        let path = |value: &Value| {
            value
                .as_str()
                .map(PathBuf::from)
                .ok_or("Invalid task folder")
        };
        let project_root = path(&record["projectRoot"])?;
        let project_path = path(&record["projectPath"])?;
        let repositories = record["repositories"]
            .as_array()
            .ok_or("Invalid task folder")?
            .iter()
            .map(|entry| {
                Ok((
                    path(&entry["repositoryPath"])?,
                    path(&entry["worktreePath"])?,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        // A package manager may replace an excluded dependency's worktree with its own clone. The
        // thread resumes without it instead of refusing the clone, unless the project tracks it
        // by hand.
        let ignored = ignored_repositories(&project_root);
        let by_hand = self.tracked_by_hand(record)?;
        let (stale, mut repositories): (Vec<_>, Vec<_>) =
            repositories.into_iter().partition(|(repository, worktree)| {
                fs::symlink_metadata(worktree.join(".git")).is_ok_and(|git| git.is_dir())
                    && ignored.iter().any(|root| repository.starts_with(root))
                    && repository.starts_with(&project_root)
                    && worktree.starts_with(&project_path)
                    && !by_hand.contains(repository)
            });
        if !stale.is_empty() {
            self.forget(record, &stale)?;
        }
        if !project_path.exists() || repositories.iter().any(|(_, worktree)| !worktree.exists()) {
            self.lay_out(
                &path(&record["root"])?,
                &project_root,
                &project_path,
                &repositories,
            )?;
        }
        repositories.sort_by_key(|(_, worktree)| worktree.components().count());
        if record["projectIsWorktree"] == true {
            self.task_checkout(&project_root, &project_path)?;
        } else if !project_path.exists() {
            let recorded: Vec<PathBuf> =
                repositories.iter().map(|(root, _)| root.clone()).collect();
            let tx = self.db.unchecked_transaction()?;
            let project = record["projectId"].as_str().ok_or("Invalid task folder")?;
            relink_project(&tx, project, &project_root, &project_path, &recorded)?;
        }
        for (repository, worktree) in &repositories {
            self.task_checkout(repository, worktree)?;
        }
        Ok(())
    }

    /// A project that lays its own folder out rebuilds it; whatever is still missing after that
    /// comes back as a plain checkout, so neither a refusal nor a failure stops the restore.
    fn lay_out(
        &self,
        root: &Path,
        project_root: &Path,
        project_path: &Path,
        repositories: &[(PathBuf, PathBuf)],
    ) -> Result<()> {
        let fenced = super::setup_script::link_fenced(self.db, self.thread)?;
        let asked = || match fenced {
            true => Asked::RequestNotPermitted,
            false => Asked::Permitted,
        };
        let cleared = match run::clear(self.db, &self.project, project_root, "create", asked()) {
            None => return Ok(()),
            Some(Err(refusal)) => {
                eprintln!(
                    "Restoring plain checkouts in place of the project's worktree layout at {}: {refusal}",
                    root.display()
                );
                return Ok(());
            }
            Some(Ok(cleared)) => cleared,
        };
        fs::create_dir_all(root)?;
        let selected: Vec<PathBuf> = repositories.iter().map(|(root, _)| root.clone()).collect();
        let folder = run::Folder {
            root,
            project_path,
            branch: &self.branch,
            base_branch: "",
            repositories: &selected,
        };
        if let Err(error) = run::run(self.db, cleared, &folder, asked, self.authorized) {
            eprintln!("{error}");
        }
        Ok(())
    }

    /// Drops checkouts that are no longer this task folder's from its record.
    fn forget(&self, record: &Value, stale: &[(PathBuf, PathBuf)]) -> Result<()> {
        let kept: Vec<&Value> = record["repositories"]
            .as_array()
            .ok_or("Invalid task folder")?
            .iter()
            .filter(|entry| {
                !stale.iter().any(|(_, worktree)| {
                    entry["worktreePath"].as_str().map(Path::new) == Some(worktree)
                })
            })
            .collect();
        self.db.execute(
            "UPDATE task_folders SET repositories_json=?2 WHERE root=?1",
            rusqlite::params![record["root"].as_str(), json!(kept).to_string()],
        )?;
        Ok(())
    }

    fn tracked_by_hand(&self, record: &Value) -> Result<Vec<PathBuf>> {
        let folders: String = self.db.query_row(
            "SELECT coalesce(tracked_folders_json,'[]') FROM projection_projects
             WHERE project_id=?1",
            [record["projectId"].as_str()],
            |row| row.get(0),
        )?;
        Ok(serde_json::from_str::<Vec<Value>>(&folders)?
            .iter()
            .filter(|folder| folder["discovered"] != true)
            .filter_map(|folder| folder["path"].as_str())
            .filter_map(|path| std::path::absolute(path).ok())
            .collect())
    }

    fn task_checkout(&self, repository: &Path, worktree: &Path) -> Result<()> {
        if !worktree.join(".git").exists() {
            return self.add(repository, worktree);
        }
        // Another checkout in its place is not the thread's: resuming there would work on it.
        let common = |cwd: &Path| {
            let folder = git_project_value(cwd, &["rev-parse", "--git-common-dir"]).ok()?;
            fs::canonicalize(cwd.join(folder)).ok()
        };
        let linked = worktree.join(".git").is_file()
            && common(worktree).is_some_and(|ours| Some(ours) == common(repository));
        if !linked {
            return Err(format!(
                "Another repository is in the place of {}.",
                worktree.display()
            )
            .into());
        }
        self.finish_submodules(worktree)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::process::Command;

    fn git(cwd: &Path, args: &[&str]) {
        let output = Command::new("git")
            .current_dir(cwd)
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {:?}", output.stderr);
    }

    pub(crate) struct Fixture {
        _temp: tempfile::TempDir,
        pub(crate) dir: PathBuf,
        repo: PathBuf,
        pub(crate) tree: PathBuf,
        db: Connection,
    }

    /// Thread `t` of project `p`, bound to a worktree on `task` that cleanup has removed.
    pub(crate) fn fixture(script: Option<&str>) -> Fixture {
        let temp = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(temp.path()).unwrap();
        let home = PathBuf::from(home.to_str().unwrap().trim_start_matches(r"\\?\"));
        let (dir, repo) = (home.join("userdata"), home.join("repo"));
        let tree = home.join("worktrees").join("repo").join("task");
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(tree.parent().unwrap()).unwrap();
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "base"]);
        let path = tree.to_str().unwrap();
        git(&repo, &["worktree", "add", "-q", "-b", "task", path]);
        git(&repo, &["worktree", "remove", path]);
        let db = Connection::open(dir.join("statev2.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE orchestration_v2_projection_threads(thread_id,project_id,payload_json);
             CREATE TABLE projection_projects(project_id,workspace_root,scripts_json,tracked_folders_json);
             CREATE TABLE task_folders(root,real_root,project_id,project_root,anchor,project_path,
                 project_is_worktree,repositories_json);",
        )
        .unwrap();
        let scripts = script.map_or_else(
            || json!([]),
            |command| {
                json!([{"id":"setup","name":"Setup","command":command,"icon":"play",
                    "runOnWorktreeCreate":true,"async":false}])
            },
        );
        db.execute(
            "INSERT INTO projection_projects VALUES('p',?1,?2,'[]')",
            params![repo.to_str(), scripts.to_string()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO orchestration_v2_projection_threads VALUES('t','p',?1)",
            [json!({"worktreePath":tree,"branch":"task"}).to_string()],
        )
        .unwrap();
        Fixture {
            _temp: temp,
            dir,
            repo,
            tree,
            db,
        }
    }

    impl Fixture {
        fn restore(&self) -> Result<()> {
            restore(&self.db, &self.dir, "t", "r", &|| true)
        }
    }

    #[test]
    fn a_removed_worktree_comes_back_on_its_branch() {
        let f = fixture(None);
        fs::create_dir_all(f.tree.join("node_modules")).unwrap();
        f.restore().unwrap();
        assert!(f.tree.join(".git").is_file());
        let head = git_project_value(&f.tree, &["symbolic-ref", "--short", "HEAD"]).unwrap();
        assert_eq!(head, "task");
    }

    #[test]
    fn a_send_waits_for_cleanup_to_finish_before_restoring() {
        let f = fixture(None);
        let dir = f.dir.with_file_name("send");
        fs::create_dir_all(&dir).unwrap();
        crate::migrations::startup::standalone(&dir.join("statev2.sqlite"), |_| Ok(())).unwrap();
        let _workers = super::super::worker::prepare(&dir, None).unwrap();
        let mut db = super::super::open(&dir).unwrap();
        let at = super::super::now();
        let tx = db.transaction().unwrap();
        tx.execute("INSERT INTO projection_projects(project_id,title,workspace_root,scripts_json,created_at,updated_at,tracked_folders_json)
            VALUES('p','Project',?1,'[]',?2,?2,'[]')", params![f.repo.to_str(), at]).unwrap();
        let selection = json!({"instanceId":"codex","model":"gpt-5","options":[]});
        projection::create_thread(
            &tx,
            "t",
            "p",
            "Thread",
            &selection,
            "codex",
            "approval-required",
            "default",
            "web",
            None,
            None,
            None,
            None,
            &at,
        )
        .unwrap();
        tx.execute(
            "UPDATE orchestration_v2_projection_threads
             SET payload_json=json_set(payload_json,'$.worktreePath',?1,'$.branch','task')",
            [f.tree.to_str()],
        )
        .unwrap();
        tx.commit().unwrap();
        // Cleanup holds the lease and has not removed the folder yet.
        git(
            &f.repo,
            &["worktree", "add", "-q", f.tree.to_str().unwrap(), "task"],
        );
        let lease = crate::workspace_lease::acquire(&f.tree);
        let (done, wait) = std::sync::mpsc::channel();
        let sending = std::thread::spawn(move || {
            let args = json!({"threadId":"t","message":"go"});
            let scopes = ["orchestration:operate".into()];
            let sent = super::super::restore_for_send(
                &mut db,
                &dir,
                "t3_thread_send",
                &args,
                &scopes,
                "full-access",
                false,
                None,
                &|| true,
            );
            done.send(sent.map_err(|error| error.to_string())).unwrap();
        });
        assert!(
            wait.recv_timeout(std::time::Duration::from_millis(500))
                .is_err()
        );
        git(&f.repo, &["worktree", "remove", f.tree.to_str().unwrap()]);
        drop(lease);
        wait.recv_timeout(std::time::Duration::from_secs(30))
            .unwrap()
            .unwrap();
        sending.join().unwrap();
        assert!(f.tree.join(".git").is_file());
    }

    #[test]
    fn a_lost_branch_starts_again_from_the_project() {
        let f = fixture(None);
        git(&f.repo, &["branch", "-q", "-D", "task"]);
        f.restore().unwrap();
        let base = git_project_value(&f.tree, &["config", "branch.task.t3-project-base"]).unwrap();
        assert_eq!(base, revision(&f.repo, "HEAD").unwrap());
    }

    #[test]
    fn a_failed_setup_script_fails_the_turn_and_runs_again() {
        let f = fixture(Some("exit 3"));
        let failure = f.restore().unwrap_err().to_string();
        assert!(failure.contains("Setup script exited with 3"), "{failure}");
        assert!(f.restore().is_err());
        f.db.execute("UPDATE projection_projects SET scripts_json='[]'", [])
            .unwrap();
        f.restore().unwrap();
    }

    #[test]
    fn a_stopped_run_leaves_its_setup_owed() {
        let f = fixture(Some("exit 0"));
        f.db.execute_batch(
            "CREATE TABLE orchestration_v2_projection_runs(run_id,status);
             INSERT INTO orchestration_v2_projection_runs VALUES('r','interrupted');",
        )
        .unwrap();
        let error = f.restore().unwrap_err().to_string();
        assert!(error.contains("Could not recreate"), "{error}");
        f.db.execute_batch("UPDATE orchestration_v2_projection_runs SET status='running';")
            .unwrap();
        f.restore().unwrap();
    }

    #[test]
    fn a_folder_with_files_or_outside_the_managed_folder_is_left_alone() {
        let f = fixture(None);
        fs::create_dir_all(&f.tree).unwrap();
        fs::write(f.tree.join("mine"), "x").unwrap();
        f.restore().unwrap();
        assert!(!f.tree.join(".git").exists() && f.tree.join("mine").is_file());
        let outside = f.repo.with_file_name("outside");
        f.db.execute(
            "UPDATE orchestration_v2_projection_threads SET payload_json=?1",
            [json!({"worktreePath":outside,"branch":"task"}).to_string()],
        )
        .unwrap();
        f.restore().unwrap();
        assert!(!outside.exists());
    }

    #[test]
    fn a_task_folder_gets_its_missing_checkouts_back() {
        let f = fixture(None);
        let root = f.tree.to_str().unwrap();
        let repositories = json!([{"repositoryPath":f.repo,"worktreePath":f.tree}]);
        f.db.execute(
            "INSERT INTO task_folders VALUES(?1,?1,'p',?2,?2,?1,0,?3)",
            params![root, f.repo.to_str(), repositories.to_string()],
        )
        .unwrap();
        f.restore().unwrap();
        assert!(f.tree.join(".git").is_file());
    }

    #[test]
    fn a_clone_in_a_checkouts_place_is_refused_unless_the_project_ignores_it() {
        let f = fixture(None);
        let dependency = f.repo.join("dependency");
        let checkout = f.tree.join("dependency");
        fs::create_dir_all(&dependency).unwrap();
        fs::create_dir_all(&checkout).unwrap();
        git(&checkout, &["init", "-q"]);
        let root = f.tree.to_str().unwrap();
        let repositories = json!([{"repositoryPath":dependency,"worktreePath":checkout}]);
        f.db.execute(
            "INSERT INTO task_folders VALUES(?1,?1,'p',?2,?2,?1,0,?3)",
            params![root, f.repo.to_str(), repositories.to_string()],
        )
        .unwrap();
        let refused = f.restore().unwrap_err().to_string();
        assert!(refused.contains("Another repository"), "{refused}");
        fs::write(
            f.repo.join("t3.json"),
            r#"{"ignoreRepositories":["dependency"]}"#,
        )
        .unwrap();
        f.restore().unwrap();
        let record: String =
            f.db.query_row("SELECT repositories_json FROM task_folders", [], |r| r.get(0))
                .unwrap();
        assert_eq!(record, "[]");
    }

    #[test]
    fn a_pruned_scratch_folder_comes_back_empty() {
        let f = fixture(None);
        let root = f.dir.parent().unwrap().join("scratch");
        let folder = root.join("t");
        f.db.execute(
            "UPDATE projection_projects SET workspace_root=?1",
            [root.to_str()],
        )
        .unwrap();
        f.db.execute(
            "UPDATE orchestration_v2_projection_threads SET payload_json=?1",
            [json!({"worktreePath":folder}).to_string()],
        )
        .unwrap();
        f.restore().unwrap();
        assert!(folder.is_dir());
    }
}
