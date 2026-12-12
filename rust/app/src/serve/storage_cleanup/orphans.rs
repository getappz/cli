//! Node's orphan report: managed folders that no thread or project uses. It only reads; nothing
//! here removes a folder, and nothing calls it yet. Sizes are not measured.

use super::worktree_checks::{inside, key, linked, output, real, resolve_path};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

// Worktree creation can precede its thread row, including review-guide checkouts.
const GRACE: Duration = Duration::from_secs(60 * 60);

const UNUSED: &str = "No thread uses this worktree";
const UNUSED_SCRATCH: &str = "No thread uses this folder";
const NOT_GIT: &str = "No thread uses this folder, and it isn't a git worktree";

struct Scan {
    referenced: HashSet<PathBuf>,
    /// Folders inside a root that hold a referenced one.
    ancestors: HashSet<PathBuf>,
    projects: Vec<PathBuf>,
    now: SystemTime,
    found: BTreeMap<PathBuf, (PathBuf, &'static str)>,
    registered: Option<Vec<PathBuf>>,
}

fn real_or_resolved(path: &Path) -> (PathBuf, PathBuf) {
    let resolved = resolve_path(path, "");
    let real = real(&resolved).unwrap_or_else(|_| resolved.clone());
    (resolved, real)
}

fn is_linked(path: &Path) -> bool {
    linked(path).unwrap_or(false)
}

/// Whether `path` is a real folder, reached through no link.
fn plain_folder(path: &Path) -> bool {
    real(path).is_ok_and(|real| key(&real) == key(path)) && path.is_dir()
}

impl Scan {
    fn in_project(&self, target: &Path, root: &Path) -> bool {
        self.projects.iter().any(|project| {
            !inside(project, root) && (key(project) == key(target) || inside(project, target))
        })
    }

    /// The plain folders in `parent`. The scratch root is itself a project, so it passes no
    /// `root` and skips the project check.
    fn folders(&self, parent: &Path, root: Option<&Path>) -> Vec<PathBuf> {
        let skipped = |target: &Path| root.is_some_and(|root| self.in_project(target, root));
        if skipped(parent) {
            return Vec::new();
        }
        let Ok(entries) = fs::read_dir(parent) else {
            return Vec::new();
        };
        entries
            .filter_map(|entry| Some(parent.join(entry.ok()?.file_name())))
            .filter(|target| !skipped(target) && plain_folder(target))
            .collect()
    }

    fn report(&mut self, path: &Path, scratch: bool) {
        let at = key(path);
        if self.referenced.contains(&at)
            || self.ancestors.contains(&at)
            || self
                .projects
                .iter()
                .any(|project| key(project) == at || inside(path, project))
        {
            return;
        }
        let Ok(metadata) = fs::metadata(path) else {
            return;
        };
        if metadata
            .modified()
            .is_ok_and(|at| self.now.duration_since(at).is_ok_and(|age| age < GRACE))
        {
            return;
        }
        let reason = if is_linked(path) {
            UNUSED
        } else if scratch {
            UNUSED_SCRATCH
        } else {
            NOT_GIT
        };
        self.found.insert(at, (path.to_owned(), reason));
    }

