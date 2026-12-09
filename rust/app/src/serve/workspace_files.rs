use regex::Regex;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

const LIMIT: u64 = 1024 * 1024;

fn trim(value: &str) -> &str {
    value.trim_matches(|c: char| c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}'))
}

pub(super) fn host_path(value: &str, bare_home: bool) -> PathBuf {
    if value.starts_with("~/") || value.starts_with("~\\") || (bare_home && value == "~") {
        let home = crate::policy_cli::expand("~");
        // Node's path.join keeps leading separators in the suffix inside home.
        let suffix = value
            .get(2..)
            .unwrap_or("")
            .trim_start_matches(std::path::is_separator);
        return normalize(&home.join(suffix));
    }
    #[cfg(any(windows, target_os = "linux"))]
    let bytes = value.as_bytes();
    #[cfg(windows)]
    if bytes.first() == Some(&b'/')
        && bytes.get(1).is_some_and(u8::is_ascii_alphabetic)
        && matches!(bytes.get(2), None | Some(b'/'))
    {
        return format!(
            "{}:/{}",
            (bytes[1] as char).to_ascii_uppercase(),
            value.get(3..).unwrap_or("")
        )
        .into();
    }
    #[cfg(target_os = "linux")]
    if bytes.first().is_some_and(u8::is_ascii_alphabetic)
        && bytes.get(1) == Some(&b':')
        && matches!(bytes.get(2), Some(b'/' | b'\\'))
        && !value.contains('\0')
    {
        use std::process::{Command, Stdio};
        use std::time::Duration;
        let mut command = Command::new("wslpath");
        command
            .args(["-u", value])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Ok(mut child) = command.spawn() {
            let start = std::time::Instant::now();
            while start.elapsed() < Duration::from_secs(1) {
                match child.try_wait() {
                    Ok(Some(_)) => {
                        if let Ok(output) = child.wait_with_output()
                            && let Ok(path) = String::from_utf8(output.stdout)
                            && path.starts_with('/')
                        {
                            return path.strip_suffix('\n').unwrap_or(&path).into();
                        }
                        return value.into();
                    }
                    Ok(None) => std::thread::sleep(Duration::from_millis(5)),
                    Err(_) => break,
                }
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
    value.into()
}

fn normalize(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                result.pop();
            }
            Component::CurDir => {}
            _ => result.push(part.as_os_str()),
        }
    }
    result
}

fn network(path: &Path) -> bool {
    let s = path.as_os_str().as_encoded_bytes();
    s.len() >= 2 && s[..2].iter().all(|c| matches!(c, b'/' | b'\\'))
}

fn real_network(path: &Path) -> bool {
    #[cfg(windows)]
    if matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), std::path::Prefix::VerbatimDisk(_)))
    {
        return false;
    }
    network(path)
}

pub(super) fn internal_path(state_dir: &Path, real: &Path) -> bool {
    let Ok(state) = state_dir.canonicalize() else {
        return true;
    };
    let secret_dir = state.join("secrets");
    real.starts_with("/dev/fd")
        || real.starts_with(&secret_dir)
        || secret_dir
            .canonicalize()
            .is_ok_and(|dir| real.starts_with(dir))
        // The native server also accepts Git provider credentials in settings.json.
        || state.join("settings.json").canonicalize().is_ok_and(|file| real == file)
        || (real.parent() == Some(&state)
            && real
                .file_name()
                .is_some_and(|n| n.to_string_lossy().contains(".sqlite")))
}

pub(super) fn open(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS);
    }
    let file = options.open(path)?;
    if super::attachments::delivery::opened_path(&file)? != path {
        return Err(io::Error::other("Workspace file changed during open"));
    }
    Ok(file)
}

