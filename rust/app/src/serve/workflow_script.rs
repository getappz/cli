//! `orchestration.getWorkflowScript`: Node's `readWorkflowScript` over `readContainedWorkflowFile`
//! (apps/server/src/orchestration-v2/workflowScriptQuery.ts, workflowFileRead.ts).

use serde_json::{Value, json};
use std::{io::Read, path::Path};

const BYTE_CAP: u64 = 256 * 1024;

pub(super) fn read(payload: &Value) -> Option<Result<Value, Value>> {
    payload["threadId"]
        .as_str()
        .filter(|id| !id.trim().is_empty())?;
    let script = payload["scriptPath"]
        .as_str()
        .map(str::trim)
        .filter(|path| !path.is_empty())?;
    let root = std::env::home_dir()
        .unwrap_or_default()
        .join(".claude")
        .join("projects");
    Some(read_contained(script, &root).map_err(|(reason, path)| {
        json!({"_tag":"OrchestrationGetWorkflowScriptError","reason":reason,"scriptPath":path})
    }))
}

fn read_contained(script: &str, root: &Path) -> Result<Value, (&'static str, String)> {
    let js = |path: &Path| path.extension().is_some_and(|ext| ext == "js");
    if !Path::new(script).is_absolute() || !js(Path::new(script)) {
        return Err(("invalid-path", script.into()));
    }
    let real = |path: &Path| {
        path.canonicalize()
            .map(crate::provider_jobs::catalog::strip_verbatim)
    };
    let root = real(root).map_err(|_| ("root-unavailable", script.to_owned()))?;
    let resolved = real(Path::new(script)).map_err(|_| ("not-found", script.to_owned()))?;
    let shown = resolved.display().to_string();
    let prefix = format!("{}{}", root.display(), std::path::MAIN_SEPARATOR);
    if resolved != root && !shown.starts_with(&prefix) {
        return Err(("outside-root", shown));
    }
    if !js(&resolved) {
        return Err(("not-js", shown));
    }
    let failed = |_| ("read-failed", shown.clone());
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    // libuv opens with FILE_FLAG_BACKUP_SEMANTICS, so a directory opens and fails as not a file.
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::custom_flags(&mut options, 0x0200_0000);
    let mut file = options.open(&resolved).map_err(failed)?;
    let meta = file.metadata().map_err(failed)?;
    if !meta.is_file() {
        return Err(("not-regular-file", shown));
    }
    if identity::of_file(&file).map_err(failed)? != identity::of_path(&resolved).map_err(failed)? {
        return Err(("changed-during-read", shown));
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(BYTE_CAP)
        .read_to_end(&mut bytes)
        .map_err(failed)?;
    let truncated = meta.len() > bytes.len() as u64;
    Ok(json!({"scriptPath": shown, "contents": decode(&bytes, truncated), "truncated": truncated}))
}

/// Node decodes a head cut at the cap as a stream, holding back a character the cut split.
fn decode(bytes: &[u8], truncated: bool) -> String {
    let mut text = String::new();
    let mut chunks = bytes.utf8_chunks().peekable();
    while let Some(chunk) = chunks.next() {
        text.push_str(chunk.valid());
        let invalid = chunk.invalid();
        let held = truncated
            && chunks.peek().is_none()
            && std::str::from_utf8(invalid).is_err_and(|error| error.error_len().is_none());
        if !invalid.is_empty() && !held {
            text.push('\u{FFFD}');
        }
    }
    text
}

#[cfg(unix)]
mod identity {
    use std::{fs::File, os::unix::fs::MetadataExt, path::Path};
    pub(super) fn of_file(file: &File) -> std::io::Result<(u64, u64)> {
        file.metadata().map(|meta| (meta.dev(), meta.ino()))
    }
    pub(super) fn of_path(path: &Path) -> std::io::Result<(u64, u64)> {
        std::fs::symlink_metadata(path).map(|meta| (meta.dev(), meta.ino()))
    }
}

#[cfg(windows)]
mod identity {
    use std::{
        fs::{File, OpenOptions},
        os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
        path::Path,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        GetFileInformationByHandle,
    };
    /// libuv reports a file's volume serial number as `dev` and its file index as `ino`.
    pub(super) fn of_file(file: &File) -> std::io::Result<(u64, u64)> {
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: the handle is open for the call and `info` is a valid out pointer.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        Ok((u64::from(info.dwVolumeSerialNumber), index))
    }
    pub(super) fn of_path(path: &Path) -> std::io::Result<(u64, u64)> {
        let file = OpenOptions::new()
            .access_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?;
        of_file(&file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reason(script: &Path, root: &Path) -> &'static str {
        read_contained(script.to_str().unwrap(), root)
            .unwrap_err()
            .0
    }

    #[test]
    fn reads_only_contained_js_files() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("projects");
        std::fs::create_dir_all(root.join("p")).unwrap();
        let script = root.join("p").join("flow.js");
        std::fs::write(&script, "export default 1;\n").unwrap();
        let read = read_contained(script.to_str().unwrap(), &root).unwrap();
        assert_eq!(read["contents"], "export default 1;\n");
        assert_eq!(read["truncated"], false);
        let canonical =
            crate::provider_jobs::catalog::strip_verbatim(script.canonicalize().unwrap());
        assert_eq!(read["scriptPath"], canonical.display().to_string());

        assert_eq!(
            read_contained("flow.js", &root).unwrap_err().0,
            "invalid-path"
        );
        assert_eq!(
            reason(&root.join("p").join("flow.ts"), &root),
            "invalid-path"
        );
        assert_eq!(reason(&root.join("p").join("gone.js"), &root), "not-found");
        assert_eq!(
            reason(&script, &home.path().join("missing")),
            "root-unavailable"
        );
        let outside = home.path().join("outside.js");
        std::fs::write(&outside, "").unwrap();
        assert_eq!(reason(&outside, &root), "outside-root");
        std::fs::create_dir(root.join("dir.js")).unwrap();
        assert_eq!(reason(&root.join("dir.js"), &root), "not-regular-file");
    }

    #[test]
    fn caps_at_256_kib_without_splitting_a_character() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("projects");
        std::fs::create_dir_all(&root).unwrap();
        let script = root.join("big.js");
        let mut source = "a".repeat(BYTE_CAP as usize - 1).into_bytes();
        source.extend("é tail".as_bytes());
        std::fs::write(&script, &source).unwrap();
        let read = read_contained(script.to_str().unwrap(), &root).unwrap();
        assert_eq!(read["truncated"], true);
        assert_eq!(
            read["contents"].as_str().unwrap().len(),
            BYTE_CAP as usize - 1
        );
        assert_eq!(decode(b"a\xffb", false), "a\u{FFFD}b");
    }
}
