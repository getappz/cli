use super::{MAX_FILE_BYTES, PART_PREFIX, attachment_name, file_extension};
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

#[derive(Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DeliveredFile {
    pub id: String,
    pub name: String,
    pub size_bytes: u64,
}

#[cfg(target_os = "linux")]
fn opened_path(file: &fs::File) -> io::Result<PathBuf> {
    use std::os::fd::AsRawFd;
    fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn opened_path(_: &fs::File) -> io::Result<PathBuf> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

#[cfg(target_os = "macos")]
fn opened_path(file: &fs::File) -> io::Result<PathBuf> {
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
fn opened_path(file: &fs::File) -> io::Result<PathBuf> {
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
        .and_then(|name| attachment_name(name, true, ""))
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
    let suffix = file_extension(&name);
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
        "CREATE TABLE IF NOT EXISTS delivered_files (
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

pub(in crate::serve) fn list(
    authority: &crate::serve::auth::Authority,
    session: &str,
    thread: &str,
) -> rusqlite::Result<Value> {
    let db = index(authority.dir())?;
    let mut query = db.prepare("SELECT id, run_id, run_ordinal, name, size_bytes FROM delivered_files WHERE thread_id=?1 ORDER BY run_ordinal DESC, rowid DESC LIMIT 200")?;
    let rows = query.query_map([thread], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, i64>(4)?,
        ))
    })?;
    let mut files = Vec::new();
    for row in rows {
        let (id, run, ordinal, name, size) = row?;
        let signed = super::issue_view(
            authority,
            session,
            &json!({"attachmentId":id,"fileName":name}),
        );
        files.push(json!({"id":id,"runId":run,"runOrdinal":ordinal,"name":name,"sizeBytes":size,"downloadUrl":signed.and_then(|url| url.get("relativeUrl").cloned())}));
    }
    Ok(json!({"files":files}))
}

fn present(dir: &Path, run: &str, args: &Value) -> Result<Value, String> {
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
    let file = deliver(dir, Path::new(&workspace), run, relative)?;
    record(dir, &thread, run, ordinal, &file)
        .map_err(|_| "Could not register the delivered file")?;
    Ok(json!(file))
}

pub(crate) fn run(dir: &Path, run: &str) -> io::Result<()> {
    use std::io::BufRead;
    let mut output = io::stdout().lock();
    let mut input = io::stdin().lock();
    loop {
        let mut line = String::new();
        if (&mut input).take(65537).read_line(&mut line)? == 0 {
            return Ok(());
        }
        if line.len() > 65536 {
            return Err(io::Error::other("MCP message is too large"));
        }
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(id) = message.get("id") else {
            continue;
        };
        let result = match message["method"].as_str() {
            Some("initialize") => {
                json!({"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"T3 Delivered Files","version":env!("CARGO_PKG_VERSION")}}})
            }
            Some("ping") => json!({"result":{}}),
            Some("tools/list") => {
                json!({"result":{"tools":[{"name":"present_files","description":"Deliver a finished file from the current workspace to the user as a downloadable result.","inputSchema":{"type":"object","properties":{"path":{"type":"string","description":"Workspace-relative path to the finished file"}},"required":["path"]}}]}})
            }
            Some("tools/call") if message["params"]["name"] == "present_files" => {
                match present(dir, run, &message["params"]["arguments"]) {
                    Ok(file) => {
                        json!({"result":{"structuredContent":file,"content":[{"type":"text","text":"File delivered."}]}})
                    }
                    Err(error) => {
                        json!({"result":{"isError":true,"content":[{"type":"text","text":error}]}})
                    }
                }
            }
            _ => json!({"error":{"code":-32601,"message":"Method not found"}}),
        };
        let mut reply = json!({"jsonrpc":"2.0","id":id});
        reply
            .as_object_mut()
            .unwrap()
            .extend(result.as_object().unwrap().clone());
        writeln!(output, "{reply}")?;
        output.flush()?;
    }
}