fn header_mime(bytes: &[u8]) -> Option<&'static str> {
    for (prefix, mime) in [
        (&b"\x89PNG\r\n\x1a\n"[..], "image/png"),
        (b"\xff\xd8\xff", "image/jpeg"),
        (b"GIF87a", "image/gif"),
        (b"GIF89a", "image/gif"),
        (b"PK\x03\x04", "application/zip"),
        (b"PK\x05\x06", "application/zip"),
    ] {
        if bytes.starts_with(prefix) {
            return Some(mime);
        }
    }
    if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        return Some("image/webp");
    }
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    if bytes.starts_with(b"%PDF-") {
        return Some("application/pdf");
    }
    if bytes.starts_with(b"SQLite format 3\0") {
        return Some("application/vnd.sqlite3");
    }
    let header = String::from_utf8_lossy(bytes.strip_prefix(b"#!")?);
    let line = header.split('\n').next()?.trim_start_matches([' ', '\t']);
    let (command, args) = line.split_once([' ', '\t']).unwrap_or((line, ""));
    let mut interpreter = command.rsplit('/').next()?.to_owned();
    if interpreter == "env" {
        static WORD: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r#"(?:[^\s"']+|"[^"]*"|'[^']*')+"#).unwrap());
        static OPERAND: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"^(?:-[iv0]*[uaCP]|--argv0|--unset|--chdir)$").unwrap());
        let mut words = WORD
            .find_iter(args)
            .map(|w| w.as_str().replace(['"', '\''], ""));
        loop {
            let word = words.next()?;
            if let Some(split) = word
                .strip_prefix("-S")
                .or_else(|| word.strip_prefix("--split-string="))
                .filter(|s| !s.is_empty())
            {
                interpreter = split.into();
                break;
            }
            if !word.starts_with('-') && !word.contains('=') {
                interpreter = word;
                break;
            }
            if OPERAND.is_match(&word) {
                words.next();
            }
        }
    }
    static TYPES: LazyLock<Vec<(Regex, &str)>> = LazyLock::new(|| {
        [
            (r"\bpython[\d.]*\b", "text/x-python"),
            (r"\b(?:node|nodejs)\b", "text/javascript"),
            (r"\bruby\b", "text/x-ruby"),
            (r"\b(?:sh|bash|zsh|fish)\b", "text/x-shellscript"),
        ]
        .map(|(pattern, mime)| (Regex::new(pattern).unwrap(), mime))
        .into()
    });
    TYPES
        .iter()
        .find(|(re, _)| re.is_match(&interpreter))
        .map(|(_, mime)| *mime)
}

fn metadata(state: &Path, value: &str) -> Option<Value> {
    let path = host_path(value, true);
    if network(&path) || !path.has_root() {
        return None;
    }
    let real = path.canonicalize().ok()?;
    if internal_path(state, &real) || real_network(&real) {
        return None;
    }
    let info = fs::metadata(&real).ok()?;
    if !info.is_file() {
        return Some(json!({"kind":if info.is_dir() {"directory"} else {"other"}}));
    }
    let mut result = json!({"kind":"file", "byteLength":info.len()});
    if info.len() > 0
        && path.extension().is_none()
        && let Ok(mut file) = open(&real)
        && file.metadata().is_ok_and(|s| s.is_file())
    {
        let mut header = [0; 512];
        if let Ok(n) = file.read(&mut header)
            && let Some(mime) = header_mime(&header[..n])
        {
            result["mimeType"] = mime.into();
        }
    }
    Some(result)
}

pub(super) fn get_metadata(state: &Path, input: &Value) -> Result<Value, Value> {
    let paths = input["paths"]
        .as_array()
        .filter(|p| (1..=64).contains(&p.len()))
        .ok_or(Value::Null)?;
    let paths = paths
        .iter()
        .map(|p| {
            p.as_str()
                .filter(|s| !trim(s).is_empty() && s.encode_utf16().count() <= 4096)
        })
        .collect::<Option<Vec<_>>>()
        .ok_or(Value::Null)?;
    let mut cache = HashMap::new();
    let entries: Vec<_> = paths
        .into_iter()
        .map(|p| cache.entry(p).or_insert_with(|| metadata(state, p)).clone())
        .collect();
    Ok(json!({"entries":entries}))
}

