use super::{Result, selection_lock, space::database_target, sync_parent, write_install_file};
use crate::service_state::{PendingUpdate, Selection, read_selection};
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, ErrorKind, Read},
    path::{Path, PathBuf},
};

struct RestoreFile {
    source: PathBuf,
    source_id: Option<(u64, u128)>,
    target: PathBuf,
    target_id: Option<(u64, u128)>,
    alias: Option<PathBuf>,
}

pub(super) enum Recovery {
    Ready,
    HomeOwned,
}

const TRIAL_STARTED: &str = ".trial-started";
const RECOVERY_BLOCKED: &str = ".trial-recovery-blocked";

fn portable_backup_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

pub(super) fn discard_terminal(base: &Path, selection: &Selection) -> Result<()> {
    let Some((id, status)) = &selection.update_identity else {
        return Ok(());
    };
    // Node uses UUIDs. Restrict cleanup to portable IDs without path or staging suffixes.
    if status == "pending" || !portable_backup_id(id) {
        return Ok(());
    }
    let path = base.join("runtime/db-backup").join(id);
    if !path.try_exists().map_err(|error| error.to_string())? {
        return Ok(());
    }

    let state_path = base.join("runtime/service-state.json");
    let Some(_selection) =
        selection_lock::try_acquire(&state_path).map_err(|error| error.to_string())?
    else {
        return Ok(());
    };
    if read_selection(base)?.as_ref() == Some(selection) {
        sync_parent(&state_path)?;
        discard_backup(base, id)?;
    }
    Ok(())
}

fn discard_backup(base: &Path, id: &str) -> Result<()> {
    if !portable_backup_id(id) {
        return Err("Invalid database backup directory name".into());
    }
    let path = base.join("runtime/db-backup").join(id);
    let Some(backup) = verified_backup_dir(&path).map_err(|error| error.to_string())? else {
        return Ok(());
    };
    let expected = fs::canonicalize(base)
        .map_err(|error| error.to_string())?
        .join("runtime/db-backup")
        .join(id);
    if backup != expected {
        return Err("Database backup path is redirected".into());
    }
    let discarded = backup.with_file_name(format!(".{id}.discarded-{}", uuid::Uuid::new_v4()));
    fs::rename(&backup, &discarded).map_err(|error| format!("{}: {error}", backup.display()))?;
    sync_parent(&backup)?;
    let _ = fs::remove_dir_all(&discarded);
    Ok(())
}

