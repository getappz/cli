//! Node's Git rules for a worktree that age, settling and deletion leave in place: merged into
//! the default branch, or nothing committed beyond it. Nothing calls this yet.

use super::{
    worktree_checks::{output, run},
    worktree_rules::{Rules, pull_request_merged},
};
use crate::serve::git_vcs::git_cmd_timeout;
use serde_json::Value;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::Duration,
};

// A killed fetch strands a `tmp_pack_*`.
const FETCH_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const LS_REMOTE_TIMEOUT: Duration = Duration::from_secs(20);

type Result<T> = std::result::Result<T, String>;

/// What one sweep already asked each repository, so a broken one costs one fetch.
#[derive(Default)]
pub(super) struct Remotes {
    branches: HashMap<(PathBuf, String), Option<String>>,
    fetched: HashMap<(PathBuf, String), Result<()>>,
}

pub(super) struct Worktree<'a> {
    pub(super) project_root: &'a Path,
    pub(super) path: &'a Path,
    pub(super) head: &'a str,
    /// The thread's branch.
    pub(super) branch: &'a str,
    pub(super) unchanged_applies: bool,
    /// For a finished subagent: the branches of the subagent chain above it, nearest first.
    pub(super) parents: Option<&'a [String]>,
}

/// Why the worktree may go (`Ok`) or why it stays (`Err`).
pub(super) type Shipped = std::result::Result<&'static str, String>;

/// An error means Git or the pull request lookup could not answer, so nothing may be removed.
/// `pull_request` reads a branch's pull request, told the default branch.
pub(super) fn shipped(
    worktree: &Worktree,
    rules: &Rules,
    not_due: &str,
    remotes: &mut Remotes,
    mut pull_request: impl FnMut(&str, &str) -> Result<Value>,
) -> Result<Shipped> {
    let repository = worktree.project_root;
    let keep = |reason: &str| Ok(Err(reason.to_owned()));
    let names = run(repository, &["remote"])?;
    let remote = names
        .lines()
        .find(|name| *name == "origin")
        .or_else(|| names.lines().next());
    let (branch, default_ref) = match remote {
        None => {
            if !worktree.unchanged_applies {
                return keep(if rules.unchanged {
                    not_due
                } else {
                    "no remote is configured for merged-worktree cleanup"
                });
            }
            let head = output(repository, &["symbolic-ref", "--quiet", "HEAD"], None)?;
            let full = String::from_utf8(head.stdout).map_err(|error| error.to_string())?;
            let full = full.trim();
            let Some(branch) = full
                .strip_prefix("refs/heads/")
                .filter(|_| head.status.success())
            else {
                return keep("project branch is unavailable");
            };
            (branch.to_owned(), full.to_owned())
        }
        Some(remote) => {
            let key = (repository.to_owned(), remote.to_owned());
            let branch = match remotes.branches.get(&key) {
                Some(branch) => branch.clone(),
                None => {
                    let branch = default_branch(repository, remote)?;
                    remotes.branches.insert(key, branch.clone());
                    branch
                }
            };
            let Some(branch) = branch else {
                return keep("default branch is unavailable");
            };
            let default_ref = format!("refs/remotes/{remote}/{branch}");
            remotes
                .fetched
                .entry((repository.to_owned(), default_ref.clone()))
                .or_insert_with(|| fetch(repository, remote, &branch))
                .clone()?;
            (branch, default_ref)
        }
    };
    let revision = format!("{default_ref}^{{commit}}");
    let base = run(
        worktree.path,
        &["rev-parse", "--verify", "--end-of-options", &revision],
    )?;
    let ancestor = |of: &str| -> Result<bool> {
        let args = ["merge-base", "--is-ancestor", worktree.head, of];
        Ok(output(worktree.path, &args, None)?.status.success())
    };
    let integrated = ancestor(base.trim())?;
    if integrated && worktree.unchanged_applies {
        return Ok(Ok(if remote.is_none() {
            "no commits beyond the project branch"
        } else {
            "no commits beyond the default branch"
        }));
    }
    if remote.is_none() {
        return keep(if integrated {
            not_due
        } else {
            "has commits beyond the project branch"
        });
    }
    // A subagent's isolated branch ships through its parent's pull request or a direct merge,
    // never a pull request of its own.
    let parents = worktree.parents.filter(|_| rules.on_merge);
    if integrated && parents.is_some() {
        return Ok(Ok("work is on the default branch"));
    }
    if rules.on_merge {
        let found = pull_request(worktree.branch, &branch)?;
        if pull_request_merged(&found, worktree.branch, &branch, worktree.head, integrated) {
            return Ok(Ok("pull request was merged"));
        }
    }
    // Squash and rebase merges leave a subagent's commits off the default branch, so its work
    // counts as shipped when a parent's merged pull request head contains it.
    for parent in parents.unwrap_or_default() {
        if parent == worktree.branch {
            continue;
        }
        let found = pull_request(parent, &branch)?;
        let Some(head) = found["headSha"].as_str() else {
            continue;
        };
        if found["state"] == "merged"
            && found["baseRef"] == branch.as_str()
            && (40..=64).contains(&head.len())
            && head.bytes().all(|byte| byte.is_ascii_hexdigit())
            && ancestor(head)?
        {
            return Ok(Ok("parent's pull request was merged"));
        }
    }
    keep(not_due)
}

