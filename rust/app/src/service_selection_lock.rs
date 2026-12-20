#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::{
    fs, io,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

pub(super) struct Lease {
    directory: PathBuf,
    owner: String,
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Ok(true) = plain_directory(&self.directory) {
            let _ = fs::remove_file(self.directory.join(&self.owner));
            let _ = fs::remove_dir(&self.directory);
        }
    }
}

pub(super) fn acquire(selection: &Path) -> io::Result<Lease> {
    acquire_for(selection, Duration::from_secs(30))
}

pub(super) fn try_acquire(selection: &Path) -> io::Result<Option<Lease>> {
    match acquire_for(selection, Duration::ZERO) {
        Ok(lease) => Ok(Some(lease)),
        Err(error) if error.kind() == io::ErrorKind::TimedOut => Ok(None),
        Err(error) => Err(error),
    }
}

fn acquire_for(selection: &Path, wait: Duration) -> io::Result<Lease> {
    let parent = selection.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let mut directories = fs::DirBuilder::new();
    #[cfg(unix)]
    directories.mode(0o700);
    directories.recursive(true).create(parent)?;
    directories.recursive(false);

    let lock = appended(selection, ".selection-lock");
    let boot = boot_epoch();
    let boot_tag = boot.map_or_else(|| "unknown".into(), |epoch| epoch.to_string());
    let owner = format!("{}.{boot_tag}.{}", std::process::id(), uuid::Uuid::new_v4());
    let candidate = appended(&lock, &format!(".{owner}"));
    directories.create(&candidate)?;
    let mut lease = Lease {
        directory: candidate,
        owner,
    };
    let mut owner_file = fs::OpenOptions::new();
    #[cfg(unix)]
    owner_file.mode(0o600);
    owner_file
        .write(true)
        .create_new(true)
        .open(lease.directory.join(&lease.owner))?;

    let deadline = Instant::now() + wait;
    loop {
        // Publish the populated directory atomically. Node uses the same directory and owner.
        match fs::rename(&lease.directory, &lock) {
            Ok(()) => {
                lease.directory = lock;
                return Ok(lease);
            }
            // Windows also denies inspecting a lock its owner is still removing.
            Err(error) if contended(&error) => match reap_stale_owner(&lock, boot) {
                Err(error) if !contended(&error) => return Err(error),
                _ => {}
            },
            Err(error) => return Err(error),
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "Service selection is locked at {}. Retry when the other operation finishes.",
                    lock.display(),
                ),
            ));
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn appended(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn plain_directory(path: &Path) -> io::Result<bool> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    #[cfg(windows)]
    let redirected = {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    };
    #[cfg(not(windows))]
    let redirected = metadata.file_type().is_symlink();
    if redirected || !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "Invalid service selection lock directory at {}.",
                path.display(),
            ),
        ));
    }
    Ok(true)
}

fn contended(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::AlreadyExists | io::ErrorKind::DirectoryNotEmpty
    ) || (cfg!(windows) && matches!(error.raw_os_error(), Some(5 | 32 | 33)))
}

fn reap_stale_owner(lock: &Path, boot: Option<i64>) -> io::Result<()> {
    if !plain_directory(lock)? {
        return Ok(());
    }
    let mut entries = match fs::read_dir(lock) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if let Some(owner) = entries.next().transpose()? {
        if entries.next().transpose()?.is_some() {
            return Ok(());
        }
        let name = owner.file_name();
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "Invalid service selection lock owner at {}.",
                    lock.display(),
                ),
            )
        };
        let mut parts = name.to_str().ok_or_else(invalid)?.split('.');
        let pid = parts
            .next()
            .and_then(|text| text.parse::<u32>().ok())
            .filter(|&pid| pid > 0 && pid <= i32::MAX as u32)
            .ok_or_else(invalid)?;
        let old_boot = parts.next().and_then(|text| text.parse::<i64>().ok());
        let from_earlier_boot = boot
            .zip(old_boot)
            .is_some_and(|(current, old)| current.abs_diff(old) > 60);
        if !from_earlier_boot && process_alive(pid)? {
            return Ok(());
        }
        // Remove only the observed owner's entry, even if another process reclaims it first.
        if plain_directory(lock)? {
            match fs::remove_file(lock.join(name)) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }
    drop(entries);
    match fs::remove_dir(lock) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound || contended(&error) => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn process_alive(pid: u32) -> io::Result<bool> {
    if unsafe { libc::kill(pid as libc::pid_t, 0) } == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ESRCH) => Ok(false),
        Some(libc::EPERM) => Ok(true),
        _ => Err(error),
    }
}

#[cfg(windows)]
fn process_alive(pid: u32) -> io::Result<bool> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };

    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        let error = io::Error::last_os_error();
        return match error.raw_os_error().map(|code| code as u32) {
            Some(ERROR_ACCESS_DENIED) => Ok(true),
            Some(ERROR_INVALID_PARAMETER) => Ok(false),
            _ => Err(error),
        };
    }
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
    match unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) } {
        WAIT_TIMEOUT => Ok(true),
        WAIT_OBJECT_0 => Ok(false),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(any(target_os = "linux", windows))]
fn epoch_from_uptime(uptime: Duration) -> Option<i64> {
    let boot = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .checked_sub(uptime)?;
    i64::try_from(boot.as_secs())
        .ok()?
        .checked_add(i64::from(boot.subsec_millis() >= 500))
}

