use rusqlite::{Connection, params};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
};
use uuid::Uuid;

const MAX_FILE_BYTES: u64 = 50 * 1024 * 1024;
const PART_PREFIX: &str = "native-upload-";

#[derive(Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DeliveredFile {
    pub id: String,
    pub name: String,
    pub size_bytes: u64,
}

#[cfg(target_os = "linux")]
pub(crate) fn opened_path(file: &fs::File) -> io::Result<PathBuf> {
    use std::os::fd::AsRawFd;
    fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(crate) fn opened_path(_: &fs::File) -> io::Result<PathBuf> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

#[cfg(target_os = "macos")]
pub(crate) fn opened_path(file: &fs::File) -> io::Result<PathBuf> {
    use std::os::{fd::AsRawFd, unix::ffi::OsStrExt};
    let mut path = [0; libc::PATH_MAX as usize];
    // F_GETPATH writes the path of the open descriptor into a PATH_MAX buffer.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, path.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let len = path
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(path.len());
    Ok(std::ffi::OsStr::from_bytes(&path[..len]).into())
}

#[cfg(windows)]
pub(crate) fn opened_path(file: &fs::File) -> io::Result<PathBuf> {
    use std::os::windows::{ffi::OsStringExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;
    let mut path = vec![0; 32768];
    // The handle stays open and the buffer is writable for the supplied length.
    let len = unsafe {
        GetFinalPathNameByHandleW(
            file.as_raw_handle(),
            path.as_mut_ptr(),
            path.len() as u32,
            0,
        )
    } as usize;
    match len {
        0 => Err(io::Error::last_os_error()),
        len if len >= path.len() => Err(io::Error::other("Workspace file path is too long")),
        len => Ok(std::ffi::OsString::from_wide(&path[..len]).into()),
    }
}

pub(crate) fn deliver(
    dir: &Path,
    workspace: &Path,
    run: &str,
    relative: &str,
) -> Result<DeliveredFile, String> {
    let path = Path::new(relative);
    if relative.len() > 4096
        || path
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err("Use a relative file path inside the run workspace".into());
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.chars().any(char::is_control))
        .map(str::trim)
        .filter(|name| !name.is_empty() && name.encode_utf16().count() <= 255)
        .map(str::to_owned)
        .ok_or("Invalid delivered filename")?;
    let read = || -> io::Result<Vec<u8>> {
        let workspace = fs::canonicalize(workspace)?;
        let source = fs::canonicalize(workspace.join(path))?;
        if !source.starts_with(&workspace) || !fs::metadata(&source)?.is_file() {
            return Err(io::Error::other(
                "Expected a regular file inside the workspace",
            ));
        }
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NONBLOCK);
        }
        let file = options.open(source)?;
        if !opened_path(&file)?.starts_with(&workspace) || !file.metadata()?.is_file() {
            return Err(io::Error::other(
                "Expected a regular file inside the workspace",
            ));
        }
        let mut bytes = Vec::new();
        file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    let bytes = read().map_err(|_| "Could not read a regular file inside the run workspace")?;
    let size_bytes = bytes.len() as u64;
    if !(1..=MAX_FILE_BYTES).contains(&size_bytes) {
        return Err("Delivered files must be between 1 byte and 50 MiB".into());
    }
    let suffix = name
        .rsplit_once('.')
        .filter(|(stem, _)| !stem.is_empty())
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .filter(|ext| {
            (1..=10).contains(&ext.len())
                && ext != "part"
                && ext
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
        .unwrap_or_else(|| "bin".into());
    let mut hash = Sha256::new();
    hash.update(serde_json::json!([run, relative]).to_string());
    hash.update(&bytes);
    let uuid = Uuid::from_bytes(hash.finalize()[..16].try_into().unwrap());
    let id = format!("delivered-{uuid}-{suffix}");
    let write = || -> io::Result<()> {
        let root = dir.join("attachments");
        fs::create_dir_all(&root)?;
        let mut staged = tempfile::Builder::new()
            .prefix(PART_PREFIX)
            .suffix(".part")
            .tempfile_in(&root)?;
        staged.write_all(&bytes)?;
        staged.as_file().sync_all()?;
        staged.persist(root.join(format!("{id}.{suffix}")))?;
        Ok(())
    };
    write().map_err(|_| "Could not store the delivered file")?;
    Ok(DeliveredFile {
        id,
        name,
        size_bytes,
    })
}

pub(crate) fn index(dir: &Path) -> rusqlite::Result<Connection> {
    let db = Connection::open(dir.join("delivered-files.sqlite"))?;
    db.busy_timeout(std::time::Duration::from_secs(5))?;
    db.execute_batch(
        "PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;
        PRAGMA temp_store = MEMORY;
        CREATE TABLE IF NOT EXISTS delivered_files (
        id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, run_id TEXT NOT NULL,
        run_ordinal INTEGER NOT NULL, name TEXT NOT NULL, size_bytes INTEGER NOT NULL
    ); CREATE INDEX IF NOT EXISTS delivered_files_thread ON delivered_files(thread_id);",
    )?;
    Ok(db)
}

pub(crate) fn record(
    dir: &Path,
    thread: &str,
    run: &str,
    ordinal: i64,
    file: &DeliveredFile,
) -> rusqlite::Result<()> {
    index(dir)?.execute(
        "INSERT OR IGNORE INTO delivered_files VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            file.id,
            thread,
            run,
            ordinal,
            file.name,
            file.size_bytes as i64
        ],
    )?;
    Ok(())
}

pub(crate) fn present(
    dir: &Path,
    run: &str,
    expected_thread: Option<&str>,
    args: &Value,
) -> Result<Value, String> {
    use rusqlite::OpenFlags;
    let relative = args["path"]
        .as_str()
        .ok_or("A workspace-relative path is required")?;
    let db =
        Connection::open_with_flags(dir.join("statev2.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|_| "Could not read the active run")?;
    let (thread, ordinal, workspace): (String, i64, String) = db.query_row(
        "SELECT r.thread_id, r.ordinal, coalesce(json_extract(t.payload_json,'$.worktreePath'),p.workspace_root)
         FROM orchestration_v2_projection_runs r
         JOIN orchestration_v2_projection_threads t ON t.thread_id=r.thread_id
         JOIN projection_projects p ON p.project_id=t.project_id
         WHERE r.run_id=?1 AND r.status='running' AND t.archived_at IS NULL AND t.deleted_at IS NULL
           AND p.archived_at IS NULL AND p.deleted_at IS NULL",
        [run], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).map_err(|_| "Files can only be delivered from an active run")?;
    if expected_thread.is_some_and(|expected| expected != thread) {
        return Err("Files can only be delivered from the caller's turn".into());
    }
    let file = deliver(dir, Path::new(&workspace), run, relative)?;
    record(dir, &thread, run, ordinal, &file)
        .map_err(|_| "Could not register the delivered file")?;
    Ok(json!(file))
}