pub(super) fn invalidate_contended_trial(base: &Path, pending: &PendingUpdate) -> Result<()> {
    let state_path = base.join("runtime/service-state.json");
    let _selection = selection_lock::acquire(&state_path).map_err(|error| error.to_string())?;
    if read_selection(base)?
        .as_ref()
        .and_then(|state| state.pending.as_ref())
        == Some(pending)
        && !pending.restore_pending(base)?
        && discard_backup(base, &pending.id).is_err()
    {
        publish_outcome(&state_path, pending, "failed", Some("state-dir-owned"))
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

pub(super) fn confirm_committed_selection(base: &Path, selection: &Selection) -> Result<bool> {
    let state_path = base.join("runtime/service-state.json");
    let _selection = selection_lock::acquire(&state_path).map_err(|error| error.to_string())?;
    if read_selection(base)?.as_ref() != Some(selection) {
        return Ok(false);
    }
    sync_parent(&state_path)?;
    Ok(true)
}

pub(super) fn check_snapshot_capacity(
    base: &Path,
    state_dir: &Path,
    pending: &PendingUpdate,
) -> Result<()> {
    let check = || -> io::Result<()> {
        let runtime = fs::canonicalize(base)?.join("runtime");
        if fs::canonicalize(base.join("runtime"))? != runtime {
            return Err(io::Error::other("Database backup path is redirected"));
        }
        let root = runtime.join("db-backup");
        let capacity_path = match fs::symlink_metadata(&root) {
            Ok(metadata) if metadata.is_dir() && fs::canonicalize(&root)? == root => root.as_path(),
            Err(error) if error.kind() == ErrorKind::NotFound => runtime.as_path(),
            Err(error) => return Err(error),
            Ok(_) => return Err(io::Error::other("Database backup path is redirected")),
        };
        let (database, _) = home_database(state_dir, pending)?;
        let (needed, _) = snapshot_sources(&database, &runtime, &[])?;
        require_snapshot_capacity(capacity_path, needed)
    };
    check().map_err(|error| format!("Could not prepare the database backup: {error}"))
}

fn snapshot_sources(
    database: &Path,
    runtime: &Path,
    protected: &[Option<(u64, u128)>],
) -> io::Result<(u64, Vec<(PathBuf, String)>)> {
    let mut needed = super::space::MINIMUM;
    let mut sources = Vec::new();
    for suffix in ["", "-wal", "-shm"] {
        let source = with_suffix(database, suffix);
        if source.starts_with(runtime) {
            return Err(io::Error::other(
                "A database file points into service metadata",
            ));
        }
        if let Some(identity) = regular_file(&source, suffix.is_empty())? {
            if protected.contains(&Some(identity)) {
                return Err(io::Error::other(
                    "A database file points into service metadata",
                ));
            }
            needed = needed.saturating_add(fs::metadata(&source)?.len());
            sources.push((source, format!("database{suffix}")));
        }
    }
    Ok((needed, sources))
}

fn require_snapshot_capacity(path: &Path, needed: u64) -> io::Result<()> {
    if super::space::available_bytes(path)? < needed {
        return Err(io::Error::other(format!(
            "The database snapshot needs {needed} bytes free"
        )));
    }
    Ok(())
}

pub(super) fn prepare_snapshot(
    base: &Path,
    state_dir: &Path,
    pending: &PendingUpdate,
) -> Result<Recovery> {
    let state_path = base.join("runtime/service-state.json");
    let _selection = selection_lock::acquire(&state_path).map_err(|error| error.to_string())?;
    if read_selection(base)?
        .as_ref()
        .and_then(|state| state.pending.as_ref())
        != Some(pending)
        || failure_reason(base, pending)?.is_some()
    {
        return Ok(Recovery::Ready);
    }
    let snapshot = || -> io::Result<Recovery> {
        if !portable_backup_id(&pending.id) {
            return Err(io::Error::other("Invalid database backup directory name"));
        }
        let expected_runtime = fs::canonicalize(base)?.join("runtime");
        let root = expected_runtime.join("db-backup");
        if fs::canonicalize(base.join("runtime"))? != expected_runtime {
            return Err(io::Error::other("Database backup path is redirected"));
        }
        match create_snapshot_directory(&root) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        if !fs::symlink_metadata(&root)?.is_dir() || fs::canonicalize(&root)? != root {
            return Err(io::Error::other("Database backup path is redirected"));
        }
        #[cfg(unix)]
        require_owned_directory(&root)?;
        sync_parent(&root).map_err(io::Error::other)?;

        let backup = root.join(&pending.id);
        if snapshot_exists(&backup)? {
            return Ok(Recovery::Ready);
        }
        let Some(_owner) = try_own_home(state_dir)? else {
            return Ok(Recovery::HomeOwned);
        };
        let (database, _) = home_database(state_dir, pending)?;
        let protected = protected_files(base, state_dir, &state_path)?;
        let (needed, sources) = snapshot_sources(&database, &expected_runtime, &protected)?;
        let staging = root.join(format!("{}.standalone-staging", pending.id));
        if let Some(existing) = verified_backup_dir(&staging)? {
            if existing != staging {
                return Err(io::Error::other("Database staging path is redirected"));
            }
            #[cfg(unix)]
            require_owned_directory(&existing)?;
            fs::remove_dir_all(&existing)?;
        }
        require_snapshot_capacity(&root, needed)?;
        create_snapshot_directory(&staging)?;
        let copy = || -> io::Result<()> {
            for (source, name) in sources {
                let mut options = fs::OpenOptions::new();
                options.write(true).create_new(true);
                #[cfg(unix)]
                std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
                let mut destination = options.open(staging.join(name))?;
                io::copy(&mut fs::File::open(source)?, &mut destination)?;
                destination.sync_all()?;
            }
            sync_parent(&staging.join("database")).map_err(io::Error::other)?;
            if !snapshot_exists(&backup)? {
                fs::rename(&staging, &backup)?;
                sync_parent(&backup).map_err(io::Error::other)?;
            }
            Ok(())
        };
        let result = copy();
        let _ = fs::remove_dir_all(&staging);
        result.map(|()| Recovery::Ready)
    };
    snapshot().map_err(|error| {
        format!(
            "Could not snapshot the database for update {}: {error}",
            pending.id
        )
    })
}

fn create_snapshot_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(path)
    }
    #[cfg(not(unix))]
    fs::create_dir(path)
}

