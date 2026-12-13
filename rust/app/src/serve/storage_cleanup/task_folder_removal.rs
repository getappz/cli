//! Node's removal of one task folder as cleanup asks for it: never forced, branches kept.
//! Nothing calls this yet.

use super::{
    worktree_checks::{key, real, resolve_path, run, same_path},
    worktree_removal::remove_linked_worktree,
};
use crate::serve::layout_commands::{
    Asked,
    run::{Folder, clear, run as run_command},
};
use rusqlite::Connection;
use serde_json::Value;
use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Whether one checkout may go; `force` is for submodules the caller already checked.
#[derive(Clone)]
pub(super) struct Verdict {
    pub(super) keep: Option<String>,
    pub(super) force: bool,
}

#[derive(Debug, Default)]
pub(super) struct Removal {
    pub(super) removed: Vec<PathBuf>,
    pub(super) kept: Vec<(PathBuf, String)>,
}

fn path(value: &Value) -> Result<PathBuf> {
    value
        .as_str()
        .filter(|path| Path::new(path).is_absolute())
        .map(PathBuf::from)
        .ok_or_else(|| "task folder record has no usable path".into())
}

struct Checkout {
    worktree: PathBuf,
    repository: PathBuf,
}

fn exists(path: &Path) -> bool {
    path.try_exists().unwrap_or(false)
}

fn within(target: &Path, root: &Path) -> bool {
    key(target).starts_with(key(root))
}

/// Node refuses a checkout whose path the recorded repository no longer registers, such as one
/// another clone added again.
fn registered_by(worktree: &Path, repository: &Path) -> bool {
    let common = |cwd: &Path| {
        let folder = run(cwd, &["rev-parse", "--git-common-dir"]).ok()?;
        real(&resolve_path(cwd, folder.trim_end_matches(['\r', '\n']))).ok()
    };
    common(worktree)
        .zip(common(repository))
        .is_some_and(|(ours, recorded)| same_path(&ours, &recorded))
}

struct Verdicts<F> {
    inspect: F,
    known: HashMap<PathBuf, Verdict>,
}

impl<F: FnMut(&Path, &Path) -> Verdict> Verdicts<F> {
    fn get(&mut self, checkout: &Checkout) -> Verdict {
        let inspect = &mut self.inspect;
        self.known
            .entry(checkout.worktree.clone())
            .or_insert_with(|| {
                if registered_by(&checkout.worktree, &checkout.repository) {
                    return inspect(&checkout.worktree, &checkout.repository);
                }
                // Nothing is inspected, as inspecting cleans ignored files.
                let shown = checkout.worktree.display();
                Verdict {
                    keep: Some(format!(
                        "git worktree remove: fatal: '{shown}' is not a working tree"
                    )),
                    force: false,
                }
            })
            .clone()
    }

    fn all_go(&mut self, checkouts: &[Checkout]) -> bool {
        checkouts
            .iter()
            .all(|checkout| !exists(&checkout.worktree) || self.get(checkout).keep.is_none())
    }
}

impl Removal {
    /// True when the checkout is gone.
    fn checkout<F: FnMut(&Path, &Path) -> Verdict>(
        &mut self,
        checkout: &Checkout,
        verdicts: &mut Verdicts<F>,
    ) -> bool {
        let Checkout {
            worktree,
            repository,
        } = checkout;
        match worktree.try_exists() {
            Ok(false) => {
                let _ = run(repository, &["worktree", "prune"]);
                return true;
            }
            Ok(true) => {}
            Err(error) => {
                self.kept.push((worktree.clone(), error.to_string()));
                return false;
            }
        }
        let Verdict { keep, force } = verdicts.get(checkout);
        let kept = keep.or_else(|| {
            remove_linked_worktree(worktree, force)
                .err()
                .map(|error| error.to_string())
        });
        match kept {
            Some(reason) => {
                self.kept.push((worktree.clone(), reason));
                false
            }
            None => {
                self.removed.push(worktree.clone());
                true
            }
        }
    }

    fn holds_kept(&self, folder: &Path) -> bool {
        self.kept.iter().any(|(path, _)| within(path, folder))
    }
}

fn is_link(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink())
}

