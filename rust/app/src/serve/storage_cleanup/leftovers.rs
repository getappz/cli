//! Git deletes a checkout before its metadata under `<repository>/.git/worktrees`. When the
//! metadata then stays, no checkout is left for a sweep to find, so it is written down and retried,
//! as Node does. Nothing calls this yet.

use super::worktree_checks::{real, resolve_path, run};
use serde_json::{Value, json};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn file(state: &Path) -> PathBuf {
    state.join("storage-cleanup-leftovers.json")
}

// Only a missing file is empty: an unreadable one may hold records a write would replace.
fn read(state: &Path) -> Result<Vec<(PathBuf, Value)>> {
    let text = match fs::read_to_string(file(state)) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    serde_json::from_str::<Vec<Value>>(&text)?
        .into_iter()
        .map(|mut leftover| {
            let admin = leftover["adminDir"]
                .as_str()
                .filter(|admin| Path::new(admin).is_absolute())
                .map(PathBuf::from)
                .ok_or("leftover git metadata record has no usable path")?;
            Ok((admin, leftover["entry"].take()))
        })
        .collect()
}

fn write(state: &Path, leftovers: &[(PathBuf, Value)]) -> Result<()> {
    if leftovers.is_empty() {
        return match fs::remove_file(file(state)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        };
    }
    let records: Vec<Value> = leftovers
        .iter()
        .map(|(admin, entry)| json!({"adminDir": admin, "entry": entry}))
        .collect();
    let next = state.join("storage-cleanup-leftovers.json.tmp");
    fs::write(
        &next,
        format!("{}\n", serde_json::to_string_pretty(&records)?),
    )?;
    fs::rename(next, file(state))?;
    Ok(())
}

pub(super) fn admin_dir(worktree: &Path) -> Result<PathBuf> {
    let text = run(worktree, &["rev-parse", "--absolute-git-dir"])?;
    Ok(PathBuf::from(text.trim()))
}

/// Records metadata whose checkout `entry` names is gone. A refused removal keeps its checkout,
/// and the next sweep looks at it again.
pub(super) fn note(state: &Path, admin: &Path, entry: &Value) -> Result<()> {
    let Some(checkout) = entry["path"].as_str() else {
        return Ok(());
    };
    if admin.parent().and_then(Path::file_name) != Some("worktrees".as_ref())
        || Path::new(checkout).try_exists().unwrap_or(true)
        || !admin.try_exists().unwrap_or(true)
    {
        return Ok(());
    }
    let mut leftovers = read(state)?;
    leftovers.retain(|(other, _)| other != admin);
    leftovers.push((admin.to_owned(), entry.clone()));
    write(state, &leftovers)
}

/// False when a live worktree has taken the name since.
fn remove(admin: &Path) -> Result<bool> {
    // Pruning by hand frees the name, and a worktree recreated since may have taken it.
    if let Ok(gitdir) = fs::read_to_string(admin.join("gitdir")) {
        let back = resolve_path(admin, gitdir.trim());
        if back.try_exists()?
            && let Some(worktree) = back.parent()
            && real(&admin_dir(worktree)?)? == real(admin)?
        {
            return Ok(false);
        }
    }
    fs::remove_dir_all(admin)?;
    Ok(true)
}

/// Deletes what earlier sweeps left behind and reports each in `entries`.
pub(super) fn retry(state: &Path, entries: &mut Vec<Value>) -> Result<()> {
    let leftovers = read(state)?;
    let mut remaining = Vec::new();
    for (admin, entry) in &leftovers {
        if !admin.try_exists().unwrap_or(true) {
            continue;
        }
        let report = |outcome: &str, reason: String| {
            let mut report = entry.clone();
            report["outcome"] = outcome.into();
            report["reason"] = reason.into();
            report
        };
        match remove(admin) {
            Ok(false) => {}
            Ok(true) => entries.push(report(
                "removed",
                "Deleted git metadata an earlier cleanup left behind".into(),
            )),
            Err(error) => {
                remaining.push((admin.clone(), entry.clone()));
                entries.push(report(
                    "failed",
                    format!(
                        "Git metadata at {} could not be deleted: {error}",
                        admin.display()
                    ),
                ));
            }
        }
    }
    if remaining.len() != leftovers.len() {
        write(state, &remaining)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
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

    #[test]
    fn metadata_without_a_checkout_is_deleted_and_a_reused_name_is_left() {
        let temp = tempfile::tempdir().unwrap();
        let base = real(temp.path()).unwrap();
        let repository = base.join("repo");
        fs::create_dir(&repository).unwrap();
        git(&repository, &["init", "-q", "-b", "main"]);
        git(&repository, &["commit", "-q", "--allow-empty", "-m", "a"]);
        let gone = base.join("gone");
        let back = base.join("back");
        for tree in [&gone, &back] {
            git(
                &repository,
                &["worktree", "add", "-q", tree.to_str().unwrap()],
            );
        }
        let admins = [admin_dir(&gone).unwrap(), admin_dir(&back).unwrap()];
        let entry = |tree: &Path| json!({"path": tree, "kind": "worktree"});
        // A checkout still on disk is not a leftover.
        note(&base, &admins[0], &entry(&gone)).unwrap();
        assert!(!file(&base).exists());
        for (tree, admin) in [&gone, &back].iter().zip(&admins) {
            fs::rename(tree, base.join("aside")).unwrap();
            note(&base, admin, &entry(tree)).unwrap();
            fs::rename(base.join("aside"), tree).unwrap();
        }
        fs::remove_dir_all(&gone).unwrap();

        let mut entries = Vec::new();
        retry(&base, &mut entries).unwrap();

        assert!(!admins[0].exists() && admins[1].exists() && back.exists());
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["outcome"], "removed");
        assert!(!file(&base).exists());

        fs::write(file(&base), "not json").unwrap();
        assert!(retry(&base, &mut entries).is_err());
        assert!(note(&base, &admins[1], &json!({"path": gone})).is_err());
        assert_eq!(fs::read_to_string(file(&base)).unwrap(), "not json");
    }
}