/// The remote's default branch. Without a local `HEAD` ref only the remote can say; a
/// conventional name may be a feature branch.
fn default_branch(repository: &Path, remote: &str) -> Result<Option<String>> {
    let prefix = format!("refs/remotes/{remote}/");
    // Unlike `symbolic-ref`, this fails when the remote deleted the branch HEAD points at.
    let local = output(
        repository,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--symbolic-full-name",
            &format!("{prefix}HEAD"),
        ],
        None,
    )?;
    let named = String::from_utf8_lossy(&local.stdout);
    if local.status.success()
        && let Some(name) = named.trim().strip_prefix(&prefix)
        && !name.is_empty()
        && name != "HEAD"
    {
        return Ok(Some(name.to_owned()));
    }
    let args = ["ls-remote", "--symref", "--", remote, "HEAD"];
    let Ok((0, listed, _)) = git_cmd_timeout(repository, &args, LS_REMOTE_TIMEOUT) else {
        return Ok(None);
    };
    Ok(listed.lines().find_map(|line| {
        line.strip_prefix("ref: refs/heads/")?
            .strip_suffix("\tHEAD")
            .map(str::to_owned)
    }))
}

fn fetch(repository: &Path, remote: &str, branch: &str) -> Result<()> {
    let refspec = format!("+refs/heads/{branch}:refs/remotes/{remote}/{branch}");
    let args = ["fetch", "--quiet", "--no-tags", "--", remote, &refspec];
    let (code, _, stderr) = git_cmd_timeout(repository, &args, FETCH_TIMEOUT)?;
    if code == 0 {
        return Ok(());
    }
    let detail = stderr.lines().next().unwrap_or("fetch failed");
    Err(format!("git fetch {remote}: {detail}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    fn git(cwd: &Path, args: &[&str]) -> String {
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
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    struct Fixture {
        temp: tempfile::TempDir,
        project: PathBuf,
        tree: PathBuf,
    }

    impl Fixture {
        fn new(remote: bool) -> Self {
            let temp = tempfile::tempdir().unwrap();
            let project = temp.path().join("project");
            fs::create_dir(&project).unwrap();
            git(&project, &["init", "-q", "-b", "main"]);
            git(&project, &["commit", "-q", "--allow-empty", "-m", "base"]);
            if remote {
                git(
                    temp.path(),
                    &["init", "-q", "--bare", "-b", "main", "up.git"],
                );
                let url = temp.path().join("up.git");
                git(
                    &project,
                    &["remote", "add", "origin", url.to_str().unwrap()],
                );
                git(&project, &["push", "-q", "origin", "main"]);
            }
            let tree = temp.path().join("tree");
            let at = tree.to_str().unwrap().to_owned();
            git(&project, &["worktree", "add", "-q", "-b", "feature", &at]);
            Self {
                temp,
                project,
                tree,
            }
        }

        fn commit(&self) {
            git(&self.tree, &["commit", "-q", "--allow-empty", "-m", "work"]);
        }

        fn head(&self) -> String {
            git(&self.tree, &["rev-parse", "HEAD"])
        }

        fn shipped(
            &self,
            (on_merge, unchanged): (bool, bool),
            parents: Option<&[String]>,
            pull_request: impl FnMut(&str, &str) -> Result<Value>,
        ) -> Result<Shipped> {
            let mut rules = super::super::worktree_rules::resolve(&Value::Null, None);
            rules.on_merge = on_merge;
            rules.unchanged = unchanged;
            let head = self.head();
            let worktree = Worktree {
                project_root: &self.project,
                path: &self.tree,
                head: &head,
                branch: "feature",
                unchanged_applies: unchanged,
                parents,
            };
            shipped(
                &worktree,
                &rules,
                "not due",
                &mut Remotes::default(),
                pull_request,
            )
        }
    }

    fn none(_: &str, _: &str) -> Result<Value> {
        Ok(Value::Null)
    }

    fn kept(reason: &str) -> Result<Shipped> {
        Ok(Err(reason.to_owned()))
    }

    #[test]
    fn without_a_remote_only_the_unchanged_rule_reads_the_project_branch() {
        let f = Fixture::new(false);
        assert_eq!(
            f.shipped((true, false), None, none),
            kept("no remote is configured for merged-worktree cleanup")
        );
        assert_eq!(
            f.shipped((false, true), None, none),
            Ok(Ok("no commits beyond the project branch"))
        );
        f.commit();
        assert_eq!(
            f.shipped((false, true), None, none),
            kept("has commits beyond the project branch")
        );
    }

    #[test]
    fn a_squash_merge_counts_only_when_the_pull_request_names_this_head() {
        let f = Fixture::new(true);
        f.commit();
        let merged = |head: String| {
            move |branch: &str, base: &str| {
                Ok(json!({"state":"merged","headRef":branch,"baseRef":base,"headSha":head}))
            }
        };
        assert_eq!(f.shipped((true, false), None, none), kept("not due"));
        assert_eq!(
            f.shipped((true, false), None, merged("a".repeat(40))),
            kept("not due")
        );
        assert_eq!(
            f.shipped((true, false), None, merged(f.head())),
            Ok(Ok("pull request was merged"))
        );
        let failed = |_: &str, _: &str| Err("lookup failed".to_owned());
        assert_eq!(
            f.shipped((true, false), None, failed),
            Err("lookup failed".to_owned())
        );
    }

    #[test]
    fn the_default_branch_is_fetched_before_it_is_compared() {
        let f = Fixture::new(true);
        f.commit();
        // The merge happens on the remote; the project's copy of `main` is behind.
        let old = git(&f.project, &["rev-parse", "origin/main"]);
        git(&f.tree, &["push", "-q", "origin", "HEAD:main"]);
        git(&f.project, &["remote", "set-head", "origin", "main"]);
        git(
            &f.project,
            &["update-ref", "refs/remotes/origin/main", &old],
        );
        assert_eq!(
            f.shipped((false, true), None, none),
            Ok(Ok("no commits beyond the default branch"))
        );
        fs::remove_dir_all(f.temp.path().join("up.git")).unwrap();
        assert!(f.shipped((false, true), None, none).is_err());
    }

    #[test]
    fn a_subagent_ships_through_a_parents_merged_pull_request() {
        let f = Fixture::new(true);
        f.commit();
        let head = f.head();
        let parents = ["feature".to_owned(), "parent".to_owned()];
        let lookup = |branch: &str, base: &str| {
            Ok(if branch == "parent" {
                json!({"state":"merged","headRef":branch,"baseRef":base,"headSha":head})
            } else {
                Value::Null
            })
        };
        assert_eq!(f.shipped((true, false), None, lookup), kept("not due"));
        assert_eq!(
            f.shipped((true, false), Some(&parents), lookup),
            Ok(Ok("parent's pull request was merged"))
        );
    }
}
