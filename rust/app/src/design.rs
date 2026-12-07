use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};

pub(crate) const PATH: &str = "/api/projects/design";
pub(crate) const CONTEXT_FILE_LIMIT: u64 = 64 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct DesignSelection {
    pub design_file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub components_file: Option<String>,
}

pub(crate) fn scopes(action: &str) -> &'static [&'static str] {
    match action {
        "status" => &["orchestration:read"],
        "import" => &["orchestration:operate", "filesystem:write"],
        _ => &["orchestration:operate"],
    }
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

#[cfg(unix)]
fn open_relative(root: &Path, relative: &Path) -> std::io::Result<fs::File> {
    use std::{
        ffi::CString,
        os::{
            fd::{AsRawFd, FromRawFd},
            unix::ffi::OsStrExt,
        },
    };
    let mut current = fs::File::open(root)?;
    let mut parts = relative.components().peekable();
    while let Some(part) = parts.next() {
        let name = CString::new(part.as_os_str().as_bytes())?;
        let mut flags = libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC | libc::O_RDONLY;
        if parts.peek().is_some() {
            flags |= libc::O_DIRECTORY;
        }
        // Each lookup is anchored to the previously opened directory.
        let fd = unsafe { libc::openat(current.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        current = unsafe { fs::File::from_raw_fd(fd) };
    }
    Ok(current)
}

#[cfg(windows)]
fn open_relative(root: &Path, relative: &Path) -> std::io::Result<fs::File> {
    use std::os::windows::{ffi::OsStringExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;
    let file = fs::File::open(root.join(relative))?;
    let mut buf = vec![0u16; 32768];
    let n = unsafe {
        GetFinalPathNameByHandleW(
            file.as_raw_handle().cast(),
            buf.as_mut_ptr(),
            buf.len() as u32,
            0,
        )
    } as usize;
    if n == 0 {
        return Err(std::io::Error::last_os_error());
    }
    if n >= buf.len() || !PathBuf::from(std::ffi::OsString::from_wide(&buf[..n])).starts_with(root)
    {
        return Err(std::io::Error::other("file escapes workspace"));
    }
    Ok(file)
}

pub(crate) fn read_file(workspace: &Path, relative: &str, limit: u64) -> Result<String, String> {
    if relative.contains([':', '\0'])
        || relative
            .split(['/', '\\'])
            .any(|p| p.is_empty() || p == "..")
    {
        return Err(format!(
            "Expected a workspace-relative file path: {relative}"
        ));
    }
    let root = workspace.canonicalize().map_err(err)?;
    let path = root
        .join(relative.replace('\\', "/"))
        .canonicalize()
        .map_err(|e| format!("{relative}: {e}"))?;
    let inner = path
        .strip_prefix(&root)
        .map_err(|_| format!("{relative} escapes workspace"))?;
    let file = open_relative(&root, inner).map_err(|e| format!("{relative}: {e}"))?;
    let metadata = file.metadata().map_err(err)?;
    if !metadata.is_file() || metadata.len() > limit {
        return Err(format!(
            "{relative} must be a regular file under {limit} bytes"
        ));
    }
    let mut text = String::new();
    file.take(limit + 1)
        .read_to_string(&mut text)
        .map_err(|e| format!("{relative}: {e}"))?;
    if text.len() as u64 > limit {
        return Err(format!("{relative} exceeds {limit} bytes"));
    }
    Ok(text)
}

impl DesignSelection {
    pub(crate) fn context(&self, workspace: &Path) -> Result<String, String> {
        let mut text = String::from(
            "Follow the project design system. Prefer existing components and tokens before adding variants.\n",
        );
        for path in [
            Some(&self.design_file),
            self.tokens_file.as_ref(),
            self.components_file.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            text.push_str(&format!(
                "\n## {path}\n{}\n",
                read_file(workspace, path, CONTEXT_FILE_LIMIT)?
            ));
        }
        Ok(text)
    }
}

pub(crate) fn selection(dir: &Path, project_id: &str) -> Result<Option<DesignSelection>, String> {
    let path = dir.join("project-design.sqlite");
    if !path.try_exists().map_err(err)? {
        return Ok(None);
    }
    let db = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(err)?;
    let exists: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='design_selections')",
            [],
            |r| r.get(0),
        )
        .map_err(err)?;
    if !exists {
        return Ok(None);
    }
    let raw: Option<String> = db
        .query_row(
            "SELECT selection FROM design_selections WHERE project_id=?1",
            [project_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(err)?;
    raw.map(|v| serde_json::from_str(&v).map_err(err))
        .transpose()
}

pub(crate) fn apply(dir: &Path, main: &Connection, payload: &Value) -> Result<Value, String> {
    let id = payload["projectId"].as_str().ok_or("Missing project ID")?;
    let root: String=main.query_row("SELECT workspace_root FROM projection_projects WHERE project_id=?1 AND deleted_at IS NULL",[id],|r|r.get(0)).optional().map_err(err)?.ok_or("Unknown project")?;
    let root = PathBuf::from(root);
    let selected = match payload["action"].as_str() {
        Some("status") => return Ok(json!({"selection":selection(dir,id)?})),
        Some("import") => {
            return crate::design_import::import(
                &root,
                payload["sourceFile"].as_str().ok_or("Missing sourceFile")?,
            );
        }
        Some("select") => {
            let selected: DesignSelection =
                serde_json::from_value(payload["selection"].clone()).map_err(err)?;
            selected.context(&root)?;
            Some(selected)
        }
        Some("clear") => None,
        _ => return Err("Unknown design action".into()),
    };
    let mut db = Connection::open(dir.join("project-design.sqlite")).map_err(err)?;
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(err)?;
    tx.execute_batch("CREATE TABLE IF NOT EXISTS design_selections(project_id TEXT PRIMARY KEY, selection TEXT NOT NULL)").map_err(err)?;
    if let Some(value) = &selected {
        tx.execute("INSERT INTO design_selections VALUES (?1,?2) ON CONFLICT(project_id) DO UPDATE SET selection=excluded.selection",params![id,serde_json::to_string(value).map_err(err)?]).map_err(err)?;
    } else {
        tx.execute("DELETE FROM design_selections WHERE project_id=?1", [id])
            .map_err(err)?;
    }
    tx.commit().map_err(err)?;
    Ok(json!({"selection":selected}))
}
