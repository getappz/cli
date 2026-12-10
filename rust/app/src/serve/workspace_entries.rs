//! Folder browsing and the workspace file listing and write RPCs.

use super::auth::Authority;
use super::workspace_files::host_path;
use icu_collator::{Collator, CollatorPreferences, preferences::CollationNumericOrdering};
use rusqlite::Connection;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

const IGNORED_FILES_LIMIT: usize = 200;
const IGNORE_CHECK_CHUNK: usize = 1000;
const UTF8_BOM: &[u8] = b"\xef\xbb\xbf";

/// Exit code and output, or `None` when git cannot run.
pub(super) fn git_command(
    cwd: &Path,
    args: &[&str],
    input: Option<&[u8]>,
) -> Option<(i32, String)> {
    super::git_vcs::git_cmd_input(cwd, args, input)
        .ok()
        .map(|(code, stdout, _)| (code, stdout))
}

pub(super) fn trim(value: &str) -> &str {
    value.trim_matches(|c: char| c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}'))
}

fn network(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[..2].iter().all(|c| matches!(c, b'/' | b'\\'))
}

/// Drops Windows' verbatim prefix, which Node's realpath never reports and git cannot use.
fn plain(path: PathBuf) -> PathBuf {
    if cfg!(windows)
        && let Some(rest) = path.to_str().and_then(|p| p.strip_prefix(r"\\?\"))
    {
        return match rest.strip_prefix(r"UNC\") {
            Some(share) => format!(r"\\{share}").into(),
            None => rest.into(),
        };
    }
    path
}

pub(super) fn real(path: &Path) -> io::Result<PathBuf> {
    path.canonicalize().map(plain)
}

/// `path.resolve`: absolute, with `.` and `..` collapsed lexically.
fn resolve(base: &Path, value: &Path) -> PathBuf {
    let joined = base.join(value);
    let joined = std::path::absolute(&joined).unwrap_or(joined);
    let mut result = PathBuf::new();
    for part in joined.components() {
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

fn expand_home(value: &str) -> PathBuf {
    if value == "~" || value.starts_with("~/") || value.starts_with("~\\") {
        host_path(value, true)
    } else {
        value.into()
    }
}

fn absolute(value: &str) -> PathBuf {
    resolve(
        &std::env::current_dir().unwrap_or_default(),
        &expand_home(value),
    )
}

fn display(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn posix(path: &Path) -> String {
    let text = display(path);
    if cfg!(windows) {
        text.replace('\\', "/")
    } else {
        text
    }
}

fn text<'a>(input: &'a Value, key: &str) -> Result<&'a str, Value> {
    input[key]
        .as_str()
        .map(trim)
        .filter(|s| !s.is_empty())
        .ok_or(Value::Null)
}

pub(super) fn handle(authority: &Authority, tag: &str, input: &Value) -> Result<Value, Value> {
    match tag {
        "filesystem.browse" => browse(input),
        "projects.listEntries" if input.get("directoryPath").is_some() => list_directory(input),
        "projects.listEntries" => super::workspace_search::list(input),
        "projects.listIgnoredFiles" => list_ignored_files(input),
        "projects.searchContents" => super::workspace_search::search_contents(input),
        "projects.searchEntries" => super::workspace_search::search(input),
        "projects.writeFile" => write_file(input, |target| {
            authority
                .read_state(|db| Ok(known_workspace(authority.dir(), db, target)))
                .unwrap_or(false)
        }),
        _ => Err(Value::Null),
    }
}

pub(super) fn browse(input: &Value) -> Result<Value, Value> {
    let partial = text(input, "partialPath")?;
    if partial.encode_utf16().count() > 512 {
        return Err(Value::Null);
    }
    let cwd = match input.get("cwd") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_str()
                .filter(|s| !trim(s).is_empty() && s.encode_utf16().count() <= 512)
                .ok_or(Value::Null)?,
        ),
    };
    let failure = |kind: &str, extra: &[(&str, Value)]| {
        let from = cwd.map(|c| format!(" from '{c}'")).unwrap_or_default();
        let mut e = json!({"_tag":"FilesystemBrowseError", "partialPath":partial, "failure":kind,
            "message":format!("Failed to browse filesystem path '{partial}'{from}.")});
        if let Some(cwd) = cwd {
            e["cwd"] = cwd.into();
        }
        for (key, value) in extra {
            e[*key] = value.clone();
        }
        e
    };
    let bytes = partial.as_bytes();
    let windows_style = partial.starts_with(r"\\")
        || (bytes.first().is_some_and(u8::is_ascii_alphabetic)
            && bytes.get(1) == Some(&b':')
            && matches!(bytes.get(2), Some(b'/' | b'\\')));
    if !cfg!(windows) && windows_style {
        let platform = if cfg!(target_os = "macos") {
            "darwin"
        } else {
            "linux"
        };
        return Err(failure(
            "windows_path_unsupported",
            &[("platform", platform.into())],
        ));
    }
    let relative = matches!(partial, "." | "..")
        || ["./", "../", ".\\", "..\\"]
            .iter()
            .any(|prefix| partial.starts_with(prefix));
    let target = if relative {
        let Some(cwd) = cwd else {
            return Err(failure("current_project_required", &[]));
        };
        resolve(&absolute(cwd), Path::new(partial))
    } else {
        absolute(partial)
    };
    let whole = partial.ends_with(['/', '\\']) || partial == "~";
    let (parent, prefix) = match (whole, target.parent(), target.file_name()) {
        (false, Some(parent), Some(name)) => (parent.to_path_buf(), name.to_string_lossy().into()),
        _ => (target.clone(), String::new()),
    };
    let read_failure = |e: &io::Error| {
        let mut extra = vec![("parentPath", Value::from(display(&parent)))];
        if e.kind() == io::ErrorKind::NotFound {
            extra.push(("pathMissing", true.into()));
        }
        failure("read_directory_failed", &extra)
    };
    let children: Vec<_> = match fs::read_dir(&parent) {
        Ok(children) => children
            .collect::<io::Result<_>>()
            .map_err(|e| read_failure(&e))?,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Vec::new(),
        Err(e) => return Err(read_failure(&e)),
    };
    let hidden = whole || prefix.starts_with('.');
    let prefix = prefix.to_lowercase();
    let mut names: Vec<String> = children
        .into_iter()
        .filter_map(|child| {
            let name = child.file_name().to_string_lossy().into_owned();
            // A project root is trimmed on decode, so a trailing space would name another folder.
            if !name.to_lowercase().starts_with(&prefix)
                || (!hidden && name.starts_with('.'))
                || name.trim_end() != name
            {
                return None;
            }
            let kind = child.file_type().ok()?;
            (kind.is_dir()
                || (kind.is_symlink() && fs::metadata(child.path()).is_ok_and(|m| m.is_dir())))
            .then_some(name)
        })
        .collect();
    sort_numeric(&mut names);
    let entries: Vec<_> = names
        .into_iter()
        .map(|name| json!({"fullPath":display(&parent.join(&name)), "name":name}))
        .collect();
    Ok(json!({"parentPath":display(&parent), "entries":entries}))
}

fn sort_numeric(names: &mut [String]) {
    let mut preferences = CollatorPreferences::default();
    preferences.numeric_ordering = Some(CollationNumericOrdering::True);
    match Collator::try_new(preferences, Default::default()) {
        Ok(collator) => names.sort_by(|a, b| collator.compare(a, b)),
        Err(_) => names.sort(),
    }
}

/// The normalized workspace root, or the `failure` fields of a `ProjectListEntriesError`.
pub(super) fn workspace_root(cwd: &str) -> Result<PathBuf, Map<String, Value>> {
    let root = absolute(trim(cwd));
    let fields = |failure: &str, detail: Option<&str>| {
        let mut e = Map::new();
        e.insert("failure".into(), failure.into());
        e.insert("normalizedCwd".into(), display(&root).into());
        if let Some(detail) = detail {
            e.insert("detail".into(), detail.into());
        }
        e
    };
    match fs::metadata(&root) {
        Ok(info) if info.is_dir() => Ok(root),
        Ok(_) => Err(fields("workspace_root_not_directory", None)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            Err(fields("workspace_root_not_found", None))
        }
        Err(_) => Err(fields(
            "workspace_root_stat_failed",
            Some("validate-existing"),
        )),
    }
}

/// A workspace-relative path that stays inside `root`, with its `/` separated name.
fn within(root: &Path, relative: &str) -> Option<(PathBuf, String)> {
    if Path::new(relative).has_root() {
        return None;
    }
    let target = resolve(root, Path::new(relative));
    let name = posix(target.strip_prefix(root).ok()?);
    (!name.is_empty() && !Path::new(&name).is_absolute()).then_some((target, name))
}

fn error(tag: &str, cwd: &str, what: &str, fields: Map<String, Value>) -> Value {
    let mut e = Map::new();
    e.insert("_tag".into(), tag.into());
    e.insert("cwd".into(), cwd.into());
    e.insert(
        "message".into(),
        format!("Failed to {what} in '{cwd}'.").into(),
    );
    e.extend(fields);
    e.into()
}

pub(super) fn list_ignored_files(input: &Value) -> Result<Value, Value> {
    let cwd = text(input, "cwd")?;
    let query = match input.get("query") {
        None => String::new(),
        Some(v) => trim(v.as_str().ok_or(Value::Null)?).to_lowercase(),
    };
    let root = workspace_root(cwd).map_err(|fields| {
        error(
            "ProjectListEntriesError",
            cwd,
            "list workspace entries",
            fields,
        )
    })?;
    let listed = git_command(
        &root,
        &[
            "-c",
            "core.fsmonitor=false",
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
            "--no-empty-directory",
            "-z",
        ],
        None,
    );
    let Some((0, stdout)) = listed else {
        return Ok(json!({"files":[], "truncated":false}));
    };
    // Filter before the cap so files sorting past it stay reachable by search.
    let mut matches = stdout
        .split('\0')
        .filter(|p| !p.is_empty() && !p.ends_with('/') && p.to_lowercase().contains(&query));
    let files: Vec<_> = matches
        .by_ref()
        .take(IGNORED_FILES_LIMIT)
        .filter_map(|path| {
            let info = fs::symlink_metadata(root.join(path)).ok()?;
            info.is_file()
                .then(|| json!({"path":path, "byteLength":info.len()}))
        })
        .collect();
    Ok(json!({"files":files, "truncated":matches.next().is_some()}))
}

/// One folder of the file tree, with git's ignored entries marked.
pub(super) fn list_directory(input: &Value) -> Result<Value, Value> {
    let cwd = text(input, "cwd")?;
    let requested = input["directoryPath"].as_str().ok_or(Value::Null)?;
    let fail = |fields| {
        error(
            "ProjectListEntriesError",
            cwd,
            "list workspace entries",
            fields,
        )
    };
    let root = workspace_root(cwd).map_err(fail)?;
    let unreadable = || {
        let parent = resolve(&root, Path::new(requested));
        let mut fields = Map::new();
        fields.insert("failure".into(), "directory_list_failed".into());
        fields.insert("normalizedCwd".into(), display(&root).into());
        fields.insert(
            "detail".into(),
            format!(
                "Failed to read workspace directory '{}' while browsing '{requested}' from '{}'.",
                parent.display(),
                root.display()
            )
            .into(),
        );
        fail(fields)
    };
    let (target, relative) = if requested.is_empty() {
        (root.clone(), String::new())
    } else {
        within(&root, requested).ok_or_else(unreadable)?
    };
    let real_root = real(&root).map_err(|_| unreadable())?;
    let directory = real(&target).map_err(|_| unreadable())?;
    // Reads cover the whole account, so links may lead out of the root, but not onto a share.
    let listable = |resolved: &Path| match resolved.strip_prefix(&real_root) {
        Ok(inside) => !inside.components().any(|c| c.as_os_str() == ".git"),
        Err(_) => {
            !network(&display(resolved)) && !resolved.components().any(|c| c.as_os_str() == ".git")
        }
    };
    if !listable(&directory) || relative.split('/').any(|s| s == ".git") {
        return Err(unreadable());
    }
    let segments: Vec<&str> = relative.split('/').filter(|s| !s.is_empty()).collect();
    // A link to an ancestor would let "expand all" cycle forever.
    let mut ancestors = vec![real_root.clone()];
    let mut current = root.clone();
    for segment in &segments {
        current.push(segment);
        ancestors.push(real(&current).map_err(|_| unreadable())?);
    }
    let mut entries = Vec::new();
    for child in fs::read_dir(&directory).map_err(|_| unreadable())? {
        let child = child.map_err(|_| unreadable())?;
        let name = child.file_name().to_string_lossy().into_owned();
        if name == ".git" {
            continue;
        }
        let Ok(kind) = child.file_type() else {
            continue;
        };
        let kind = if kind.is_dir() {
            "directory"
        } else if kind.is_file() {
            "file"
        } else {
            let Ok(resolved) = real(&directory.join(&name)) else {
                continue;
            };
            let Ok(info) = fs::metadata(&resolved) else {
                continue;
            };
            if !listable(&resolved) {
                continue;
            } else if info.is_file() {
                "file"
            } else if info.is_dir() && !ancestors.iter().any(|a| a.starts_with(&resolved)) {
                "directory"
            } else {
                continue;
            }
        };
        let path = if relative.is_empty() {
            name
        } else {
            format!("{relative}/{name}")
        };
        entries.push((path, kind));
    }
    entries.sort();
    // Git refuses paths inside a submodule (128) but still answers for nested clones.
    let mut git_root = String::new();
    for index in 1..=segments.len() {
        let candidate = segments[..index].join("/");
        if fs::symlink_metadata(root.join(&candidate).join(".git")).is_ok()
            && matches!(
                check_ignore(&root.join(&git_root), &[format!("./{candidate}/.git")]),
                Some((128, _))
            )
        {
            git_root = candidate;
        }
    }
    let git_prefix = if git_root.is_empty() {
        0
    } else {
        git_root.len() + 1
    };
    let mut ignored = HashSet::new();
    for chunk in entries.chunks(IGNORE_CHECK_CHUNK) {
        // `./` keeps a leading `:` from reading as pathspec magic.
        let paths: Vec<String> = chunk
            .iter()
            .map(|(path, _)| format!("./{}", path.get(git_prefix..).unwrap_or("")))
            .collect();
        let Some((0 | 1, stdout)) = check_ignore(&root.join(&git_root), &paths) else {
            break;
        };
        for path in stdout.split('\0') {
            let path = path.strip_prefix("./").unwrap_or(path);
            ignored.insert(if git_root.is_empty() {
                path.to_owned()
            } else {
                format!("{git_root}/{path}")
            });
        }
    }
    let entries: Vec<_> = entries
        .into_iter()
        .map(|(path, kind)| {
            let mut entry = json!({"path":path, "kind":kind});
            if ignored.contains(&path) {
                entry["ignored"] = true.into();
            }
            entry
        })
        .collect();
    Ok(json!({"entries":entries, "truncated":false}))
}

fn check_ignore(cwd: &Path, paths: &[String]) -> Option<(i32, String)> {
    let mut input = paths.join("\0");
    input.push('\0');
    git_command(
        cwd,
        &[
            "-c",
            "core.fsmonitor=false",
            "check-ignore",
            "-z",
            "--stdin",
        ],
        Some(input.as_bytes()),
    )
}

fn git_metadata_name(segment: &str) -> bool {
    let name = segment
        .split(':')
        .next()
        .unwrap_or("")
        .trim_end_matches(['.', ' '])
        .to_uppercase();
    name == ".GIT" || name == "GIT~1"
}

/// Git folders, including renamed bare repositories, hold config and hooks that git executes.
fn in_git_folder(path: &Path) -> io::Result<bool> {
    if path
        .components()
        .any(|c| git_metadata_name(&c.as_os_str().to_string_lossy()))
    {
        return Ok(true);
    }
    let exists = |path: PathBuf| match fs::symlink_metadata(path) {
        Ok(info) => Ok(Some(info)),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    };
    for folder in path.ancestors().skip(1) {
        if exists(folder.join("HEAD"))?.is_some()
            && (exists(folder.join("commondir"))?.is_some()
                || (exists(folder.join("objects"))?.is_some()
                    && exists(folder.join("refs"))?.is_some()))
        {
            return Ok(true);
        }
        // Linked worktrees can sit inside a bare repository; their `.git` file ends the search.
        if exists(folder.join(".git"))?.is_some_and(|info| info.is_file()) {
            break;
        }
    }
    Ok(false)
}

/// Whether a resolved path is inside a project, tracked folder, managed or thread worktree.
pub(super) fn known_workspace(state: &Path, db: &Connection, target: &Path) -> bool {
    // A filesystem root grants nothing; a missing root keeps its lexical path.
    let root = |value: &Path| {
        let value = resolve(Path::new(""), value);
        let found = match real(&value) {
            Ok(found) => found,
            Err(e) if e.kind() == io::ErrorKind::NotFound => value,
            Err(_) => return None,
        };
        found.parent().is_some().then_some(found)
    };
    let inside = |value: &Path| root(value).is_some_and(|root| target.starts_with(root));
    let settings: Value = fs::read(state.join("settings.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let configured = std::iter::once(&settings["worktreesDirectory"])
        .chain(
            settings["previousWorktreesDirectories"]
                .as_array()
                .into_iter()
                .flatten(),
        )
        .filter_map(Value::as_str)
        .map(|value| expand_home(trim(value)))
        .filter(|path| path.is_absolute());
    // Node keeps worktrees beside the state folder; the native launcher keeps them inside it.
    let managed: Vec<PathBuf> = [
        state.join("worktrees"),
        state.parent().unwrap_or(state).join("worktrees"),
    ]
    .into_iter()
    .chain(configured)
    .collect();
    if managed.iter().any(|dir| inside(dir)) {
        return true;
    }
    let rows = |sql: &str| -> Vec<(String, String)> {
        db.prepare(sql)
            .and_then(|mut statement| {
                statement
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect()
            })
            .unwrap_or_default()
    };
    let projects = rows(
        "SELECT workspace_root, coalesce(tracked_folders_json,'[]') FROM projection_projects WHERE deleted_at IS NULL",
    );
    if projects.iter().any(|(path, _)| inside(Path::new(path))) {
        return true;
    }
    if projects.iter().any(|(_, tracked)| {
        serde_json::from_str::<Value>(tracked)
            .ok()
            .and_then(|v| v.as_array().cloned())
            .into_iter()
            .flatten()
            .any(|folder| {
                folder["path"]
                    .as_str()
                    .is_some_and(|p| inside(Path::new(p)))
            })
    }) {
        return true;
    }
    let threads = rows(
        "SELECT DISTINCT json_extract(t.payload_json,'$.worktreePath'), p.workspace_root
         FROM orchestration_v2_projection_threads t JOIN projection_projects p ON p.project_id=t.project_id
         WHERE t.deleted_at IS NULL AND p.deleted_at IS NULL AND json_extract(t.payload_json,'$.worktreePath') IS NOT NULL",
    );
    threads.iter().any(|(worktree, project)| {
        let path = Path::new(worktree);
        if !path.is_absolute() || !inside(path) {
            return false;
        }
        let lexical = resolve(Path::new(""), path);
        if managed.iter().any(|dir| lexical.starts_with(dir)) {
            return true;
        }
        let Some((0, listed)) = git_command(
            Path::new(project),
            &["worktree", "list", "--porcelain", "-z"],
            None,
        ) else {
            return false;
        };
        let Some(worktree) = root(path) else {
            return false;
        };
        listed
            .split('\0')
            .filter_map(|field| field.strip_prefix("worktree "))
            .any(|listed| root(Path::new(listed)).is_some_and(|l| l == worktree))
    })
}

pub(super) fn write_file(input: &Value, known: impl Fn(&Path) -> bool) -> Result<Value, Value> {
    let cwd = text(input, "cwd")?;
    let requested = input["relativePath"]
        .as_str()
        .filter(|s| !s.is_empty() && s.encode_utf16().count() <= 4096)
        .ok_or(Value::Null)?;
    let contents = input["contents"].as_str().ok_or(Value::Null)?;
    let failure = |kind: &str| {
        json!({"_tag":"ProjectWriteFileError", "cwd":cwd, "relativePath":requested, "failure":kind,
        "message":format!("Failed to write workspace file '{requested}' in '{cwd}'.")})
    };
    let operation = |name: &str, resolved: &Path, path: &Path, err: io::Error| {
        let mut e = failure("operation_failed");
        e["operation"] = name.into();
        e["resolvedPath"] = display(resolved).into();
        e["operationPath"] = display(path).into();
        e["cause"] = err.to_string().into();
        e
    };
    // `..` collapses on the path as named before symlinks resolve.
    let named_root = resolve(&std::env::current_dir().unwrap_or_default(), Path::new(cwd));
    if !real(&named_root).is_ok_and(|root| known(&root)) {
        return Err(failure("workspace_path_outside_root"));
    }
    let (target, relative) =
        within(&named_root, requested).ok_or_else(|| failure("workspace_path_outside_root"))?;
    let real_root = real(&named_root)
        .map_err(|e| operation("realpath-workspace-root", &target, Path::new(cwd), e))?;
    let segments: Vec<_> = target
        .strip_prefix(&named_root)
        .map_err(|_| failure("workspace_path_outside_root"))?
        .components()
        .collect();
    let mut real_target = None;
    for depth in (1..=segments.len()).rev() {
        let mut candidate = real_root.clone();
        candidate.extend(&segments[..depth]);
        match real(&candidate) {
            Ok(mut found) => {
                found.extend(&segments[depth..]);
                real_target = Some(found);
                break;
            }
            // Only a missing entry is skipped; one that exists but cannot resolve is a dangling link.
            Err(e)
                if e.kind() != io::ErrorKind::NotFound
                    || fs::symlink_metadata(&candidate).is_ok() =>
            {
                return Err(operation("realpath-target", &target, &target, e));
            }
            Err(_) => {}
        }
    }
    let mut named_target = real_root.clone();
    named_target.extend(&segments);
    let real_target = real_target.unwrap_or_else(|| named_target.clone());
    let mut git = false;
    // The path as named is checked too: a `.git/config` symlink resolves away the `.git`.
    for checked in [&real_target, &named_target] {
        git |= in_git_folder(checked).map_err(|e| operation("stat", &real_target, checked, e))?;
    }
    if !real_target.starts_with(&real_root) || git {
        let mut e = failure("resolved_path_outside_root");
        e["resolvedPath"] = display(&real_target).into();
        e["resolvedWorkspaceRoot"] = display(&real_root).into();
        return Err(e);
    }
    // Reads strip the byte order mark, so an editor save would otherwise drop it from the file.
    let mut head = [0; 3];
    let keeps_bom = !contents.starts_with('\u{feff}')
        && fs::File::open(&real_target)
            .and_then(|mut file| file.read_exact(&mut head))
            .is_ok()
        && head == UTF8_BOM;
    let parent = real_target.parent().unwrap_or(&real_root);
    fs::create_dir_all(parent).map_err(|e| operation("make-directory", &real_target, parent, e))?;
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A symlink swapped in after the check is not followed.
        options.custom_flags(libc::O_NOFOLLOW);
    }
    options
        .open(&real_target)
        .and_then(|mut file| {
            if keeps_bom {
                file.write_all(UTF8_BOM)?;
            }
            file.write_all(contents.as_bytes())
        })
        .map_err(|e| operation("write-file", &real_target, &real_target, e))?;
    Ok(json!({"relativePath":relative}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(root: &Path, args: &[&str]) {
        assert!(
            matches!(git_command(root, args, None), Some((0, _))),
            "{args:?}"
        );
    }

    #[test]
    fn browses_folders_by_prefix_in_numeric_order() {
        let temp = tempfile::tempdir().unwrap();
        for dir in ["app10", "app2", ".hidden", "other"] {
            fs::create_dir(temp.path().join(dir)).unwrap();
        }
        fs::write(temp.path().join("app-file"), "").unwrap();
        let root = display(temp.path());
        let names = |partial: String| -> Vec<String> {
            browse(&json!({"partialPath":partial})).unwrap()["entries"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["name"].as_str().unwrap().to_owned())
                .collect()
        };
        assert_eq!(
            names(format!("{root}/")),
            [".hidden", "app2", "app10", "other"]
        );
        assert_eq!(names(format!("{root}/AP")), ["app2", "app10"]);
        let missing = browse(&json!({"partialPath":format!("{root}/none/")})).unwrap_err();
        assert_eq!(missing["failure"], "read_directory_failed");
        assert_eq!(missing["pathMissing"], true);
        assert_eq!(
            browse(&json!({"partialPath":"./x"})).unwrap_err()["failure"],
            "current_project_required"
        );
    }

    #[test]
    fn lists_a_folder_and_ignored_files() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        git(root, &["init", "-q"]);
        fs::write(root.join(".gitignore"), "*.env\nbuild/\n").unwrap();
        fs::write(root.join("a.env"), "12").unwrap();
        fs::create_dir(root.join("build")).unwrap();
        fs::write(root.join("build/out"), "").unwrap();
        fs::create_dir(root.join("src")).unwrap();
        fs::write(root.join("src/b.env"), "1").unwrap();
        let list = |path: &str| list_directory(&json!({"cwd":root, "directoryPath":path}));
        assert_eq!(
            list("").unwrap()["entries"],
            json!([
                {"path":".gitignore","kind":"file"},
                {"path":"a.env","kind":"file","ignored":true},
                {"path":"build","kind":"directory","ignored":true},
                {"path":"src","kind":"directory"},
            ])
        );
        assert_eq!(
            list("src").unwrap()["entries"],
            json!([{"path":"src/b.env","kind":"file","ignored":true}])
        );
        for path in ["..", ".git", "missing"] {
            assert_eq!(list(path).unwrap_err()["failure"], "directory_list_failed");
        }
        // A folder holding nothing but ignored files is one `src/` entry to git, so it drops out.
        assert_eq!(
            list_ignored_files(&json!({"cwd":root})).unwrap(),
            json!({"files":[{"path":"a.env","byteLength":2}],"truncated":false})
        );
        assert_eq!(
            list_ignored_files(&json!({"cwd":root.join("gone")})).unwrap_err()["failure"],
            "workspace_root_not_found"
        );
    }

    #[test]
    fn writes_only_inside_a_known_workspace_and_outside_git_folders() {
        let temp = tempfile::tempdir().unwrap();
        let root = real(temp.path()).unwrap().join("project");
        fs::create_dir(&root).unwrap();
        git(&root, &["init", "-q"]);
        fs::write(root.join("bom"), b"\xef\xbb\xbfold").unwrap();
        let write = |path: &str, contents: &str| {
            write_file(
                &json!({"cwd":root, "relativePath":path, "contents":contents}),
                |real| real.starts_with(&root),
            )
        };
        assert_eq!(write("bom", "new").unwrap()["relativePath"], "bom");
        assert_eq!(fs::read(root.join("bom")).unwrap(), b"\xef\xbb\xbfnew");
        assert_eq!(write("a/b/c", "x").unwrap()["relativePath"], "a/b/c");
        assert_eq!(
            write("../escape", "x").unwrap_err()["failure"],
            "workspace_path_outside_root"
        );
        for path in [".git/config", ".GIT/hooks/x", "git~1/config"] {
            assert_eq!(
                write(path, "x").unwrap_err()["failure"],
                "resolved_path_outside_root"
            );
        }
        let outside = write_file(
            &json!({"cwd":root, "relativePath":"x", "contents":""}),
            |_| false,
        );
        assert_eq!(
            outside.unwrap_err()["failure"],
            "workspace_path_outside_root"
        );
    }

    #[test]
    fn knows_project_tracked_and_managed_folders() {
        let temp = tempfile::tempdir().unwrap();
        let base = real(temp.path()).unwrap();
        let state = base.join("userdata");
        for dir in ["userdata", "project", "tracked", "worktrees/w", "other"] {
            fs::create_dir_all(base.join(dir)).unwrap();
        }
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE projection_projects(project_id TEXT, workspace_root TEXT, tracked_folders_json TEXT, deleted_at TEXT);
             CREATE TABLE orchestration_v2_projection_threads(project_id TEXT, payload_json TEXT, deleted_at TEXT);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO projection_projects VALUES('p',?1,?2,NULL)",
            [
                display(&base.join("project")),
                json!([{"path":base.join("tracked")}]).to_string(),
            ],
        )
        .unwrap();
        for dir in ["project", "tracked", "worktrees/w"] {
            assert!(
                known_workspace(&state, &db, &real(&base.join(dir)).unwrap()),
                "{dir}"
            );
        }
        assert!(!known_workspace(&state, &db, &base.join("other")));
    }
}
