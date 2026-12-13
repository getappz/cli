//! The base a branch was cut from, and the branch's changes since then, as Node's
//! `GitVcsDriverCore` reads them.

use super::git_vcs::{git_cmd, git_cmd_env};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

/// Above these Node reports no totals, because staging so much for a count is too slow.
const UNTRACKED_MAX_FILES: usize = 5_000;
const UNTRACKED_MAX_BYTES: u64 = 256 * 1024 * 1024;

pub(super) struct Base {
    /// How the client names it.
    pub name: String,
    /// The ref to compare with.
    pub reference: String,
}

fn output(cwd: &Path, args: &[&str]) -> Option<String> {
    git_cmd(cwd, args)
        .ok()
        .filter(|(code, _, _)| *code == 0)
        .map(|(_, out, _)| out.trim().to_owned())
}

fn exists(cwd: &Path, reference: &str) -> bool {
    output(cwd, &["show-ref", "--verify", "--quiet", reference]).is_some()
}

/// `name` as a full ref, when it is one or names a remote's branch.
fn comparison(cwd: &Path, name: &str) -> Option<Base> {
    let reference = if name.starts_with("refs/heads/") || name.starts_with("refs/remotes/") {
        name.to_owned()
    } else if name.contains('/') && !name.starts_with("refs/") {
        format!("refs/remotes/{name}")
    } else {
        return None;
    };
    exists(cwd, &reference).then(|| Base {
        name: name.to_owned(),
        reference,
    })
}

fn upstream(cwd: &Path, branch: &str) -> Option<Base> {
    let reference = output(
        cwd,
        &["rev-parse", "--symbolic-full-name", &format!("{branch}@{{upstream}}")],
    )?;
    Some(Base {
        name: reference.strip_prefix("refs/remotes/")?.to_owned(),
        reference,
    })
}

/// `branch`'s base: the one recorded for it, else the default branch. With
/// `allow_remote_of_current` the default branch compares with its own remote copy.
pub(super) fn base(cwd: &Path, branch: &str, allow_remote_of_current: bool) -> Option<Base> {
    let config = |key: &str| {
        output(cwd, &["config", "--get", &format!("branch.{branch}.{key}")])
            .filter(|value| !value.is_empty())
    };
    let local = |name: &str| exists(cwd, &format!("refs/heads/{name}"));
    if let Some(recorded) = config("t3-merge-base-ref")
        && (recorded.starts_with("refs/heads/") || recorded.starts_with("refs/remotes/"))
        && let Some(found) = comparison(cwd, &recorded)
    {
        let short = recorded.strip_prefix("refs/remotes/").unwrap_or(&recorded);
        let name = if local(short) { &recorded } else { short };
        return Some(Base {
            name: name.to_owned(),
            ..found
        });
    }
    let configured = config("t3-merge-base")
        .or_else(|| config("gh-merge-base"))
        .unwrap_or_default();
    if let Some(found) = comparison(cwd, &configured) {
        // A local branch with a slash in its name is not a remote's branch.
        if !configured.starts_with("refs/") && local(&configured) {
            let reference = format!("refs/heads/{configured}");
            return Some(Base {
                name: reference.clone(),
                reference,
            });
        }
        return Some(found);
    }
    if !configured.is_empty()
        && configured != branch
        && let Some(found) = upstream(cwd, &configured)
    {
        return Some(found);
    }
    let remotes = output(cwd, &["remote"]).unwrap_or_default();
    let primary = remotes
        .lines()
        .find(|name| *name == "origin")
        .or_else(|| remotes.lines().next());
    let default = primary.and_then(|remote| {
        let prefix = format!("refs/remotes/{remote}/");
        let head = output(
            cwd,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                "--symbolic-full-name",
                &format!("{prefix}HEAD"),
            ],
        )?;
        head.strip_prefix(&prefix).map(str::to_owned)
    });
    for candidate in [configured, default.unwrap_or_default(), "main".into(), "master".into()] {
        let stripped = candidate.strip_prefix("origin/").unwrap_or_else(|| {
            primary
                .and_then(|remote| candidate.strip_prefix(remote)?.strip_prefix('/'))
                .unwrap_or(&candidate)
        });
        if stripped.is_empty() {
            continue;
        }
        let remote = primary
            .map(|remote| Base {
                name: format!("{remote}/{stripped}"),
                reference: format!("refs/remotes/{remote}/{stripped}"),
            })
            .filter(|found| exists(cwd, &found.reference));
        if stripped == branch {
            if allow_remote_of_current && let Some(found) = upstream(cwd, branch).or(remote) {
                return Some(found);
            }
            continue;
        }
        if let Some(found) = remote {
            return Some(found);
        }
        if local(stripped) {
            return Some(Base {
                name: stripped.to_owned(),
                reference: format!("refs/heads/{stripped}"),
            });
        }
    }
    None
}