#[cfg(unix)]
fn require_owned_directory(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let metadata = fs::symlink_metadata(path)?;
    if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o022 != 0 {
        return Err(io::Error::other(format!(
            "{} is writable by another user",
            path.display()
        )));
    }
    Ok(())
}

fn snapshot_exists(path: &Path) -> io::Result<bool> {
    let Some(backup) = verified_backup_dir(path)? else {
        return Ok(false);
    };
    if backup != path {
        return Err(io::Error::other("Database backup path is redirected"));
    }
    regular_file(&backup.join("database"), true)?;
    regular_file(&backup.join("database-wal"), false)?;
    regular_file(&backup.join("database-shm"), false)?;
    // Retry the publication barrier if a previous run was interrupted after rename.
    sync_parent(path).map_err(io::Error::other)?;
    Ok(true)
}

fn verified_backup_dir(path: &Path) -> io::Result<Option<PathBuf>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let root = path
        .parent()
        .ok_or_else(|| io::Error::other("Missing database backup root"))?;
    let root = fs::canonicalize(root)?;
    let backup = fs::canonicalize(path)?;
    if !metadata.is_dir() || backup.parent() != Some(root.as_path()) {
        return Err(io::Error::other("Invalid database backup directory"));
    }
    Ok(Some(backup))
}

pub(super) fn failure_reason(base: &Path, pending: &PendingUpdate) -> Result<Option<&'static str>> {
    if pending
        .backup_dir(base)
        .join(RECOVERY_BLOCKED)
        .try_exists()
        .map_err(|error| error.to_string())?
    {
        return Err("Another server took ownership after the trial began. Recovery is blocked and the snapshot was preserved.".into());
    }
    if pending.restore_pending(base)? {
        return Ok(Some("rollback-interrupted"));
    }
    let version = &pending.target_version;
    if crate::install_cli::pinned_service_candidate_exists(base, version)? {
        return Ok(None);
    }
    if super::node::candidate(base, version)
        .map_err(|error| error.to_string())?
        .is_some()
    {
        return Ok(None);
    }
    Ok(Some("target-runtime-missing"))
}

pub(super) fn preflight_node_trial(base: &Path, pending: &PendingUpdate) -> Result<bool> {
    let state_dir = base.join("userdata");
    let Some(_owner) = try_own_home(&state_dir).map_err(|error| error.to_string())? else {
        return Ok(false);
    };
    validate_trial_snapshot(base, &state_dir, pending)?;
    Ok(true)
}

