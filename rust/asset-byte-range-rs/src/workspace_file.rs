use napi::{Env, Task, bindgen_prelude::AsyncTask};
use napi_derive::napi;
use std::io::Write;
use std::{
    fs::{File, OpenOptions},
    io::{self, Read},
    path::Path,
};

#[napi(object)]
pub struct WorkspaceRead {
    pub status: String,
    pub text: Option<String>,
    pub size: Option<f64>,
    pub truncated: bool,
    pub message: Option<String>,
}

fn status(value: &str) -> WorkspaceRead {
    WorkspaceRead {
        status: value.into(),
        text: None,
        size: None,
        truncated: false,
        message: None,
    }
}

fn error(operation: &str, e: io::Error) -> WorkspaceRead {
    WorkspaceRead {
        message: Some(e.to_string()),
        ..status(operation)
    }
}

fn read_open(file: &File, limit: u32) -> WorkspaceRead {
    let stat = match file.metadata() {
        Ok(stat) => stat,
        Err(e) => return error("stat", e),
    };
    if !stat.is_file() {
        return status("notFile");
    }
    let length = stat.len().min(u64::from(limit));
    let mut bytes = Vec::with_capacity(length as usize);
    if let Err(e) = file.take(length).read_to_end(&mut bytes) {
        return error("read", e);
    }
    let truncated = stat.len() > length;
    let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
    if bytes.contains(&0) {
        return status("binary");
    }
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => text,
        Err(e) if truncated && e.error_len().is_none() => {
            std::str::from_utf8(&bytes[..e.valid_up_to()]).unwrap()
        }
        Err(_) => return status("binary"),
    };
    WorkspaceRead {
        text: Some(text.into()),
        size: Some(stat.len() as f64),
        truncated,
        ..status("ok")
    }
}

fn close(file: File) -> io::Result<()> {
    #[cfg(windows)]
    let failed = {
        use std::os::windows::io::IntoRawHandle;
        // into_raw_handle transfers ownership to this one close.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(file.into_raw_handle()) == 0 }
    };
    #[cfg(unix)]
    let failed = {
        use std::os::fd::IntoRawFd;
        // Retrying close can close a reused fd on Linux.
        unsafe { libc::close(file.into_raw_fd()) != 0 }
    };
    if failed {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn read(path: &Path, limit: u32) -> WorkspaceRead {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return error("missing", e),
        Err(e) => return error("open", e),
    };
    let result = read_open(&file, limit);
    match close(file) {
        Ok(()) => result,
        Err(e) => error("close", e),
    }
}

pub struct ReadWorkspaceFile(String, u32);
impl Task for ReadWorkspaceFile {
    type Output = WorkspaceRead;
    type JsValue = WorkspaceRead;
    fn compute(&mut self) -> napi::Result<WorkspaceRead> {
        Ok(read(Path::new(&self.0), self.1))
    }
    fn resolve(&mut self, _: Env, result: WorkspaceRead) -> napi::Result<WorkspaceRead> {
        Ok(result)
    }
}

#[napi]
pub fn read_workspace_file(path: String, limit: u32) -> AsyncTask<ReadWorkspaceFile> {
    AsyncTask::new(ReadWorkspaceFile(path, limit))
}

fn has_bom(path: &Path) -> bool {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    let mut bytes = [0; 3];
    options
        .open(path)
        .and_then(|mut file| file.read_exact(&mut bytes))
        .is_ok()
        && bytes == [0xef, 0xbb, 0xbf]
}

#[napi(object)]
pub struct WorkspaceWrite {
    pub replaced: bool,
    pub operation: Option<String>,
    pub message: Option<String>,
}

fn write(path: &Path, contents: &str) -> WorkspaceWrite {
    let replaced = path.exists();
    let bom = replaced && !contents.starts_with('\u{feff}') && has_bom(path);
    let save = || {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| ("make-directory", e))?;
        }
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW);
        }
        let mut file = options.open(path).map_err(|e| ("write-file", e))?;
        let result = (|| {
            if bom {
                file.write_all(&[0xef, 0xbb, 0xbf])?;
            }
            file.write_all(contents.as_bytes())
        })();
        result.and(close(file)).map_err(|e| ("write-file", e))
    };
    let (operation, message) = match save() {
        Ok(()) => (None, None),
        Err((op, e)) => (Some(op.to_owned()), Some(e.to_string())),
    };
    WorkspaceWrite {
        replaced,
        operation,
        message,
    }
}

pub struct WriteWorkspaceFile(String, String);
impl Task for WriteWorkspaceFile {
    type Output = WorkspaceWrite;
    type JsValue = WorkspaceWrite;
    fn compute(&mut self) -> napi::Result<WorkspaceWrite> {
        Ok(write(Path::new(&self.0), &self.1))
    }
    fn resolve(&mut self, _: Env, result: WorkspaceWrite) -> napi::Result<WorkspaceWrite> {
        Ok(result)
    }
}

#[napi]
pub fn write_workspace_file(path: String, contents: String) -> AsyncTask<WriteWorkspaceFile> {
    AsyncTask::new(WriteWorkspaceFile(path, contents))
}

#[napi(object)]
pub struct WorkspaceMetadata {
    pub kind: String,
    pub size: Option<f64>,
    pub header: Option<napi::bindgen_prelude::Buffer>,
}

pub struct ReadWorkspaceMetadata(String, bool);
impl Task for ReadWorkspaceMetadata {
    type Output = Option<WorkspaceMetadata>;
    type JsValue = Option<WorkspaceMetadata>;
    fn compute(&mut self) -> napi::Result<Self::Output> {
        let Ok(stat) = std::fs::metadata(&self.0) else {
            return Ok(None);
        };
        let header = if self.1 && stat.is_file() && stat.len() > 0 {
            let mut options = OpenOptions::new();
            options.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.custom_flags(libc::O_NONBLOCK);
            }
            options.open(&self.0).ok().and_then(|mut file| {
                if !file.metadata().ok()?.is_file() {
                    return None;
                }
                let mut header = vec![0; 512];
                let n = file.read(&mut header).ok()?;
                header.truncate(n);
                Some(header.into())
            })
        } else {
            None
        };
        Ok(Some(WorkspaceMetadata {
            kind: if stat.is_file() {
                "file"
            } else if stat.is_dir() {
                "directory"
            } else {
                "other"
            }
            .into(),
            size: stat.is_file().then_some(stat.len() as f64),
            header,
        }))
    }
    fn resolve(&mut self, _: Env, result: Self::Output) -> napi::Result<Self::JsValue> {
        Ok(result)
    }
}

#[napi]
pub fn read_workspace_metadata(
    path: String,
    inspect_header: bool,
) -> AsyncTask<ReadWorkspaceMetadata> {
    AsyncTask::new(ReadWorkspaceMetadata(path, inspect_header))
}
