use std::{
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ReclaimShortfall {
    pub(crate) directory: PathBuf,
    pub(crate) needed: u64,
    pub(crate) available: u64,
}

fn reclaim_space_shortfall_with(
    database_directory: &Path,
    temp_directory: &Path,
    live_bytes: u64,
    probe: impl Fn(&Path) -> io::Result<(u64, u64)>,
) -> io::Result<Option<ReclaimShortfall>> {
    let (database_volume, database_free) = probe(database_directory)?;
    let (temp_volume, temp_free) = probe(temp_directory)?;
    // VACUUM writes a temporary copy of the live pages and then writes them to the WAL.
    let copy_bytes = live_bytes.saturating_add(live_bytes.div_ceil(10));
    let shortfall = |directory: &Path, needed, available| {
        (available < needed).then(|| ReclaimShortfall {
            directory: directory.to_owned(),
            needed,
            available,
        })
    };
    if database_volume == temp_volume {
        return Ok(shortfall(
            database_directory,
            copy_bytes.saturating_mul(2),
            database_free,
        ));
    }
    Ok(shortfall(database_directory, copy_bytes, database_free)
        .or_else(|| shortfall(temp_directory, copy_bytes, temp_free)))
}

pub(crate) fn reclaim_space_shortfall(
    database: &Path,
    live_bytes: u64,
) -> io::Result<Option<ReclaimShortfall>> {
    let target = database
        .is_symlink()
        .then(|| database_target(database))
        .transpose()?;
    let database = target.as_deref().unwrap_or(database);
    let directory = database
        .parent()
        .ok_or_else(|| io::Error::other("Missing database directory"))?;
    reclaim_space_shortfall_with(directory, &sqlite_temp_directory(), live_bytes, |path| {
        Ok((volume_id(path)?, available_bytes(path)?))
    })
}

#[cfg(unix)]
fn sqlite_temp_directory() -> PathBuf {
    use std::os::unix::ffi::OsStrExt;

    // SQLite skips directories it cannot write to and search, in this order.
    ["SQLITE_TMPDIR", "TMPDIR"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
        .chain(
            ["/var/tmp", "/usr/tmp", "/tmp"]
                .into_iter()
                .map(PathBuf::from),
        )
        .find(|path| {
            path.is_dir()
                && std::ffi::CString::new(path.as_os_str().as_bytes()).is_ok_and(|path| unsafe {
                    libc::access(path.as_ptr(), libc::W_OK | libc::X_OK) == 0
                })
        })
        .unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(windows)]
fn sqlite_temp_directory() -> PathBuf {
    std::env::temp_dir()
}

#[cfg(unix)]
fn volume_id(path: &Path) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    Ok(fs::metadata(path)?.dev())
}

#[cfg(windows)]
fn volume_id(path: &Path) -> io::Result<u64> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;

    let directory = fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    super::selection_lock::file_identity(&directory).map(|(volume, _)| volume)
}

pub(super) const MINIMUM: u64 = 64 * 1024 * 1024;

pub(super) fn blocker(base: &Path, database: Option<&Path>) -> Option<u64> {
    let base = std::path::absolute(base).ok()?;
    let database = database
        .and_then(|path| std::path::absolute(path).ok())
        .unwrap_or_else(|| base.join("userdata/statev2.sqlite"));
    blocker_with(&base, &database, available_bytes)
}

pub(super) async fn wait_for_space(base: &Path, database: Option<&Path>) {
    loop {
        tokio::time::sleep(Duration::from_secs(30)).await;
        if blocker(base, database).is_none() {
            return;
        }
    }
}

fn blocker_with(
    base: &Path,
    database: &Path,
    free_bytes: impl Fn(&Path) -> io::Result<u64>,
) -> Option<u64> {
    let target = database_target(database).unwrap_or_else(|_| database.to_path_buf());
    [
        nearest_available(base, &free_bytes),
        target
            .parent()
            .and_then(|dir| nearest_available(dir, &free_bytes)),
    ]
    .into_iter()
    .flatten()
    .min()
    .filter(|&available| available < MINIMUM)
}

fn nearest_available(
    mut directory: &Path,
    free_bytes: &impl Fn(&Path) -> io::Result<u64>,
) -> Option<u64> {
    loop {
        match free_bytes(directory) {
            Ok(bytes) => return Some(bytes),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                directory = directory.parent()?;
            }
            Err(_) => return None,
        }
    }
}