    /// Linked worktrees can sit deeper inside a plain folder, like `<repository>/replay/<n>`. The
    /// projects' Git is asked for them rather than walking what may be a large non-git tree.
    fn nested(&mut self, folder: &Path, root: &Path) -> Vec<PathBuf> {
        if folder.join(".git").try_exists().unwrap_or(true) {
            return Vec::new();
        }
        if self.registered.is_none() {
            self.registered = Some(registered(&self.projects));
        }
        self.registered
            .iter()
            .flatten()
            .filter(|tree| inside(folder, tree) && !self.in_project(tree, root))
            // Locked registrations outlive their folder, whose path may hold something else.
            .filter(|tree| real(tree).is_ok_and(|real| key(&real) == key(tree)) && is_linked(tree))
            .cloned()
            .collect()
    }
}

fn registered(projects: &[PathBuf]) -> Vec<PathBuf> {
    let mut asked = HashSet::new();
    let mut trees = Vec::new();
    for project in projects {
        // A project outside Git cannot list worktrees.
        let Some(root) = project.ancestors().find(|at| at.join(".git").exists()) else {
            continue;
        };
        if !asked.insert(key(root)) {
            continue;
        }
        let args = ["worktree", "list", "--porcelain", "-z"];
        let Ok(listed) = output(project, &args, None) else {
            continue;
        };
        if !listed.status.success() {
            continue;
        }
        let listed = String::from_utf8_lossy(&listed.stdout);
        for record in listed.split("\0\0") {
            let fields = || record.split('\0');
            // A `prunable` record's folder is gone; another checkout may now sit there.
            if fields().any(|field| field.starts_with("prunable")) {
                continue;
            }
            if let Some(tree) = fields().find_map(|field| field.strip_prefix("worktree ")) {
                trees.push(resolve_path(project, tree));
            }
        }
    }
    trees
}

/// `roots` are the managed worktree folders. `referenced` is every worktree path any thread
/// stores, and `projects` every project folder, deleted ones included.
pub(super) fn report(
    roots: &[PathBuf],
    scratch: Option<&Path>,
    referenced: &[PathBuf],
    projects: &[PathBuf],
    now: SystemTime,
) -> Vec<(PathBuf, &'static str)> {
    let referenced: HashSet<PathBuf> = referenced
        .iter()
        .flat_map(|path| {
            let (resolved, real) = real_or_resolved(path);
            [key(&resolved), key(&real)]
        })
        .collect();
    let mut ancestors = HashSet::new();
    for path in &referenced {
        let mut at = path.as_path();
        while roots.iter().any(|root| inside(root, at)) {
            let Some(parent) = at.parent() else { break };
            at = parent;
            ancestors.insert(key(at));
        }
    }
    let projects = projects
        .iter()
        .filter(|path| resolve_path(path, "").try_exists().unwrap_or(true))
        .flat_map(|path| {
            let (resolved, real) = real_or_resolved(path);
            [resolved, real]
        })
        .collect();
    let mut scan = Scan {
        referenced,
        ancestors,
        projects,
        now,
        found: BTreeMap::new(),
        registered: None,
    };
    for root in roots {
        // Worktrees are `<root>/<repository>/<branch>` or `<root>/<name>`.
        for folder in scan.folders(root, Some(root)) {
            if scan.referenced.contains(&key(&folder)) {
                continue;
            }
            match folder.join(".git").try_exists() {
                Ok(true) => {
                    if is_linked(&folder) {
                        scan.report(&folder, false);
                    }
                    continue;
                }
                Ok(false) => {}
                Err(_) => continue,
            }
            for tree in scan.folders(&folder, Some(root)) {
                let nested = scan.nested(&tree, root);
                if nested.is_empty() {
                    scan.report(&tree, false);
                }
                for tree in nested {
                    scan.report(&tree, false);
                }
            }
        }
    }
    if let Some(scratch) = scratch {
        for folder in scan.folders(scratch, None) {
            scan.report(&folder, true);
        }
    }
    scan.found.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(cwd: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=",
            ])
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    #[test]
    fn only_old_unused_folders_are_reported() {
        let temp = tempfile::tempdir().unwrap();
        let home = real(temp.path()).unwrap();
        let (project, root, scratch) = (
            home.join("project"),
            home.join("worktrees"),
            home.join("scratch"),
        );
        for folder in [&project, &root.join("repo/plain"), &root.join("repo/kept")] {
            fs::create_dir_all(folder).unwrap();
        }
        fs::create_dir_all(scratch.join("note")).unwrap();
        git(&project, &["init", "-q", "-b", "main"]);
        git(&project, &["commit", "-q", "--allow-empty", "-m", "base"]);
        let add = |name: &str| {
            let at = root.join(name);
            git(
                &project,
                &["worktree", "add", "-q", "--detach", at.to_str().unwrap()],
            );
        };
        add("repo/unused");
        add("repo/replay/1");
        let referenced = [root.join("repo/kept")];
        let projects = [project.clone(), scratch.clone()];
        let scan = |now| report(&[root.clone()], Some(&scratch), &referenced, &projects, now);
        assert_eq!(scan(SystemTime::now()), []);
        let mut found = scan(SystemTime::now() + 2 * GRACE);
        found.sort();
        assert_eq!(
            found,
            [
                (scratch.join("note"), UNUSED_SCRATCH),
                (root.join("repo/plain"), NOT_GIT),
                (root.join("repo/replay/1"), UNUSED),
                (root.join("repo/unused"), UNUSED),
            ]
        );
    }
}
