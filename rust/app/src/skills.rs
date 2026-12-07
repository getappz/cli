use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use tempfile::{Builder, tempdir};
use url::Url;

type Result<T> = std::result::Result<T, String>;

const INSTRUCTIONS: &str = "SKILL.md";
const SOURCE: &str = ".t3-source.json";
const TEXT_LIMIT: u64 = 64 * 1024;
const FILE_LIMIT: u64 = 1024 * 1024;
const BUNDLE_LIMIT: u64 = 8 * 1024 * 1024;
const ENTRY_LIMIT: usize = 256;
const PATH_LIMIT: usize = 512;
const LIST_LIMIT: usize = 50;

#[derive(Deserialize, Serialize)]
pub(crate) struct SkillSummary {
    pub name: String,
    pub description: String,
}

#[derive(Serialize)]
pub(crate) struct LoadedSkill {
    pub name: String,
    pub description: String,
    pub instructions: String,
    pub files: Vec<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum Source {
    Folder {
        path: PathBuf,
    },
    Git {
        url: String,
        #[serde(rename = "ref")]
        reference: String,
        path: Option<String>,
        commit: String,
    },
}

fn io_error(path: &Path, error: io::Error) -> String {
    format!("{}: {error}", path.display())
}

fn linked(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    metadata.file_type().is_symlink()
}

fn checked(path: &Path, metadata: Metadata) -> Result<Metadata> {
    if linked(&metadata) {
        return Err(format!("Skill paths cannot be links: {}", path.display()));
    }
    Ok(metadata)
}

fn metadata(path: &Path) -> Result<Metadata> {
    checked(
        path,
        fs::symlink_metadata(path).map_err(|err| io_error(path, err))?,
    )
}

fn directory(path: &Path, metadata: Metadata) -> Result<PathBuf> {
    if !checked(path, metadata)?.is_dir() {
        return Err(format!("Expected a directory: {}", path.display()));
    }
    fs::canonicalize(path).map_err(|err| io_error(path, err))
}

fn library(state: &Path) -> Result<Option<PathBuf>> {
    let root = state.join("skills");
    match fs::symlink_metadata(&root) {
        Ok(metadata) => directory(&root, metadata).map(Some),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_error(&root, error)),
    }
}

fn windows_device(part: &str) -> bool {
    let stem = part.split('.').next().unwrap_or("").trim_end_matches(' ');
    let stem = stem.to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].into_iter().any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|suffix| {
            matches!(
                suffix,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    })
}

fn validate_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        || name.starts_with('-')
        || name.ends_with('-')
        || name.contains("--")
        || windows_device(name)
    {
        return Err(
            "Invalid skill name (expected lowercase letters, digits, and single hyphens)".into(),
        );
    }
    Ok(())
}