pub(crate) fn authorize_node_ownership(
    owner_path: &Path,
    attempt: &std::ffi::OsStr,
) -> Result<Option<fs::File>> {
    let attempt = attempt
        .to_str()
        .filter(|attempt| uuid::Uuid::parse_str(attempt).is_ok())
        .ok_or("Invalid Node trial ownership attempt")?;
    let state_dir = owner_path
        .parent()
        .filter(|dir| dir.file_name().is_some_and(|name| name == "userdata"))
        .filter(|_| {
            owner_path
                .file_name()
                .is_some_and(|name| name == "server-owner.sqlite")
        })
        .ok_or("Invalid Node trial ownership path")?;
    let base = state_dir.parent().ok_or("Missing T3 home")?;
    let context: Value = serde_json::from_str(
        &std::env::var(super::node::CONTEXT).map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    let pending = read_selection(base)?
        .and_then(|state| state.pending)
        .filter(|pending| {
            context["update"]["id"] == pending.id
                && context["update"]["status"] == "pending"
                && context["childVersion"] == pending.target_version
        })
        .ok_or("The Node trial no longer matches the pending selection")?;
    if !begin_trial(base, state_dir, &pending)? {
        return Ok(None);
    }
    let marker = node_owner_marker(base, &pending, attempt);
    let guard = fs::File::options()
        .write(true)
        .create_new(true)
        .open(&marker)
        .map_err(|error| error.to_string())?;
    guard.lock().map_err(|error| error.to_string())?;
    Ok(Some(guard))
}

fn node_owner_marker(base: &Path, pending: &PendingUpdate, attempt: &str) -> PathBuf {
    pending
        .backup_dir(base)
        .join(format!(".node-trial-owner-{attempt}"))
}

pub(super) fn node_trial_admitted(
    base: &Path,
    pending: &PendingUpdate,
    attempt: &str,
) -> Result<bool> {
    node_owner_marker(base, pending, attempt)
        .try_exists()
        .map_err(|error| error.to_string())
}

pub(super) fn node_trial_owner_alive(
    base: &Path,
    pending: &PendingUpdate,
    attempt: &str,
) -> Result<bool> {
    let marker = node_owner_marker(base, pending, attempt);
    let guard = match fs::File::options().write(true).open(marker) {
        Ok(guard) => guard,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.to_string()),
    };
    match guard.try_lock() {
        Ok(()) => Ok(false),
        Err(fs::TryLockError::WouldBlock) => Ok(true),
        Err(fs::TryLockError::Error(error)) => Err(error.to_string()),
    }
}

pub(super) fn preserve_unadmitted_node_trial(
    base: &Path,
    pending: &PendingUpdate,
    after_prepared: bool,
) -> Result<()> {
    let state_path = base.join("runtime/service-state.json");
    let _selection = selection_lock::acquire(&state_path).map_err(|error| error.to_string())?;
    if read_selection(base)?
        .as_ref()
        .and_then(|state| state.pending.as_ref())
        != Some(pending)
    {
        return Ok(());
    }
    let state_dir = base.join("userdata");
    let backup = pending.backup_dir(base);
    if !after_prepared
        && let Some(_owner) = try_own_home(&state_dir).map_err(|error| error.to_string())?
    {
        let files = trial_snapshot_files(base, &state_dir, pending)?;
        if snapshot_matches_live(&files).map_err(|error| error.to_string())? {
            return Ok(());
        }
    }
    let expected = fs::canonicalize(base)
        .map_err(|error| error.to_string())?
        .join("runtime/db-backup")
        .join(&pending.id);
    if verified_backup_dir(&backup)
        .map_err(|error| error.to_string())?
        .as_ref()
        == Some(&expected)
    {
        write_install_file(&expected.join(RECOVERY_BLOCKED), b"")?;
    }
    Err("The Node candidate did not validate its snapshot under the ownership lock. The snapshot was preserved.".into())
}

pub(super) fn pending_failure(
    base: &Path,
    state_dir: &Path,
    pending: &PendingUpdate,
) -> Result<Recovery> {
    recover_failure(base, state_dir, pending, None)
}

pub(super) fn rollback_trial(
    base: &Path,
    state_dir: &Path,
    pending: &PendingUpdate,
    status: &str,
    reason: &str,
) -> Result<Recovery> {
    recover_failure(base, state_dir, pending, Some((status, reason)))
}