pub(super) fn database_target(database: &Path) -> io::Result<PathBuf> {
    let mut target = database.to_path_buf();
    for _ in 0..40 {
        match fs::canonicalize(&target) {
            Ok(path) => return Ok(path),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        match fs::read_link(&target) {
            Ok(link) if link.is_absolute() => target = link,
            Ok(link) => {
                let parent = target
                    .parent()
                    .ok_or_else(|| io::Error::other("Missing database directory"))?;
                // Resolve the directory before joining a relative symlink target containing `..`.
                target = fs::canonicalize(parent)?.join(link);
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::InvalidInput | io::ErrorKind::NotFound
                ) =>
            {
                return Ok(target);
            }
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::other("Too many database symlinks"))
}

#[cfg(unix)]
pub(super) fn available_bytes(directory: &Path) -> io::Result<u64> {
    use std::os::unix::ffi::OsStrExt;

    let path = std::ffi::CString::new(directory.as_os_str().as_bytes())?;
    let mut statistics = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::statvfs(path.as_ptr(), statistics.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let statistics = unsafe { statistics.assume_init() };
    Ok((statistics.f_bavail as u64).saturating_mul(statistics.f_frsize as u64))
}

#[cfg(windows)]
pub(super) fn available_bytes(directory: &Path) -> io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let mut path: Vec<_> = directory.as_os_str().encode_wide().collect();
    if path.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    if !path.ends_with(&[u16::from(b'\\')]) && !path.ends_with(&[u16::from(b'/')]) {
        path.push(u16::from(b'\\'));
    }
    path.push(0);
    let mut available = 0;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            path.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(available)
}

#[cfg(test)]
mod tests {
    use super::*;

    const REQUIRED: u64 = 67_108_864;

    #[test]
    fn reclaim_space_checks_both_sqlite_copies() {
        let database = Path::new("database");
        let temp = Path::new("temp");
        // Eleven live bytes need thirteen bytes for a copy after rounding the margin up.
        for (database_volume, temp_volume, expected) in [
            ((1, 25), (1, 25), Some((database, 26, 25))),
            ((1, 26), (1, 26), None),
            ((1, 12), (2, 100), Some((database, 13, 12))),
            ((1, 100), (2, 12), Some((temp, 13, 12))),
            ((1, 13), (2, 13), None),
        ] {
            let result = reclaim_space_shortfall_with(database, temp, 11, |path| {
                Ok(if path == database {
                    database_volume
                } else {
                    temp_volume
                })
            })
            .unwrap();
            assert_eq!(
                result,
                expected.map(|(directory, needed, available)| ReclaimShortfall {
                    directory: directory.to_owned(),
                    needed,
                    available,
                })
            );
        }
    }

    #[test]
    fn reclaim_space_probes_the_real_database_and_temp_volumes() {
        let home = tempfile::tempdir().unwrap();
        let database = home.path().join("statev2.sqlite");
        assert!(reclaim_space_shortfall(&database, 0).unwrap().is_none());
        let shortfall = reclaim_space_shortfall(&database, u64::MAX)
            .unwrap()
            .unwrap();
        assert_eq!(shortfall.directory, home.path());
        assert_eq!(shortfall.needed, u64::MAX);
    }

    #[test]
    fn checks_both_volumes_and_allows_exactly_the_required_bytes() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let database_dir = root.path().join("database");
        let database = database_dir.join("statev2.sqlite");
        let probe = |home_free, database_free| {
            blocker_with(&home, &database, |directory| {
                if directory == home {
                    Ok(home_free)
                } else {
                    assert_eq!(directory, database_dir);
                    Ok(database_free)
                }
            })
        };
        assert_eq!(probe(REQUIRED, REQUIRED - 1), Some(REQUIRED - 1));
        assert_eq!(probe(0, REQUIRED), Some(0));
        assert_eq!(probe(REQUIRED, REQUIRED), None);
    }

    #[test]
    fn falls_back_only_when_a_directory_is_missing() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let volume = root.path().join("volume");
        let directory = volume.join("missing");
        let database = directory.join("statev2.sqlite");
        let probe = |error| {
            blocker_with(&home, &database, |path| {
                if path == home {
                    Ok(REQUIRED)
                } else if path == directory {
                    Err(io::Error::from(error))
                } else {
                    assert_eq!(path, volume);
                    Ok(10)
                }
            })
        };
        assert_eq!(probe(io::ErrorKind::NotFound), Some(10));
        assert_eq!(probe(io::ErrorKind::PermissionDenied), None);
    }

    #[test]
    fn native_probe_reads_an_existing_directory_and_reports_a_missing_one() {
        let root = tempfile::tempdir().unwrap();
        available_bytes(root.path()).unwrap();
        assert_eq!(
            available_bytes(&root.path().join("missing"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound,
        );
    }

    #[cfg(unix)]
    #[test]
    fn follows_a_database_symlink_when_its_target_file_is_missing() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let volume = root.path().join("volume");
        std::fs::create_dir(&home).unwrap();
        std::fs::create_dir(&volume).unwrap();
        let database = home.join("statev2.sqlite");
        std::os::unix::fs::symlink("../volume/statev2.sqlite", &database).unwrap();
        assert_eq!(
            blocker_with(&home, &database, |path| {
                if path == home {
                    Ok(REQUIRED)
                } else if path == home.join("../volume") || path == volume {
                    Ok(5)
                } else {
                    panic!("unexpected probe: {}", path.display());
                }
            }),
            Some(5)
        );
    }
}