fn validate_file(path: &str) -> Result<()> {
    if path.len() > PATH_LIMIT
        || path.split('/').count() > 16
        || path.split('/').any(|part| {
            part.is_empty()
                || part.ends_with(['.', ' '])
                || part.eq_ignore_ascii_case(SOURCE)
                || part.eq_ignore_ascii_case(".git")
                || part
                    .chars()
                    .any(|ch| ch.is_control() || r#"\:<>"|?*"#.contains(ch))
                || windows_device(part)
        })
    {
        return Err("Invalid relative skill path".into());
    }
    Ok(())
}

fn bundle(root: &Path, name: &str) -> Result<PathBuf> {
    let missing = || format!("Skill '{name}' is not installed");
    let path = root.join(name);
    let dir = match fs::symlink_metadata(&path) {
        Ok(metadata) => directory(&path, metadata)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(missing()),
        Err(error) => return Err(io_error(&path, error)),
    };
    if !dir.starts_with(root) {
        return Err("Skill resolves outside the library".into());
    }
    Ok(dir)
}

fn open_file(path: &Path) -> Result<File> {
    if !metadata(path)?.is_file() {
        return Err(format!("Expected a regular skill file: {}", path.display()));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path).map_err(|err| io_error(path, err))?;
    let opened = file.metadata().map_err(|err| io_error(path, err))?;
    if !checked(path, opened)?.is_file() {
        return Err(format!("Expected a regular skill file: {}", path.display()));
    }
    Ok(file)
}

#[cfg(unix)]
fn open_resolved(path: &Path) -> Result<File> {
    use std::{
        ffi::CString,
        os::{
            fd::{AsRawFd, FromRawFd},
            unix::ffi::OsStrExt,
        },
        path::Component,
    };

    let mut parts = path.components().peekable();
    if parts.next() != Some(Component::RootDir) {
        return Err("Expected an absolute skill file path".into());
    }
    // Opening descendants relative to the pinned parent defeats directory swaps.
    let mut file = File::open("/").map_err(|err| io_error(path, err))?;
    while let Some(part) = parts.next() {
        let Component::Normal(name) = part else {
            return Err("Invalid resolved skill path".into());
        };
        let name = CString::new(name.as_bytes()).map_err(|_| "Invalid skill filename")?;
        let final_file = parts.peek().is_none();
        let flags = if final_file {
            libc::O_RDONLY | libc::O_NONBLOCK
        } else {
            #[cfg(any(target_os = "linux", target_os = "android"))]
            let mode = libc::O_PATH;
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            let mode = libc::O_RDONLY;
            mode | libc::O_DIRECTORY
        } | libc::O_NOFOLLOW
            | libc::O_CLOEXEC;
        // SAFETY: The parent is open, the name is NUL-terminated, and no create mode is needed.
        let fd = unsafe { libc::openat(file.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return Err(io_error(path, io::Error::last_os_error()));
        }
        // SAFETY: openat returned a fresh file descriptor and transferred ownership.
        file = unsafe { File::from_raw_fd(fd) };
    }
    if !file
        .metadata()
        .map_err(|err| io_error(path, err))?
        .is_file()
    {
        return Err(format!("Expected a regular skill file: {}", path.display()));
    }
    Ok(file)
}

#[cfg(windows)]
fn open_resolved(path: &Path) -> Result<File> {
    use std::{
        ffi::OsString,
        os::windows::{ffi::OsStringExt, io::AsRawHandle},
    };
    use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;

    let file = open_file(path)?;
    // Verify the opened handle in case a parent changed after path canonicalization.
    let mut buffer = vec![0; 512];
    loop {
        // SAFETY: The file handle is valid and the writable buffer has the stated size.
        let length = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle(),
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                0,
            )
        } as usize;
        if length == 0 {
            return Err(io_error(path, io::Error::last_os_error()));
        }
        if length < buffer.len() {
            let opened = OsString::from_wide(&buffer[..length]);
            if Path::new(&opened) != path {
                return Err("Opened skill file does not match its resolved path".into());
            }
            return Ok(file);
        }
        buffer.resize(length + 1, 0);
    }
}

fn bounded(reader: impl Read, limit: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "content is too large",
        ));
    }
    Ok(bytes)
}

fn write_new(target: &Path, bytes: &[u8]) -> Result<()> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)
        .and_then(|mut output| output.write_all(bytes))
        .map_err(|err| io_error(target, err))
}

fn text_file(root: &Path, relative: &str) -> Result<String> {
    let mut path = root.to_path_buf();
    for part in relative.split('/') {
        path.push(part);
        metadata(&path)?;
    }
    let resolved = fs::canonicalize(&path).map_err(|err| io_error(&path, err))?;
    let resolved_relative = resolved
        .strip_prefix(root)
        .map_err(|_| "File resolves outside the skill bundle")?;
    if relative != SOURCE {
        for part in resolved_relative.iter() {
            validate_file(part.to_str().ok_or("Skill filenames must be valid UTF-8")?)?;
        }
    }
    if relative == INSTRUCTIONS && resolved_relative != Path::new(INSTRUCTIONS) {
        return Err("Skill bundles must contain SKILL.md with that exact filename".into());
    }
    let bytes =
        bounded(open_resolved(&resolved)?, TEXT_LIMIT).map_err(|err| io_error(&path, err))?;
    String::from_utf8(bytes).map_err(|_| "Skill file is not valid UTF-8 text".into())
}