pub(super) fn read_file(state: &Path, input: &Value) -> Result<Value, Value> {
    let cwd = input["cwd"]
        .as_str()
        .map(trim)
        .filter(|s| !s.is_empty())
        .ok_or(Value::Null)?;
    let requested = input["relativePath"]
        .as_str()
        .filter(|s| !s.is_empty() && s.encode_utf16().count() <= 4096)
        .ok_or(Value::Null)?;
    let allow_missing = match input.get("allowMissing") {
        None => false,
        Some(v) => v.as_bool().ok_or(Value::Null)?,
    };
    let failure = |kind: &str| {
        json!({"_tag":"ProjectReadFileError", "cwd":cwd, "relativePath":requested, "failure":kind,
        "message":format!("Failed to read workspace file '{requested}' in '{cwd}'.")})
    };
    let operation = |op: &str, resolved: &Path, path: &Path, err: io::Error| {
        let mut e = failure("operation_failed");
        e["operation"] = op.into();
        e["resolvedPath"] = json!(resolved);
        e["operationPath"] = json!(path);
        e["cause"] = err.to_string().into();
        e
    };
    let outside = || failure("workspace_path_outside_root");
    let named = host_path(requested, false);
    let cwd = Path::new(cwd);
    let root = normalize(
        &std::path::absolute(cwd).map_err(|e| operation("realpath-workspace-root", cwd, cwd, e))?,
    );
    if network(&named) && !normalize(&named).starts_with(&root) {
        return Err(outside());
    }
    let (path, relative, relative_input) = if named.has_root() {
        (
            if network(&named) {
                normalize(&named)
            } else {
                named
            },
            requested.to_string(),
            false,
        )
    } else {
        let target = normalize(&root.join(named));
        let rel = target
            .strip_prefix(&root)
            .ok()
            .filter(|s| !s.as_os_str().is_empty())
            .ok_or_else(outside)?;
        let display = rel
            .to_string_lossy()
            .replace(std::path::MAIN_SEPARATOR, "/");
        (target, display, true)
    };
    let absent = || json!({"relativePath":relative, "contents":"", "byteLength":0,"truncated":false,"exists":false});
    let maybe_absent = |e: &io::Error| allow_missing && e.kind() == io::ErrorKind::NotFound;
    let real_root = if relative_input {
        match root.canonicalize() {
            Ok(root) => Some(root),
            Err(e) if maybe_absent(&e) => return Ok(absent()),
            Err(e) => return Err(operation("realpath-workspace-root", &path, cwd, e)),
        }
    } else {
        None
    };
    let mut ancestor = path.as_path();
    let real = loop {
        match ancestor.canonicalize() {
            Ok(real) => break real,
            Err(e) if maybe_absent(&e) => {
                if !relative_input {
                    return Ok(absent());
                }
                if fs::symlink_metadata(ancestor)
                    .is_err_and(|err| err.kind() == io::ErrorKind::NotFound)
                    && let Some(parent) = ancestor.parent()
                {
                    ancestor = parent;
                    continue;
                }
                return Err(operation("realpath-target", &path, &path, e));
            }
            Err(e) => return Err(operation("realpath-target", &path, &path, e)),
        }
    };
    let read_only = real_root
        .as_ref()
        .is_some_and(|root| !real.starts_with(root));
    if read_only && real_network(&real) {
        let mut e = failure("resolved_path_outside_root");
        e["resolvedPath"] = json!(real);
        e["resolvedWorkspaceRoot"] = json!(real_root);
        return Err(e);
    }
    if ancestor != path {
        return Ok(absent());
    }
    if internal_path(state, &real) {
        return Err(outside());
    }
    let file = match open(&real) {
        Ok(file) => file,
        Err(e) if maybe_absent(&e) => return Ok(absent()),
        Err(e) => return Err(operation("open", &real, &real, e)),
    };
    let stat = file
        .metadata()
        .map_err(|e| operation("stat", &real, &real, e))?;
    let target_error = |kind: &str| {
        let mut e = failure(kind);
        e["resolvedPath"] = json!(real);
        e
    };
    if !stat.is_file() {
        return Err(target_error("path_not_file"));
    }
    let mut bytes = Vec::new();
    file.take(LIMIT.min(stat.len()))
        .read_to_end(&mut bytes)
        .map_err(|e| operation("read", &real, &real, e))?;
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    if bytes.contains(&0) {
        return Err(target_error("binary_file"));
    }
    let truncated = stat.len() > LIMIT;
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => text,
        Err(e) if truncated && e.error_len().is_none() => {
            std::str::from_utf8(&bytes[..e.valid_up_to()]).unwrap()
        }
        Err(_) => return Err(target_error("binary_file")),
    };
    let mut result = json!({"relativePath":relative, "contents":text, "truncated":truncated, "byteLength":stat.len()});
    if read_only {
        result["readOnly"] = true.into();
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_preserves_order_sniffs_headers_and_conceals_state() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let script = root.join("run");
        let text = "#!/usr/bin/env -S -iu PYTHONPATH LABEL='one two' node\n";
        fs::write(&script, text).unwrap();
        fs::create_dir(root.join("secrets")).unwrap();
        let secret = root.join("secrets/key");
        fs::write(&secret, "private").unwrap();
        let db = root.join("statev2.sqlite-wal");
        fs::write(&db, "private").unwrap();
        let result = get_metadata(root, &json!({"paths":[script, "//example.invalid/share", secret, db, root, script, "relative"]})).unwrap();
        let info = json!({"kind":"file","mimeType":"text/javascript","byteLength":text.len()});
        assert_eq!(
            result["entries"],
            json!([info, null, null, null, {"kind":"directory"}, info, null])
        );
        for bad in [
            json!([]),
            json!([" "]),
            json!([42]),
            json!(["x".repeat(4097)]),
        ] {
            assert_eq!(get_metadata(root, &json!({"paths":bad})), Err(Value::Null));
        }
    }

    #[test]
    fn reads_optional_bounded_utf8_and_reports_typed_failures() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let read = |path: &str| {
            read_file(
                root,
                &json!({"cwd":root,"relativePath":path,"allowMissing":true}),
            )
        };
        let text = [
            b"\xef\xbb\xbf".as_slice(),
            &vec![b'x'; LIMIT as usize - 4],
            "🐈".as_bytes(),
        ]
        .concat();
        fs::write(root.join("readme"), &text).unwrap();
        let result = read("nested/../readme").unwrap();
        assert_eq!(result["relativePath"], "readme");
        assert_eq!(
            result["contents"].as_str().unwrap().len(),
            LIMIT as usize - 4
        );
        assert_eq!(result["byteLength"], text.len());
        assert_eq!(result["truncated"], true);
        assert_eq!(read("missing/deep").unwrap()["exists"], false);
        fs::write(root.join("readme"), [0xff]).unwrap();
        assert_eq!(read("readme").unwrap_err()["failure"], "binary_file");
        fs::create_dir(root.join("directory")).unwrap();
        assert_eq!(read("directory").unwrap_err()["failure"], "path_not_file");
        fs::write(root.join("statev2.sqlite"), "private").unwrap();
        fs::write(root.join("settings.json"), "{}").unwrap();
        for path in [
            "../escape",
            "statev2.sqlite",
            "settings.json",
            "//example.invalid/share",
        ] {
            assert_eq!(
                read(path).unwrap_err()["failure"],
                "workspace_path_outside_root"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn local_links_outside_root_are_read_only_and_dangling_links_fail() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("workspace");
        fs::create_dir(&root).unwrap();
        fs::write(temp.path().join("note"), "hello").unwrap();
        symlink(temp.path(), root.join("linked")).unwrap();
        let read = |path| {
            read_file(
                temp.path(),
                &json!({"cwd":root, "relativePath":path, "allowMissing":true}),
            )
        };
        assert_eq!(read("linked/note").unwrap()["readOnly"], true);
        assert_eq!(read("linked/missing/note").unwrap()["exists"], false);
        symlink("no-target", root.join("dangling")).unwrap();
        assert_eq!(
            read("dangling/child").unwrap_err()["operation"],
            "realpath-target"
        );
    }
}