fn recover_failure(
    base: &Path,
    state_dir: &Path,
    pending: &PendingUpdate,
    outcome: Option<(&str, &str)>,
) -> Result<Recovery> {
    let state_path = base.join("runtime/service-state.json");
    let _selection = selection_lock::acquire(&state_path).map_err(|error| error.to_string())?;
    if read_selection(base)?
        .and_then(|state| state.pending)
        .as_ref()
        != Some(pending)
    {
        return Ok(Recovery::Ready);
    }
    let detected = if outcome.is_none() {
        failure_reason(base, pending)?
    } else {
        None
    };
    let Some((status, reason)) = outcome.or_else(|| detected.map(|reason| ("failed", reason)))
    else {
        return Ok(Recovery::Ready);
    };

    let backup_path = pending.backup_dir(base);
    let restore = || -> io::Result<Recovery> {
        let Some(backup) = verified_backup_dir(&backup_path)? else {
            if outcome.is_some() || reason == "rollback-interrupted" {
                return Err(io::Error::other("Missing database backup directory"));
            }
            if failure_reason(base, pending).map_err(io::Error::other)? == Some(reason) {
                publish_outcome(&state_path, pending, status, Some(reason))?;
            }
            return Ok(Recovery::Ready);
        };
        regular_file(&backup.join("database"), true)?;
        let marker = backup.join(".restore-pending");
        let Some(_owner) = try_own_home(state_dir)? else {
            if outcome.is_some() {
                if backup.join(TRIAL_STARTED).try_exists()? {
                    write_install_file(&backup.join(RECOVERY_BLOCKED), b"")
                        .map_err(io::Error::other)?;
                    return Err(io::Error::other(
                        "Another server took ownership after the trial began. The snapshot was preserved.",
                    ));
                }
                // A takeover makes the snapshot stale. Never replay it over the other owner's work.
                publish_outcome(&state_path, pending, "failed", Some("state-dir-owned"))?;
            }
            return Ok(Recovery::HomeOwned);
        };
        let files = restore_files(base, state_dir, &backup, pending)?;
        if outcome.is_some() {
            if !backup.join(TRIAL_STARTED).try_exists()? && !snapshot_matches_live(&files)? {
                // The trial never opened this database, so leave the other writer's data alone.
                publish_outcome(&state_path, pending, "failed", Some("state-dir-owned"))?;
                return Ok(Recovery::Ready);
            }
            write_install_file(&marker, b"").map_err(io::Error::other)?;
        } else if reason == "target-runtime-missing" {
            if failure_reason(base, pending).map_err(io::Error::other)? != Some(reason) {
                return Ok(Recovery::Ready);
            }
            write_install_file(&marker, b"").map_err(io::Error::other)?;
        } else {
            // A previous attempt may have published the marker before syncing its directory.
            sync_parent(&marker).map_err(io::Error::other)?;
        }
        for file in files {
            if let Some(alias) = file.alias {
                remove_file(&alias)?;
            }
            if file.source_id.is_some() {
                // The restore marker keeps partially copied data offline across retries.
                let mut source = fs::File::open(file.source)?;
                let mut options = fs::OpenOptions::new();
                options.write(true).create(true).truncate(true);
                #[cfg(unix)]
                std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
                let mut restored = options.open(&file.target)?;
                io::copy(&mut source, &mut restored)?;
                restored.sync_all()?;
                sync_parent(&file.target).map_err(io::Error::other)?;
            } else {
                remove_file(&file.target)?;
            }
        }

        publish_outcome(&state_path, pending, status, Some(reason))?;
        let _ = fs::remove_dir_all(&backup);
        Ok(Recovery::Ready)
    };
    restore().map_err(|error| {
        format!("The staged database restore for update {} must finish before the service can start: {error}", pending.id)
    })
}

pub(crate) fn validate_trial_snapshot(
    base: &Path,
    state_dir: &Path,
    pending: &PendingUpdate,
) -> Result<()> {
    trial_snapshot_files(base, state_dir, pending).map(|_| ())
}

pub(crate) fn begin_trial(base: &Path, state_dir: &Path, pending: &PendingUpdate) -> Result<bool> {
    let state_path = base.join("runtime/service-state.json");
    let _selection = selection_lock::acquire(&state_path).map_err(|error| error.to_string())?;
    if read_selection(base)?
        .as_ref()
        .and_then(|state| state.pending.as_ref())
        != Some(pending)
    {
        return Err("The staged trial no longer matches the pending service update".into());
    }
    let files = trial_snapshot_files(base, state_dir, pending)?;
    let marker = pending.backup_dir(base).join(TRIAL_STARTED);
    if regular_file(&marker, false)
        .map_err(|error| error.to_string())?
        .is_some()
    {
        sync_parent(&marker)?;
    } else {
        if !snapshot_matches_live(&files).map_err(|error| error.to_string())? {
            return Ok(false);
        }
        write_install_file(&marker, b"")?;
    }
    Ok(true)
}