fn frontmatter(text: &str) -> Result<SkillSummary> {
    let mut lines = text.strip_prefix('\u{feff}').unwrap_or(text).lines();
    if lines.next() != Some("---") {
        return Err("SKILL.md must start with YAML front matter".into());
    }
    let mut yaml = String::new();
    for line in lines {
        if line == "---" {
            let summary: SkillSummary = serde_yaml_ng::from_str(&yaml)
                .map_err(|err| format!("Invalid SKILL.md front matter: {err}"))?;
            validate_name(&summary.name)?;
            if summary.description.trim().is_empty() || summary.description.chars().count() > 1024 {
                return Err("Skill description must contain 1–1024 characters".into());
            }
            return Ok(summary);
        }
        yaml.push_str(line);
        yaml.push('\n');
    }
    Err("SKILL.md front matter is missing a closing delimiter".into())
}

pub(crate) fn list(state: &Path, query: Option<&str>) -> Result<Vec<SkillSummary>> {
    catalog(state, query, LIST_LIMIT)
}

pub(crate) fn catalog(
    state: &Path,
    query: Option<&str>,
    limit: usize,
) -> Result<Vec<SkillSummary>> {
    let Some(root) = library(state)? else {
        return Ok(Vec::new());
    };
    let query = query.map(|query| query.to_lowercase());
    let mut skills = Vec::<SkillSummary>::new();
    for entry in fs::read_dir(&root).map_err(|err| io_error(&root, err))? {
        let entry = entry.map_err(|err| io_error(&root, err))?;
        let filename = entry.file_name();
        let Some(name) = filename.to_str().filter(|name| validate_name(name).is_ok()) else {
            continue;
        };
        let Ok(path) = bundle(&root, name) else {
            continue;
        };
        let Ok(summary) = text_file(&path, INSTRUCTIONS).and_then(|text| frontmatter(&text)) else {
            continue;
        };
        if summary.name != name
            || !query.as_ref().is_none_or(|query| {
                summary.name.contains(query) || summary.description.to_lowercase().contains(query)
            })
        {
            continue;
        }
        let location = skills.partition_point(|skill| skill.name < summary.name);
        if location < limit {
            skills.insert(location, summary);
            skills.truncate(limit);
        }
    }
    Ok(skills)
}

fn read_bundle(state: &Path, name: &str) -> Result<(PathBuf, Option<File>)> {
    validate_name(name)?;
    let root = library(state)?.ok_or_else(|| format!("Skill '{name}' is not installed"))?;
    let lock_path = root.join(".lock");
    let lock = match fs::symlink_metadata(&lock_path) {
        Ok(_) => {
            let lock = open_file(&lock_path)?;
            lock.lock_shared()
                .map_err(|err| io_error(&lock_path, err))?;
            Some(lock)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(io_error(&lock_path, error)),
    };
    Ok((bundle(&root, name)?, lock))
}

fn verified_instructions(root: &Path, name: &str) -> Result<(String, SkillSummary)> {
    let instructions = text_file(root, INSTRUCTIONS)?;
    let summary = frontmatter(&instructions)?;
    if summary.name != name {
        return Err("Installed skill name does not match SKILL.md".into());
    }
    Ok((instructions, summary))
}

pub(crate) fn load(state: &Path, name: &str) -> Result<LoadedSkill> {
    let (root, _lock) = read_bundle(state, name)?;
    load_bundle(&root, name)
}

fn load_bundle(root: &Path, name: &str) -> Result<LoadedSkill> {
    let (instructions, summary) = verified_instructions(root, name)?;
    let mut files = Vec::new();
    walk(
        root,
        "",
        false,
        &mut Budget::default(),
        &mut |_, path, metadata| {
            if metadata.is_file() && path != INSTRUCTIONS {
                files.push(path.to_owned());
            }
            Ok(())
        },
    )?;
    files.sort_unstable();
    Ok(LoadedSkill {
        name: summary.name,
        description: summary.description,
        instructions,
        files,
    })
}

pub(crate) fn read_file(state: &Path, name: &str, path: &str) -> Result<String> {
    validate_file(path)?;
    let (root, _lock) = read_bundle(state, name)?;
    verified_instructions(&root, name)?;
    text_file(&root, path)
}

pub(crate) fn show(state: &Path, name: &str) -> Result<(LoadedSkill, Option<Source>)> {
    let (root, _lock) = read_bundle(state, name)?;
    Ok((load_bundle(&root, name)?, source(&root)?))
}

fn source(root: &Path) -> Result<Option<Source>> {
    let path = root.join(SOURCE);
    match fs::symlink_metadata(&path) {
        Ok(_) => {
            let text = text_file(root, SOURCE)?;
            serde_json::from_str(&text)
                .map(Some)
                .map_err(|err| err.to_string())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_error(&path, error)),
    }
}

#[derive(Default)]
struct Budget {
    entries: usize,
    bytes: u64,
}

impl Budget {
    fn entry(&mut self) -> Result<()> {
        self.entries += 1;
        if self.entries > ENTRY_LIMIT {
            return Err("Skill bundle contains too many entries".into());
        }
        Ok(())
    }

    fn add_bytes(&mut self, size: u64) -> Result<()> {
        self.bytes += size;
        if self.bytes > BUNDLE_LIMIT {
            return Err("Skill bundle is too large".into());
        }
        Ok(())
    }
}

fn walk(
    root: &Path,
    relative: &str,
    importing: bool,
    budget: &mut Budget,
    entry: &mut impl FnMut(&Path, &str, &Metadata) -> Result<()>,
) -> Result<()> {
    let dir = root.join(relative);
    for item in fs::read_dir(&dir).map_err(|err| io_error(&dir, err))? {
        let item = item.map_err(|err| io_error(&dir, err))?;
        let filename = item.file_name();
        let name = filename
            .to_str()
            .ok_or("Skill filenames must be valid UTF-8")?;
        let path = item.path();
        let metadata = metadata(&path)?;
        if relative.is_empty() && ((importing && name == ".git") || (!importing && name == SOURCE))
        {
            continue;
        }
        let child = if relative.is_empty() {
            name.to_owned()
        } else {
            format!("{relative}/{name}")
        };
        validate_file(&child)?;
        budget.entry()?;
        if !metadata.is_dir() && !metadata.is_file() {
            return Err(format!("Unsupported skill file: {child}"));
        }
        entry(&path, &child, &metadata)?;
        if metadata.is_dir() {
            walk(root, &child, importing, budget, entry)?;
        }
    }
    Ok(())
}

fn lock_library(root: &Path) -> Result<File> {
    let path = root.join(".lock");
    match fs::symlink_metadata(&path) {
        Ok(metadata) => {
            if !checked(&path, metadata)?.is_file() {
                return Err("Skill library lock is not a regular file".into());
            }
        }
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            return Err(io_error(&path, error));
        }
        _ => {}
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|err| io_error(&path, err))?;
    file.lock().map_err(|err| io_error(&path, err))?;
    Ok(file)
}