/// A copy of the index that also lists the untracked files, so a diff counts their lines.
fn index_with_untracked(root: &Path, scratch: &Path) -> Option<Option<PathBuf>> {
    let (code, listed, _) = git_cmd(root, &["ls-files", "--others", "--exclude-standard", "-z"]).ok()?;
    if code != 0 {
        return None;
    }
    let staged_deletions = git_cmd(
        root,
        &["diff", "--cached", "--no-renames", "--name-only", "--diff-filter=D", "-z", "HEAD", "--"],
    )
    .map(|(_, out, _)| out)
    .unwrap_or_default();
    let deleted: std::collections::HashSet<&str> = staged_deletions.split('\0').collect();
    // A nested repository is listed with a trailing slash and cannot be indexed.
    let paths: Vec<&str> = listed
        .split('\0')
        .filter(|path| !path.is_empty() && !path.ends_with('/') && !deleted.contains(path))
        .collect();
    if paths.is_empty() {
        return Some(None);
    }
    let size: u64 = paths
        .iter()
        .filter_map(|path| fs::symlink_metadata(root.join(path)).ok())
        .map(|meta| meta.len())
        .sum();
    if paths.len() > UNTRACKED_MAX_FILES || size > UNTRACKED_MAX_BYTES {
        return None;
    }
    let real = root.join(output(root, &["rev-parse", "--git-path", "index"])?);
    let copy = scratch.join("index");
    match fs::copy(real, &copy) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return None,
        _ => {}
    }
    let (code, _, _) = git_cmd_env(
        root,
        &["add", "--intent-to-add", "--pathspec-from-file=-", "--pathspec-file-nul"],
        Some(paths.join("\0").as_bytes()),
        Some(&copy),
    )
    .ok()?;
    (code == 0).then_some(Some(copy))
}

const RETRY_MIN: Duration = Duration::from_secs(60);
const RETRY_MAX: Duration = Duration::from_secs(30 * 60);

struct Failed {
    /// What was counted; anything else is counted at once.
    key: String,
    count: u32,
    retry: Instant,
}

/// By folder and by the step that failed.
static FAILED: LazyLock<Mutex<HashMap<(PathBuf, &'static str), Failed>>> =
    LazyLock::new(Default::default);

/// Runs `count`, unless it failed on the same `key` too recently.
fn backed_off<T>(
    root: &Path,
    step: &'static str,
    key: String,
    count: impl FnOnce() -> Option<T>,
) -> Option<T> {
    let at = (root.to_owned(), step);
    let failed = || FAILED.lock().unwrap_or_else(|error| error.into_inner());
    let before = match failed().get(&at) {
        Some(held) if held.key == key && held.retry > Instant::now() => return None,
        Some(held) if held.key == key => held.count,
        _ => 0,
    };
    let counted = count();
    let mut failed = failed();
    if counted.is_some() {
        failed.remove(&at);
    } else {
        if failed.len() >= 256 {
            failed.clear();
        }
        let wait = RETRY_MIN.saturating_mul(1 << before.min(16)).min(RETRY_MAX);
        failed.insert(
            at,
            Failed {
                key,
                count: before + 1,
                retry: Instant::now() + wait,
            },
        );
    }
    counted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_count_waits_unless_what_it_counted_changed() {
        let root = Path::new("a-failed-count-waits");
        let ran = std::cell::Cell::new(0);
        let attempt = |key: &str, value: Option<u8>| {
            backed_off(root, "diff", key.to_owned(), || {
                ran.set(ran.get() + 1);
                value
            })
        };
        assert_eq!(attempt("one", None), None);
        assert_eq!(attempt("one", Some(1)), None);
        assert_eq!(ran.get(), 1);
        assert_eq!(attempt("two", Some(2)), Some(2));
        assert_eq!(attempt("one", Some(1)), Some(1));
        assert_eq!(ran.get(), 3);
    }
}

/// Lines added and removed since the branch left its base, uncommitted files included.
/// `None` when Git cannot count them. `head` and `untracked` are what status read.
pub(super) fn changes(
    root: &Path,
    branch: Option<&str>,
    head: &str,
    untracked: &str,
) -> Option<Value> {
    // An unborn branch has nothing to compare with.
    let found = branch
        .filter(|branch| exists(root, &format!("refs/heads/{branch}")))
        .and_then(|branch| base(root, branch, true));
    let merge_base = match &found {
        None => "HEAD".to_owned(),
        Some(found) => output(
            root,
            &["merge-base", "--end-of-options", &found.reference, "HEAD"],
        )
        .filter(|commit| !commit.is_empty())?,
    };
    let (insertions, deletions) = count(root, &merge_base, head, untracked)?;
    Some(
        json!({"baseRef":found.map(|found| found.name),"insertions":insertions,"deletions":deletions}),
    )
}

/// The lines the working tree adds to and removes from `merge_base`.
fn count(root: &Path, merge_base: &str, head: &str, untracked: &str) -> Option<(u64, u64)> {
    let scratch = tempfile::tempdir().ok()?;
    // As Node: files that cannot be indexed wait until their names change.
    let index = backed_off(root, "untracked", untracked.to_owned(), || {
        index_with_untracked(root, scratch.path())
    })?;
    let numstat = |tree: &str| {
        git_cmd_env(
            root,
            &["diff-index", "-M", "--numstat", "-z", tree, "--"],
            None,
            index.as_deref(),
        )
        .ok()
    };
    // Only a diff that could not run waits; one Git refused is tried again at once.
    let key = format!("{head}\0{merge_base}");
    let (mut code, mut out, _) = backed_off(root, "diff", key, || numstat(merge_base))?;
    if code != 0 && output(root, &["rev-parse", "--verify", "--quiet", "HEAD"]).is_none() {
        let empty = output(root, &["hash-object", "-t", "tree", "--stdin"])?;
        (code, out, _) = numstat(&empty)?;
    }
    if code != 0 {
        return None;
    }
    let (mut insertions, mut deletions) = (0u64, 0u64);
    // A rename's two paths follow its counts as fields of their own, which have no tab.
    for record in out.split('\0') {
        let mut fields = record.splitn(3, '\t');
        if let (Some(added), Some(removed), Some(_)) = (fields.next(), fields.next(), fields.next()) {
            insertions += added.parse::<u64>().unwrap_or(0);
            deletions += removed.parse::<u64>().unwrap_or(0);
        }
    }
    Some((insertions, deletions))
}