fn repository(path: &Path) -> bool {
    path.join(".git").try_exists().unwrap_or(true)
}

/// Unlinks links and removes the folders that leaves empty; files and checkouts stay.
fn remove_links(target: &Path) -> io::Result<bool> {
    if is_link(target) {
        // A link to a folder, or a junction, is removed as a folder.
        fs::remove_file(target).or_else(|_| fs::remove_dir(target))?;
        return Ok(true);
    }
    if !target.try_exists()? {
        return Ok(true);
    }
    if !target.is_dir() || repository(target) {
        return Ok(false);
    }
    let mut empty = true;
    for entry in fs::read_dir(target)? {
        empty &= remove_links(&entry?.path())?;
    }
    Ok(empty && fs::remove_dir(target).is_ok())
}

/// Whether `remove_links` would leave nothing.
fn holds_only_links(target: &Path) -> io::Result<bool> {
    if is_link(target) || !target.try_exists()? {
        return Ok(true);
    }
    if !target.is_dir() || repository(target) {
        return Ok(false);
    }
    for entry in fs::read_dir(target)? {
        if !holds_only_links(&entry?.path())? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `record` is the folder as `project_cli::folders::task_folder` reads it. `forget` shrinks the
/// stored record to what stays and drops it once nothing does.
pub(super) fn remove(
    db: &Connection,
    record: &Value,
    forget: bool,
    asked: Asked,
    inspect: impl FnMut(&Path, &Path) -> Verdict,
) -> Result<Removal> {
    let root_text = record["root"].as_str().ok_or("task folder has no root")?;
    let root = path(&record["root"])?;
    let project = record["projectId"]
        .as_str()
        .ok_or("task folder has no project")?;
    let project_root = path(&record["projectRoot"])?;
    let project_path = path(&record["projectPath"])?;
    let is_worktree = record["projectIsWorktree"] == true;
    // An unreadable entry would be a checkout removed unseen, so the whole removal stops.
    let entries = record["repositories"]
        .as_array()
        .ok_or("task folder has no repositories")?;
    let mut repositories = entries
        .iter()
        .map(|entry| {
            let checkout = Checkout {
                worktree: path(&entry["worktreePath"])?,
                repository: path(&entry["repositoryPath"])?,
            };
            Ok((checkout, entry))
        })
        .collect::<Result<Vec<_>>>()?;

    let mut verdicts = Verdicts {
        inspect,
        known: HashMap::new(),
    };
    let mut checkouts: Vec<Checkout> = repositories
        .iter()
        .map(|(checkout, _)| Checkout {
            worktree: checkout.worktree.clone(),
            repository: checkout.repository.clone(),
        })
        .collect();
    let paths: Vec<PathBuf> = checkouts
        .iter()
        .map(|checkout| checkout.repository.clone())
        .collect();
    if is_worktree {
        checkouts.push(Checkout {
            worktree: project_path.clone(),
            repository: project_root.clone(),
        });
    }
    // The project's own teardown goes first, and only when every checkout may go: the command
    // cannot be told which ones to keep.
    match clear(db, project, &project_root, "remove", asked) {
        Some(Err(refusal)) => eprintln!(
            "The project's worktree layout remove command was left out for {root_text}, {refusal}"
        ),
        Some(Ok(cleared)) if verdicts.all_go(&checkouts) => {
            let folder = Folder {
                root: &root,
                project_path: &project_path,
                branch: "",
                base_branch: "",
                repositories: &paths,
            };
            // The wait for a turn can be long, so every checkout is looked at again in it.
            let still_wanted = || {
                verdicts.known.clear();
                verdicts.all_go(&checkouts)
            };
            if let Err(error) = run_command(db, cleared, &folder, || asked, still_wanted) {
                eprintln!("{error}");
            }
            // What the command left is looked at again before it is removed.
            verdicts.known.clear();
        }
        _ => {}
    }

    let mut removal = Removal::default();
    // Children first: a worktree nested in another must go before the one that holds it.
    repositories
        .sort_by_key(|(checkout, _)| std::cmp::Reverse(checkout.worktree.components().count()));
    let mut remaining: Vec<&Value> = entries.iter().collect();
    for (checkout, entry) in &repositories {
        if removal.holds_kept(&checkout.worktree) {
            removal.kept.push((
                checkout.worktree.clone(),
                "holds a repository that was kept".into(),
            ));
            continue;
        }
        if !removal.checkout(checkout, &mut verdicts) {
            continue;
        }
        remaining.retain(|other| other["worktreePath"] != entry["worktreePath"]);
        // After each one, so a crash leaves a record that matches the disk.
        if forget {
            db.execute(
                "UPDATE task_folders SET repositories_json=?2 WHERE root=?1",
                (root_text, serde_json::to_string(&remaining)?),
            )?;
        }
    }
    let holds_kept = removal.holds_kept(&project_path);
    if is_worktree {
        if !holds_kept {
            let checkout = Checkout {
                worktree: project_path.clone(),
                repository: project_root,
            };
            removal.checkout(&checkout, &mut verdicts);
        } else if exists(&project_path) {
            removal.kept.push((
                project_path.clone(),
                "holds a repository that was kept".into(),
            ));
        }
    } else if !holds_kept {
        // A folder that stays keeps its links: restoring relinks only a folder that is gone.
        let gone = holds_only_links(&project_path).unwrap_or(false)
            && remove_links(&project_path).unwrap_or(false);
        if gone {
            removal.removed.push(project_path.clone());
        } else {
            removal.kept.push((
                project_path.clone(),
                "has files that exist only in this folder".into(),
            ));
        }
    }
    if removal.kept.is_empty() {
        if !remove_links(&root).unwrap_or(false) {
            removal
                .kept
                .push((root, "has files that exist only in this folder".into()));
        } else if forget {
            db.execute("DELETE FROM task_folders WHERE root=?1", [root_text])?;
        }
    }
    Ok(removal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::serve::layout_commands::approve;
    use serde_json::json;
    use std::process::Command;

    fn git(cwd: &Path, args: &[&str]) {
        let status = Command::new("git")
            .current_dir(cwd)
            .args(["-c", "user.email=t@t", "-c", "user.name=t"])
            .args(args)
            .output()
            .unwrap()
            .status;
        assert!(status.success(), "{args:?}");
    }

    struct Fixture {
        _temp: tempfile::TempDir,
        db: Connection,
        record: Value,
        source: PathBuf,
        root: PathBuf,
        tree: PathBuf,
    }

    /// A project folder of links beside one repository worktree, as Node lays a task folder out.
    fn fixture(remove_command: Option<&str>) -> Fixture {
        let temp = tempfile::tempdir().unwrap();
        let base = super::super::worktree_checks::real(temp.path()).unwrap();
        let project = base.join("project");
        let source = project.join("app");
        fs::create_dir_all(&source).unwrap();
        fs::write(project.join("notes"), "n").unwrap();
        if let Some(remove) = remove_command {
            let layout = json!({"worktreeLayout": {"create": "exit 0", "remove": remove}});
            fs::write(project.join("t3.json"), layout.to_string()).unwrap();
        }
        git(&source, &["init", "-q", "-b", "main"]);
        git(&source, &["commit", "-q", "--allow-empty", "-m", "a"]);
        let root = base.join("task");
        fs::create_dir(&root).unwrap();
        let tree = root.join("app");
        git(&source, &["worktree", "add", "-q", tree.to_str().unwrap()]);
        #[cfg(unix)]
        std::os::unix::fs::symlink(project.join("notes"), root.join("notes")).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(project.join("notes"), root.join("notes")).unwrap();
        let db = Connection::open(base.join("statev2.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE projection_projects(project_id TEXT PRIMARY KEY, workspace_root TEXT NOT NULL, deleted_at TEXT);
             CREATE TABLE layout_command_approvals(project_id TEXT NOT NULL, kind TEXT NOT NULL, command_hash TEXT NOT NULL,
               approved_at TEXT NOT NULL, PRIMARY KEY(project_id, kind));
             CREATE TABLE task_folders(root TEXT PRIMARY KEY, repositories_json TEXT NOT NULL);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO projection_projects(project_id,workspace_root) VALUES('p1',?1)",
            [project.to_str().unwrap()],
        )
        .unwrap();
        if let Some(remove) = remove_command {
            let approval =
                json!({"projectId":"p1","approvals":[{"kind":"remove","command":remove}]});
            approve(&base, &approval).unwrap();
        }
        let repositories = json!([{"worktreePath": tree, "repositoryPath": source}]);
        db.execute(
            "INSERT INTO task_folders VALUES(?1, ?2)",
            (root.to_str().unwrap(), repositories.to_string()),
        )
        .unwrap();
        let record = json!({
            "root": root, "projectId": "p1", "projectRoot": project, "projectPath": root,
            "projectIsWorktree": false, "repositories": repositories,
        });
        Fixture {
            _temp: temp,
            db,
            record,
            source,
            root,
            tree,
        }
    }

    fn records(db: &Connection) -> i64 {
        db.query_row("SELECT count(*) FROM task_folders", [], |row| row.get(0))
            .unwrap()
    }

    fn verdict(keep: Option<&str>) -> impl FnMut(&Path, &Path) -> Verdict {
        let keep = keep.map(str::to_owned);
        move |_, _| Verdict {
            keep: keep.clone(),
            force: false,
        }
    }

    // Making the fixture's links needs Developer Mode or elevation on Windows, as Node's do.
    #[test]
    fn a_checkout_another_repository_added_again_stays() {
        let f = fixture(None);
        let tree = f.tree.to_str().unwrap();
        let other = f.source.with_file_name("other");
        let clone = other.to_str().unwrap();
        git(&f.source, &["worktree", "remove", tree]);
        git(&f.source, &["clone", "-q", ".", clone]);
        git(&other, &["worktree", "add", "-q", "-b", "again", tree]);
        let mut inspected = false;
        let removal = remove(&f.db, &f.record, false, Asked::Permitted, |_, _| {
            inspected = true;
            Verdict {
                keep: None,
                force: false,
            }
        })
        .unwrap();
        assert!(f.tree.join(".git").is_file(), "{removal:?}");
        // The verdict cleans ignored files, so it must not run either.
        assert!(!inspected);
    }

    #[test]
    fn a_kept_checkout_leaves_the_folder_and_its_links() {
        let marker = if cfg!(windows) {
            "echo x>ran"
        } else {
            "echo x > ran"
        };
        let state = fixture(Some(marker));
        let removal = remove(
            &state.db,
            &state.record,
            true,
            Asked::Permitted,
            verdict(Some("has uncommitted changes")),
        )
        .unwrap();
        assert!(removal.removed.is_empty());
        assert_eq!(removal.kept[0].1, "has uncommitted changes");
        assert!(state.tree.exists() && state.root.join("notes").exists());
        // A kept checkout leaves the project's command unrun.
        assert!(!state.source.parent().unwrap().join("ran").exists());
        assert_eq!(records(&state.db), 1);
    }

    #[test]
    fn the_approved_command_runs_then_the_checkouts_and_links_go() {
        let marker = if cfg!(windows) {
            "echo x>ran"
        } else {
            "echo x > ran"
        };
        let state = fixture(Some(marker));
        let removal = remove(
            &state.db,
            &state.record,
            true,
            Asked::Permitted,
            verdict(None),
        )
        .unwrap();
        assert!(removal.kept.is_empty(), "{:?}", removal.kept);
        assert!(!state.root.exists());
        let project = state.source.parent().unwrap();
        assert!(project.join("ran").exists());
        assert!(project.join("notes").exists() && state.source.exists());
        assert_eq!(records(&state.db), 0);
    }

    #[test]
    fn a_file_written_beside_the_links_keeps_the_folder() {
        let state = fixture(None);
        fs::write(state.root.join("mine"), "x").unwrap();
        let removal = remove(
            &state.db,
            &state.record,
            true,
            Asked::Permitted,
            verdict(None),
        )
        .unwrap();
        assert_eq!(removal.removed, std::slice::from_ref(&state.tree));
        assert_eq!(
            removal.kept[0].1,
            "has files that exist only in this folder"
        );
        assert!(state.root.join("mine").exists() && state.root.join("notes").exists());
        assert_eq!(records(&state.db), 1);
    }
}