pub(crate) fn add_folder(state: &Path, path: &Path) -> Result<String> {
    let root = directory(
        path,
        fs::symlink_metadata(path).map_err(|err| io_error(path, err))?,
    )?;
    install(state, &root, Source::Folder { path: root.clone() })
}

fn install(state: &Path, input: &Path, provenance: Source) -> Result<String> {
    let root = state.join("skills");
    fs::create_dir_all(&root).map_err(|err| io_error(&root, err))?;
    let root = library(state)?.ok_or("Skill library disappeared")?;
    if input.starts_with(&root) || root.starts_with(input) {
        return Err("Skill source and library directories overlap".into());
    }
    let staging = Builder::new()
        .prefix(".install-")
        .tempdir_in(&root)
        .map_err(|err| io_error(&root, err))?;
    let staged = staging.path().join("bundle");
    fs::create_dir(&staged).map_err(|err| io_error(&staged, err))?;
    let mut bytes = Budget::default();
    walk(
        input,
        "",
        true,
        &mut Budget::default(),
        &mut |path, relative, metadata| {
            let target = staged.join(relative);
            if metadata.is_dir() {
                return fs::create_dir(&target).map_err(|err| io_error(&target, err));
            }
            let content =
                bounded(open_resolved(path)?, FILE_LIMIT).map_err(|err| io_error(path, err))?;
            bytes.add_bytes(content.len() as u64)?;
            write_new(&target, &content)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = metadata.permissions().mode() & 0o111;
                if mode != 0 {
                    let mut permissions = fs::metadata(&target)
                        .map_err(|err| io_error(&target, err))?
                        .permissions();
                    permissions.set_mode(permissions.mode() | mode);
                    fs::set_permissions(&target, permissions)
                        .map_err(|err| io_error(&target, err))?;
                }
            }
            Ok(())
        },
    )?;
    let summary = frontmatter(&text_file(&staged, INSTRUCTIONS)?)?;
    let content = serde_json::to_vec_pretty(&provenance).map_err(|err| err.to_string())?;
    let source = staged.join(SOURCE);
    write_new(&source, &content)?;

    let _lock = lock_library(&root)?;
    let target = root.join(&summary.name);
    match fs::symlink_metadata(&target) {
        Ok(_) => return Err(format!("Skill '{}' is already installed", summary.name)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_error(&target, error)),
    }
    fs::rename(&staged, &target).map_err(|err| io_error(&target, err))?;
    Ok(summary.name)
}