#[cfg(target_os = "linux")]
fn boot_epoch() -> Option<i64> {
    let mut uptime = std::mem::MaybeUninit::<libc::timespec>::uninit();
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, uptime.as_mut_ptr()) } != 0 {
        return None;
    }
    let uptime = unsafe { uptime.assume_init() };
    epoch_from_uptime(Duration::new(
        uptime.tv_sec.try_into().ok()?,
        uptime.tv_nsec.try_into().ok()?,
    ))
}

#[cfg(target_os = "macos")]
fn boot_epoch() -> Option<i64> {
    let mut boot = std::mem::MaybeUninit::<libc::timeval>::uninit();
    let mut len = std::mem::size_of::<libc::timeval>();
    let mut name = [libc::CTL_KERN, libc::KERN_BOOTTIME];
    if unsafe {
        libc::sysctl(
            name.as_mut_ptr(),
            2,
            boot.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    } != 0
        || len != std::mem::size_of::<libc::timeval>()
    {
        return None;
    }
    let boot = unsafe { boot.assume_init() };
    boot.tv_sec.checked_add(i64::from(boot.tv_usec >= 500_000))
}

#[cfg(windows)]
fn boot_epoch() -> Option<i64> {
    use windows_sys::Win32::System::SystemInformation::GetTickCount64;
    epoch_from_uptime(Duration::from_millis(unsafe { GetTickCount64() }))
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn boot_epoch() -> Option<i64> {
    None
}

pub(super) struct PublishedSelection {
    identity: (u64, u128),
    #[cfg(unix)]
    _file: fs::File,
}

impl PublishedSelection {
    pub(super) fn publish(prepared: tempfile::NamedTempFile, path: &Path) -> io::Result<Self> {
        let identity = file_identity(prepared.as_file())?;
        let file = prepared.persist(path).map_err(|error| error.error)?;
        #[cfg(windows)]
        drop(file);
        Ok(Self {
            identity,
            // Keep the original inode allocated through restart, even if a concurrent writer unlinks it.
            #[cfg(unix)]
            _file: file,
        })
    }

    pub(super) fn unchanged(&self, path: &Path, expected: &[u8]) -> io::Result<bool> {
        use std::io::Read;

        let mut file = match fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        if self.identity != file_identity(&file)? {
            return Ok(false);
        }
        let mut contents = Vec::new();
        file.read_to_end(&mut contents)?;
        Ok(contents == expected)
    }
}

#[cfg(unix)]
pub(crate) fn file_identity(file: &fs::File) -> io::Result<(u64, u128)> {
    use std::os::unix::fs::MetadataExt;

    let metadata = file.metadata()?;
    Ok((metadata.dev(), u128::from(metadata.ino())))
}

#[cfg(windows)]
pub(crate) fn file_identity(file: &fs::File) -> io::Result<(u64, u128)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ID_INFO, FileIdInfo, GetFileInformationByHandleEx,
    };

    let mut info = std::mem::MaybeUninit::<FILE_ID_INFO>::uninit();
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            info.as_mut_ptr().cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let info = unsafe { info.assume_init() };
    Ok((
        info.VolumeSerialNumber,
        u128::from_ne_bytes(info.FileId.Identifier),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, io::Write, sync::mpsc, thread, time::Duration};

    #[test]
    fn an_identical_replacement_has_a_different_identity() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("service-state.json");
        let prepare = || {
            let mut file = tempfile::NamedTempFile::new_in(root.path()).unwrap();
            file.write_all(b"same selection").unwrap();
            file
        };
        let first = PublishedSelection::publish(prepare(), &path).unwrap();
        assert!(first.unchanged(&path, b"same selection").unwrap());
        let replacement = PublishedSelection::publish(prepare(), &path).unwrap();
        assert!(!first.unchanged(&path, b"same selection").unwrap());
        assert!(replacement.unchanged(&path, b"same selection").unwrap());
    }

    #[test]
    fn reclaims_a_node_lease_from_an_earlier_boot() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("service-state.json");
        let lock = root.path().join("service-state.json.selection-lock");
        fs::create_dir(&lock).unwrap();
        let old = lock.join(format!(
            "{}.1.00000000-0000-4000-8000-000000000000",
            std::process::id()
        ));
        fs::write(&old, "").unwrap();

        let lease = acquire(&state).unwrap();
        assert!(!old.exists());
        let owners = fs::read_dir(&lock)
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(owners.len(), 1);
        assert!(
            owners[0]
                .file_name()
                .to_string_lossy()
                .starts_with(&format!("{}.", std::process::id()))
        );
        drop(lease);
        assert!(!lock.exists());
    }

    #[test]
    fn contenders_survive_a_release_that_races_their_inspection() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("service-state.json");
        thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..250 {
                        drop(try_acquire(&state).unwrap());
                    }
                });
            }
        });
    }

    #[test]
    fn waits_until_the_current_owner_releases_the_lease() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("service-state.json");
        let first = acquire(&state).unwrap();
        thread::scope(|scope| {
            let (ready_tx, ready_rx) = mpsc::channel();
            let (acquired_tx, acquired_rx) = mpsc::channel();
            let state = &state;
            scope.spawn(move || {
                ready_tx.send(()).unwrap();
                acquired_tx.send(acquire(state)).unwrap();
            });
            ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            let early = acquired_rx.recv_timeout(Duration::from_millis(150));
            drop(first);
            assert!(matches!(early, Err(mpsc::RecvTimeoutError::Timeout)));
            let second = acquired_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .unwrap();
            drop(second);
        });
        assert!(
            !root
                .path()
                .join("service-state.json.selection-lock")
                .exists()
        );
    }
}
