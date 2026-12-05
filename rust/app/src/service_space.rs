use std::{
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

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