pub(crate) fn remove(state: &Path, name: &str) -> Result<()> {
    validate_name(name)?;
    let root = library(state)?.ok_or_else(|| format!("Skill '{name}' is not installed"))?;
    let _lock = lock_library(&root)?;
    let target = bundle(&root, name)?;
    let trash = Builder::new()
        .prefix(".remove-")
        .tempdir_in(&root)
        .map_err(|err| io_error(&root, err))?;
    // Take the complete bundle out of the catalog before deleting its contents.
    fs::rename(&target, trash.path().join(name)).map_err(|err| io_error(&target, err))
}

pub(crate) fn add_git(
    state: &Path,
    url: &str,
    reference: Option<&str>,
    path: Option<&str>,
) -> Result<String> {
    let parsed = Url::parse(url).map_err(|_| "Invalid HTTPS Git URL")?;
    if parsed.scheme() != "https"
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(
            "Git sources require an HTTPS URL without credentials, query, or fragment".into(),
        );
    }
    import_git(state, parsed.as_str(), "https", reference, path)
}

fn git(repo: &Path, protocol: &str, args: &[&str], limit: u64) -> Result<Vec<u8>> {
    let mut command = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("GIT_")
        {
            command.env_remove(name);
        }
    }
    command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ALLOW_PROTOCOL", protocol)
        .arg("-C")
        .arg(repo)
        .args(["-c", "http.followRedirects=false"])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|err| format!("Starting Git: {err}"))?;
    let output = bounded(child.stdout.take().expect("piped Git stdout"), limit);
    if output.is_err() {
        let _ = child.kill();
    }
    let status = child
        .wait()
        .map_err(|err| format!("Waiting for Git: {err}"))?;
    let output = output.map_err(|err| format!("Git {}: {err}", args[0]))?;
    if !status.success() {
        return Err(format!("Git {} failed ({status})", args[0]));
    }
    Ok(output)
}