fn trial_snapshot_files(
    base: &Path,
    state_dir: &Path,
    pending: &PendingUpdate,
) -> Result<Vec<RestoreFile>> {
    let backup_path = pending.backup_dir(base);
    let expected = fs::canonicalize(base)
        .map_err(|error| error.to_string())?
        .join("runtime/db-backup")
        .join(&pending.id);
    if pending.restore_pending(base)?
        || backup_path
            .join(RECOVERY_BLOCKED)
            .try_exists()
            .map_err(|error| error.to_string())?
        || verified_backup_dir(&backup_path)
            .map_err(|error| error.to_string())?
            .as_ref()
            != Some(&expected)
    {
        return Err("The staged trial does not have a usable database snapshot".into());
    }
    restore_files(base, state_dir, &expected, pending).map_err(|error| error.to_string())
}

fn snapshot_matches_live(files: &[RestoreFile]) -> io::Result<bool> {
    // The SHM is transient. The database and WAL must agree before the first migration.
    for file in files.iter().take(2) {
        if file.source_id.is_some() != file.target_id.is_some() {
            return Ok(false);
        }
        if file.source_id.is_none() {
            continue;
        }
        let mut snapshot = fs::File::open(&file.source)?;
        let mut live = fs::File::open(&file.target)?;
        let mut remaining = snapshot.metadata()?.len();
        if remaining != live.metadata()?.len() {
            return Ok(false);
        }
        let mut left = [0; 8192];
        let mut right = [0; 8192];
        while remaining > 0 {
            let length = remaining.min(left.len() as u64) as usize;
            snapshot.read_exact(&mut left[..length])?;
            live.read_exact(&mut right[..length])?;
            if left[..length] != right[..length] {
                return Ok(false);
            }
            remaining -= length as u64;
        }
    }
    Ok(true)
}

fn restore_files(
    base: &Path,
    state_dir: &Path,
    backup: &Path,
    pending: &PendingUpdate,
) -> io::Result<Vec<RestoreFile>> {
    let (database, original) = home_database(state_dir, pending)?;
    let runtime = fs::canonicalize(base.join("runtime"))?;
    let backup_root = fs::canonicalize(base.join("runtime/db-backup"))?;
    let lock_path = fs::canonicalize(state_dir.join("server-owner.sqlite"))?;
    let protected = protected_files(base, state_dir, &runtime.join("service-state.json"))?;
    let files = ["", "-wal", "-shm"].map(|suffix| {
        let source = backup.join(format!("database{suffix}"));
        let target = with_suffix(&database, suffix);
        if target == lock_path || target.starts_with(&runtime) || target.starts_with(&backup_root) {
            return Err(io::Error::other(
                "A database file points into service metadata",
            ));
        }
        let source_id = regular_file(&source, suffix.is_empty())?;
        let target_id = regular_file(&target, false)?;
        let alias = with_suffix(&original, suffix);
        let alias = if !suffix.is_empty() && alias != target {
            // A symlink scheduled for removal could be part of the main database path.
            regular_file(&alias, false)?;
            Some(alias)
        } else {
            None
        };
        Ok(RestoreFile {
            source,
            source_id,
            target,
            target_id,
            alias,
        })
    });
    let files = files.into_iter().collect::<io::Result<Vec<_>>>()?;
    for (index, file) in files.iter().enumerate() {
        if files.iter().enumerate().any(|(other_index, other)| {
            (other_index != index
                && (file.target == other.target
                    || file.alias.as_ref() == Some(&other.target)
                    || (file.target_id.is_some() && file.target_id == other.target_id)))
                || (file.target_id.is_some() && file.target_id == other.source_id)
        }) || protected.contains(&file.target_id)
            || protected.contains(&file.source_id)
        {
            return Err(io::Error::other(
                "Database files resolve to overlapping paths",
            ));
        }
    }
    Ok(files)
}

