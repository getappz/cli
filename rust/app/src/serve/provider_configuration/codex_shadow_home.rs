use std::{collections::BTreeSet, fs, path::Path, sync::Mutex};

const SHARED_DIRS: &[&str] = &[
    "sessions",
    "archived_sessions",
    "sqlite",
    "shell_snapshots",
    "worktrees",
    "skills",
    "plugins",
    "cache",
    "logs",
    "mcp-oauth-locks",
    "thread-writer-locks",
];
const LOCAL_ENTRIES: &[&str] = &["log", "memories", "tmp", ".DS_Store"];
static SETUP: Mutex<()> = Mutex::new(());

fn private(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(
        name.as_str(),
        "auth.json" | "auth.lock" | "models_cache.json"
    ) || (name.starts_with("models_cache.") && name.ends_with(".json"))
}

pub(super) fn materialize(shared: &str, shadow: &str) -> Result<String, String> {
    let _setup = SETUP.lock().unwrap_or_else(|error| error.into_inner());
    materialize_home(Path::new(shared), Path::new(shadow))
        .map(|shadow| shadow.to_string_lossy().into_owned())
        .map_err(|error| format!("Codex shadow home: {error}"))
}

fn materialize_home(shared: &Path, shadow: &Path) -> std::io::Result<std::path::PathBuf> {
    fs::create_dir_all(shared)?;
    fs::create_dir_all(shadow)?;
    let shared = fs::canonicalize(shared)?;
    let shadow = fs::canonicalize(shadow)?;
    if shared.starts_with(&shadow) || shadow.starts_with(&shared) {
        return Err(std::io::Error::other(
            "shared and shadow directories must be separate",
        ));
    }
    for entry in fs::read_dir(&shadow)? {
        let entry = entry?;
        if entry.file_name().to_str().is_some_and(private)
            && (entry.file_type()?.is_symlink() || fs::read_link(entry.path()).is_ok())
        {
            return Err(std::io::Error::other(
                "private shadow entries must not be links",
            ));
        }
    }
    for name in SHARED_DIRS {
        fs::create_dir_all(shared.join(name))?;
    }
    let mut entries = BTreeSet::new();
    for entry in fs::read_dir(&shared)? {
        let entry = entry?;
        let name = entry.file_name();
        if !name
            .to_str()
            .is_some_and(|name| private(name) || LOCAL_ENTRIES.contains(&name))
        {
            entries.insert(name);
        }
    }
    for name in entries {
        let target = shared.join(&name);
        let link = shadow.join(&name);
        match fs::symlink_metadata(&link) {
            Ok(_)
                if fs::read_link(&link).is_ok()
                    && fs::canonicalize(&link).is_ok_and(|existing| {
                        fs::canonicalize(&target).is_ok_and(|target| existing == target)
                    }) => {}
            Ok(_) => {
                return Err(std::io::Error::other(format!(
                    "shadow entry {:?} already exists with a different target",
                    name
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                link_entry(&target, &link)?
            }
            Err(error) => return Err(error),
        }
    }
    Ok(shadow)
}

#[cfg(unix)]
fn link_entry(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
fn link_entry(target: &Path, link: &Path) -> std::io::Result<()> {
    if target.is_dir() {
        std::os::windows::fs::symlink_dir(target, link)
    } else {
        std::os::windows::fs::symlink_file(target, link)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_shadow_home_shares_sessions_and_keeps_auth_private() {
        let temp = tempfile::tempdir().unwrap();
        let shared = temp.path().join("shared");
        let shadow = temp.path().join("shadow");
        fs::create_dir_all(shared.join("sessions")).unwrap();
        fs::create_dir(&shadow).unwrap();
        fs::write(shared.join("auth.json"), "shared fixture").unwrap();
        fs::write(shadow.join("auth.json"), "shadow fixture").unwrap();
        fs::write(shared.join("sessions/session.jsonl"), "shared session").unwrap();
        let applied = materialize_home(&shared, &shadow);
        #[cfg(windows)]
        if applied
            .as_ref()
            .is_err_and(|error| error.raw_os_error() == Some(1314))
        {
            // Windows runners without Developer Mode cannot create symbolic links.
            assert_eq!(
                fs::read_to_string(shadow.join("auth.json")).unwrap(),
                "shadow fixture"
            );
            return;
        }
        applied.unwrap();
        materialize_home(&shared, &shadow).unwrap();
        assert_eq!(
            fs::read_to_string(shadow.join("sessions/session.jsonl")).unwrap(),
            "shared session"
        );
        assert_eq!(
            fs::read_to_string(shadow.join("auth.json")).unwrap(),
            "shadow fixture"
        );
        fs::remove_file(shadow.join("auth.json")).unwrap();
        link_entry(&shared.join("auth.json"), &shadow.join("auth.json")).unwrap();
        assert!(materialize_home(&shared, &shadow).is_err());
    }
}