fn import_git(
    state: &Path,
    url: &str,
    protocol: &str,
    reference: Option<&str>,
    path: Option<&str>,
) -> Result<String> {
    if let Some(path) = path {
        validate_file(path)?;
    }
    let reference = reference.unwrap_or("HEAD");
    if reference.starts_with(['-', '+']) {
        return Err("Invalid Git ref".into());
    }
    let scratch = tempdir().map_err(|err| format!("Creating Git staging directory: {err}"))?;
    let repo = scratch.path().join("repo");
    let bundle = scratch.path().join("bundle");
    fs::create_dir(&repo).map_err(|err| io_error(&repo, err))?;
    fs::create_dir(&bundle).map_err(|err| io_error(&bundle, err))?;
    let bundle = fs::canonicalize(&bundle).map_err(|err| io_error(&bundle, err))?;
    git(
        &repo,
        protocol,
        &["init", "--bare", "--quiet", "--template="],
        1024,
    )?;
    git(
        &repo,
        protocol,
        &["check-ref-format", "--allow-onelevel", reference],
        1024,
    )
    .map_err(|_| "Invalid Git ref")?;
    // shortcut: fetches a shallow pack, use bounded pack transport if installing from untrusted high-volume repositories.
    git(
        &repo,
        protocol,
        &[
            "fetch",
            "--quiet",
            "--depth=1",
            "--no-tags",
            "--",
            url,
            reference,
        ],
        1024,
    )?;
    let commit = git(
        &repo,
        protocol,
        &["rev-parse", "--verify", "FETCH_HEAD^{commit}"],
        128,
    )?;
    let commit = std::str::from_utf8(&commit)
        .map_err(|_| "Invalid Git commit")?
        .trim();
    if !matches!(commit.len(), 40 | 64) || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Invalid Git commit".into());
    }
    let tree = path.map_or_else(|| commit.to_owned(), |path| format!("{commit}:{path}"));
    let entries = git(
        &repo,
        protocol,
        &["ls-tree", "--long", "-r", "-z", &tree],
        (ENTRY_LIMIT * (PATH_LIMIT + 128)) as u64,
    )?;
    let mut budget = Budget::default();
    for row in entries
        .split(|byte| *byte == 0)
        .filter(|row| !row.is_empty())
    {
        let row = std::str::from_utf8(row).map_err(|_| "Skill filenames must be valid UTF-8")?;
        let (header, file) = row.split_once('\t').ok_or("Invalid Git tree entry")?;
        let parts: Vec<_> = header.split_ascii_whitespace().collect();
        let [mode @ ("100644" | "100755"), "blob", oid, length] = parts.as_slice() else {
            return Err(format!(
                "Unsupported Git skill file (links and submodules are refused): {file}"
            ));
        };
        validate_file(file)?;
        budget.entry()?;
        let length: u64 = length.parse().map_err(|_| "Invalid Git blob length")?;
        if length > FILE_LIMIT {
            return Err(format!("Git skill file is too large: {file}"));
        }
        budget.add_bytes(length)?;
        let target = bundle.join(file);
        let parent = target.parent().expect("staged Git file has a parent");
        fs::create_dir_all(parent).map_err(|err| io_error(parent, err))?;
        if fs::canonicalize(parent).map_err(|err| io_error(parent, err))? != parent {
            return Err(format!("Conflicting Git skill path: {file}"));
        }
        let data = git(&repo, protocol, &["cat-file", "blob", oid], length)?;
        write_new(&target, &data)?;
        #[cfg(unix)]
        if *mode == "100755" {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = fs::metadata(&target)
                .map_err(|err| io_error(&target, err))?
                .permissions();
            permissions.set_mode(permissions.mode() | 0o111);
            fs::set_permissions(&target, permissions).map_err(|err| io_error(&target, err))?;
        }
        let _ = mode;
    }
    install(
        state,
        &bundle,
        Source::Git {
            url: url.to_owned(),
            reference: reference.to_owned(),
            path: path.map(str::to_owned),
            commit: commit.to_owned(),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_the_selected_git_commit_and_preserves_the_subdirectory_bundle() {
        let scratch = tempdir().unwrap();
        let repo = scratch.path().join("git with spaces");
        let selected = repo.join("skills/selected");
        fs::create_dir_all(selected.join("references/deeper")).unwrap();
        fs::write(
            selected.join("SKILL.md"),
            "---\nname: git-fixture\ndescription: Local Git fixture\n---\nFixture instructions\n",
        )
        .unwrap();
        fs::write(selected.join("references/deeper/data.bin"), [0, 0xff, 0x10]).unwrap();
        fs::write(repo.join("unrelated.txt"), "outside the bundle").unwrap();
        git(
            &repo,
            "file",
            &["init", "--quiet", "--template=", "-b", "main"],
            1024,
        )
        .unwrap();
        git(&repo, "file", &["add", "--all"], 1024).unwrap();
        git(
            &repo,
            "file",
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--quiet",
                "-m",
                "fixture",
            ],
            1024,
        )
        .unwrap();
        let head = git(&repo, "file", &["rev-parse", "HEAD"], 128).unwrap();
        let head = std::str::from_utf8(&head).unwrap().trim();
        let state = scratch.path().join("state");
        let url = Url::from_directory_path(&repo).unwrap();
        let name = import_git(
            &state,
            url.as_str(),
            "file",
            Some("main"),
            Some("skills/selected"),
        )
        .unwrap();
        assert_eq!(name, "git-fixture");
        let (
            _,
            Some(Source::Git {
                commit,
                reference,
                path,
                ..
            }),
        ) = show(&state, &name).unwrap()
        else {
            panic!("expected Git provenance");
        };
        assert_eq!(commit, head);
        assert_eq!(reference, "main");
        assert_eq!(path.as_deref(), Some("skills/selected"));
        let installed = state.join("skills/git-fixture");
        assert_eq!(
            fs::read(installed.join("references/deeper/data.bin")).unwrap(),
            [0, 0xff, 0x10]
        );
        assert!(!installed.join("unrelated.txt").exists());
        assert!(
            add_git(&state, url.as_str(), None, None)
                .unwrap_err()
                .contains("HTTPS")
        );
    }
}