pub(super) fn commit_trial(
    base: &Path,
    pending: &PendingUpdate,
    _selection: selection_lock::Lease,
) -> Result<bool> {
    let state_path = base.join("runtime/service-state.json");
    if read_selection(base)?
        .as_ref()
        .and_then(|state| state.pending.as_ref())
        != Some(pending)
        || pending.restore_pending(base)?
    {
        return Ok(false);
    }
    publish_outcome(&state_path, pending, "committed", None).map_err(|error| error.to_string())?;
    Ok(true)
}

fn publish_outcome(
    state_path: &Path,
    pending: &PendingUpdate,
    status: &str,
    reason: Option<&str>,
) -> io::Result<()> {
    let mut state: Value = serde_json::from_slice(&fs::read(state_path)?)?;
    let mut update = json!({
        "id": pending.id,
        "fromVersion": pending.from_version,
        "targetVersion": pending.target_version,
        "status": status,
    });
    if let Some(reason) = reason {
        update["reason"] = reason.into();
    }
    if status == "pending" {
        update["dbPath"] = json!(pending.database);
        if state["protocol"] == 2 {
            state["protocol"] = 3.into();
        }
    }
    if status == "committed" {
        state["activeVersion"] = pending.target_version.as_str().into();
    }
    state["update"] = update;
    write_install_file(state_path, &serde_json::to_vec_pretty(&state)?).map_err(io::Error::other)
}

pub(super) fn publish_pending(state_path: &Path, pending: &PendingUpdate) -> Result<()> {
    publish_outcome(state_path, pending, "pending", None).map_err(|error| error.to_string())
}

fn try_own_home(state_dir: &Path) -> io::Result<Option<rusqlite::Connection>> {
    match crate::serve::ownership(state_dir) {
        Ok(_) if crate::ownership::legacy_owner_running(state_dir) => Ok(None),
        Ok(owner) => Ok(Some(owner)),
        Err(error) if error.is::<crate::serve::StateDirOwned>() => Ok(None),
        Err(error) => Err(io::Error::other(error.to_string())),
    }
}

fn home_database(state_dir: &Path, pending: &PendingUpdate) -> io::Result<(PathBuf, PathBuf)> {
    let home = std::path::absolute(state_dir.join("statev2.sqlite"))?;
    let database = resolve_database(&pending.database)?;
    let original = canonical_parent(&pending.database)?;
    if database != resolve_database(&home)?
        || (original != database && original != canonical_parent(&home)?)
    {
        return Err(io::Error::other(
            "The staged database does not serve this T3 home",
        ));
    }
    Ok((database, original))
}

fn protected_files(
    base: &Path,
    state_dir: &Path,
    state_path: &Path,
) -> io::Result<[Option<(u64, u128)>; 3]> {
    Ok([
        regular_file(
            &fs::canonicalize(state_dir.join("server-owner.sqlite"))?,
            true,
        )?,
        regular_file(&crate::ownership::serving_lock_path(base), true)?,
        regular_file(state_path, true)?,
    ])
}

fn resolve_database(path: &Path) -> io::Result<PathBuf> {
    if !path.is_absolute() {
        return Err(io::Error::other(
            "The staged database path must be absolute",
        ));
    }
    canonical_parent(&database_target(path)?)
}

fn canonical_parent(path: &Path) -> io::Result<PathBuf> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("Missing database directory"))?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("Missing database filename"))?;
    Ok(fs::canonicalize(parent)?.join(name))
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn regular_file(path: &Path, required: bool) -> io::Result<Option<(u64, u128)>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                // Closing a descriptor for a SQLite lock file can release this process's locks.
                Ok(Some((metadata.dev(), u128::from(metadata.ino()))))
            }
            #[cfg(windows)]
            selection_lock::file_identity(&fs::File::open(path)?).map(Some)
        }
        Ok(_) => Err(io::Error::other(format!(
            "{} is not a regular file",
            path.display()
        ))),
        Err(error) if !required && error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io::Error::new(
            error.kind(),
            format!("{}: {error}", path.display()),
        )),
    }
}

fn remove_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    // A previous attempt may have unlinked the file without syncing the directory.
    sync_parent(path).map_err(io::Error::other)
}
