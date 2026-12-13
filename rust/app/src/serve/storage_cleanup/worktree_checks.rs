//! Node's worktree removal safety checks. Nothing here deletes anything.

use std::{
    collections::HashSet,
    fs, io,
    io::Write,
    path::{Component, Path, PathBuf},
    process::{Command, Output, Stdio},
};

const OUTPUT_LIMIT: usize = 64 * 1024;
const STAGE_LIMIT: usize = 16 * 1024 * 1024;

pub(super) fn real(path: &Path) -> std::io::Result<PathBuf> {
    let path = fs::canonicalize(path)?;
    let text = path.to_string_lossy();
    // Git prints plain paths, never Windows verbatim ones.
    Ok(match text.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => rest.into(),
        _ => path,
    })
}

/// Why a thread's worktree must stay; `None` when these checks pass.
/// A check that cannot run keeps the worktree. The sweep and the removal run these one by one;
/// the tests run them together.
#[cfg(test)]
pub(super) fn keep_reason(
    worktree: &Path,
    branch: &str,
    keep_when: &str,
    roots: &[PathBuf],
    projects: &[PathBuf],
) -> Option<String> {
    inspect(worktree, branch, keep_when, roots, projects).unwrap_or_else(Some)
}

#[cfg(test)]
fn inspect(
    worktree: &Path,
    branch: &str,
    keep_when: &str,
    roots: &[PathBuf],
    projects: &[PathBuf],
) -> Check<Option<String>> {
    if let Some(reason) = path_reason(worktree, roots)? {
        return Ok(Some(reason.into()));
    }
    if holds_any(worktree, projects) {
        return Ok(Some("contains a project checkout".into()));
    }
    if branch_changed(worktree, Some(branch))? {
        return Ok(Some("repository or branch changed".into()));
    }
    if let Some(reason) = local_changes(worktree, keep_when)? {
        return Ok(Some(reason));
    }
    if let Some(reason) = registration(worktree)? {
        return Ok(Some(reason.into()));
    }
    if let Some(reason) =
        nested_repository(worktree, false).unwrap_or(Some("worktree could not be fully inspected"))
    {
        return Ok(Some(reason.into()));
    }
    let (force, reason) = submodules(worktree, keep_when);
    if reason.is_none() && force {
        // Walking submodule history takes time, and removal would be forced.
        return local_changes(worktree, keep_when);
    }
    Ok(reason)
}

/// The folders cleanup may remove worktrees from.
pub(super) fn managed_roots(
    default_dir: &Path,
    configured: &[&str],
    home: &Path,
    base_dir: &Path,
) -> Vec<PathBuf> {
    let mut wanted = vec![default_dir.to_owned()];
    // A git worktree's dev home is seeded from real data, so copied settings can
    // point at the developer's real worktrees.
    if !is_worktree_dev_home(base_dir) {
        for setting in configured {
            let expanded = match setting
                .strip_prefix("~/")
                .or_else(|| setting.strip_prefix("~\\"))
            {
                Some(rest) => home.join(rest),
                None if *setting == "~" => home.to_owned(),
                None => PathBuf::from(setting),
            };
            if expanded.is_absolute() {
                wanted.push(resolve_path(&expanded, ""));
            }
        }
    }
    let mut roots = Vec::new();
    for root in wanted.iter().filter_map(|dir| real(dir).ok()) {
        // Checked after resolving: a link can point at a filesystem root.
        if root.parent().is_some() && !roots.contains(&root) {
            roots.push(root);
        }
    }
    roots
}

fn is_worktree_dev_home(base_dir: &Path) -> bool {
    let base = resolve_path(base_dir, "");
    for directory in base.ancestors() {
        let git_path = directory.join(".git");
        let Ok(metadata) = fs::metadata(&git_path) else {
            continue;
        };
        if !metadata.is_file() {
            return false;
        }
        let contents = fs::read_to_string(&git_path).unwrap_or_default();
        let linked = contents
            .lines()
            .find_map(|line| line.trim().strip_prefix("gitdir:"))
            .is_some_and(|gitdir| {
                let gitdir = resolve_path(Path::new(""), gitdir.trim().replace('\\', "/"));
                let segments: Vec<_> = gitdir.components().collect();
                segments.len() >= 3 && segments[segments.len() - 2].as_os_str() == "worktrees"
            });
        return linked && key(&directory.join(".t3")) == key(&base);
    }
    false
}

/// Lexical `path.resolve`.
pub(super) fn resolve_path(base: &Path, path: impl AsRef<Path>) -> PathBuf {
    let mut resolved = PathBuf::new();
    for component in base.join(path).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            other => resolved.push(other),
        }
    }
    resolved
}

pub(super) fn key(path: &Path) -> PathBuf {
    let resolved = resolve_path(path, "");
    if cfg!(windows) {
        resolved.to_string_lossy().to_lowercase().into()
    } else {
        resolved
    }
}

pub(super) fn inside(root: &Path, target: &Path) -> bool {
    let (root, target) = (key(root), key(target));
    root != target && target.starts_with(root)
}

pub(super) fn same_path(left: &Path, right: &Path) -> bool {
    matches!((real(left), real(right)), (Ok(left), Ok(right)) if key(&left) == key(&right))
}

pub(super) type Check<T> = Result<T, String>;

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

pub(super) fn output(cwd: &Path, args: &[&str], stdin: Option<&[u8]>) -> Check<Output> {
    let mut child = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env("GIT_OPTIONAL_LOCKS", "0")
        // Untranslated diagnostics, which `branch_changed` matches.
        .env("LC_ALL", "C")
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(text)?;
    let pipe = child.stdin.take();
    // Written from another thread: git fills its output pipe while it reads.
    std::thread::scope(|scope| {
        if let (Some(mut pipe), Some(input)) = (pipe, stdin) {
            scope.spawn(move || pipe.write_all(input));
        }
        child.wait_with_output().map_err(text)
    })
}

fn failure(args: &[&str], stderr: &[u8]) -> String {
    let stderr = String::from_utf8_lossy(stderr);
    let first = stderr.trim().lines().next().unwrap_or("command failed");
    format!("git {}: {first}", args.join(" "))
}

pub(super) fn run(cwd: &Path, args: &[&str]) -> Check<String> {
    let result = output(cwd, args, None)?;
    if !result.status.success() {
        return Err(failure(args, &result.stderr));
    }
    Ok(String::from_utf8_lossy(&result.stdout).into_owned())
}

/// `None` when the output is too large to inspect.
fn limited(cwd: &Path, args: &[&str], limit: usize) -> Check<Option<String>> {
    Ok(Some(run(cwd, args)?).filter(|stdout| stdout.len() <= limit))
}

fn line(mut stdout: String) -> String {
    if stdout.ends_with('\n') {
        stdout.pop();
    }
    stdout
}

/// git-annex replaces `.git` with a symlink to the admin directory.
fn annexed(worktree: &Path) -> bool {
    let points_back = || -> io::Result<bool> {
        let admin = resolve_path(worktree, fs::read_link(worktree.join(".git"))?);
        let gitdir = fs::read_to_string(admin.join("gitdir"))?;
        let back = resolve_path(&admin, gitdir.trim());
        Ok(back
            .parent()
            .is_some_and(|parent| same_path(parent, worktree)))
    };
    points_back().unwrap_or(false)
}

pub(super) fn path_reason(worktree: &Path, roots: &[PathBuf]) -> Check<Option<&'static str>> {
    let resolved = resolve_path(worktree, "");
    let target = real(&resolved).map_err(text)?;
    let (Some(parent), Some(name)) = (resolved.parent(), resolved.file_name()) else {
        return Ok(Some("outside the managed worktree folder"));
    };
    if target != real(parent).map_err(text)?.join(name) {
        return Ok(Some("worktree is a symbolic link"));
    }
    if !roots.iter().any(|root| inside(root, &target)) {
        return Ok(Some("outside the managed worktree folder"));
    }
    Ok((!linked(&resolved)?).then_some("not a linked worktree"))
}

pub(super) fn linked(worktree: &Path) -> Check<bool> {
    match fs::metadata(worktree.join(".git")) {
        Ok(metadata) => Ok(metadata.is_file() || annexed(worktree)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(text(error)),
    }
}

/// Whether any of `paths` is the worktree or inside it, through either spelling of each.
pub(super) fn holds_any(worktree: &Path, projects: &[PathBuf]) -> bool {
    let mut worktrees = vec![resolve_path(worktree, "")];
    worktrees.extend(real(worktree).ok());
    projects.iter().any(|project| {
        let mut spellings = vec![resolve_path(project, "")];
        spellings.extend(real(project).ok());
        spellings.iter().any(|project| {
            worktrees
                .iter()
                .any(|tree| key(tree) == key(project) || inside(tree, project))
        })
    })
}

/// With no `branch`, any attached branch passes.
pub(super) fn branch_changed(cwd: &Path, branch: Option<&str>) -> Check<bool> {
    // `None` for a missing or non-repository directory.
    let read = |args: &[&str], allowed: i32| -> Check<Option<(bool, String)>> {
        let result = match output(cwd, args, None) {
            Ok(result) => result,
            Err(error) if cwd.exists() => return Err(error),
            Err(_) => return Ok(None),
        };
        if result.status.success() || result.status.code() == Some(allowed) {
            let stdout = String::from_utf8_lossy(&result.stdout).into_owned();
            return Ok(Some((result.status.success(), stdout)));
        }
        let stderr = String::from_utf8_lossy(&result.stderr).to_lowercase();
        if stderr.contains("not a git repository")
            || stderr.contains("gitfile does not point to a valid repository")
        {
            return Ok(None);
        }
        Err(failure(args, &result.stderr))
    };
    let Some((_, index)) = read(&["rev-parse", "--git-path", "index"], 0)? else {
        return Ok(true);
    };
    if resolve_path(cwd, format!("{}.lock", index.trim()))
        .try_exists()
        .map_err(text)?
    {
        return Err(
            "Git index is locked. Status will resume when the index lock is removed.".into(),
        );
    }
    let Some((attached, head)) = read(&["symbolic-ref", "--quiet", "HEAD"], 1)? else {
        return Ok(true);
    };
    if attached {
        let head = head.trim_matches(|c: char| c.is_ascii_whitespace());
        return Ok(branch.is_some_and(|branch| head.strip_prefix("refs/heads/") != Some(branch)));
    }
    // Removal drops a detached HEAD and any paused operation with it.
    let mut paths = vec!["rev-parse"];
    for state in [
        "rebase-merge",
        "rebase-apply",
        "MERGE_HEAD",
        "MERGE_AUTOSTASH",
        "BISECT_LOG",
    ] {
        paths.extend(["--git-path", state]);
    }
    let Some((_, states)) = read(&paths, 0)? else {
        return Ok(true);
    };
    for state in states.trim().lines() {
        if resolve_path(cwd, state).try_exists().map_err(text)? {
            return Ok(true);
        }
    }
    let unreachable = read(
        &[
            "rev-list",
            "--max-count=1",
            "HEAD",
            "--not",
            "--branches",
            "--remotes",
        ],
        0,
    )?;
    Ok(unreachable.is_none_or(|(_, commits)| !commits.trim().is_empty()))
}

pub(super) fn local_changes(cwd: &Path, keep_when: &str) -> Check<Option<String>> {
    let untracked = if keep_when == "tracked-changes" {
        "--untracked-files=no"
    } else {
        "--untracked-files=all"
    };
    let Some(status) = limited(
        cwd,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--ignore-submodules=none",
            untracked,
        ],
        OUTPUT_LIMIT,
    )?
    else {
        return Ok(Some("local changes exceed the inspection limit".into()));
    };
    let mut records = status.split('\0').filter(|record| !record.is_empty());
    let mut count = 0;
    while let Some(record) = records.next() {
        count += 1;
        // A rename or copy is followed by its source path.
        if record.bytes().take(2).any(|b| matches!(b, b'R' | b'C')) {
            records.next();
        }
    }
    if count > 0 {
        let files = if count == 1 { "file" } else { "files" };
        return Ok(Some(format!("has uncommitted changes ({count} {files})")));
    }
    if let Some(reason) = hidden_change(cwd)? {
        return Ok(Some(reason));
    }
    if keep_when != "any-local-files" {
        return Ok(None);
    }
    let Some(ignored) = limited(
        cwd,
        &[
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
            "-z",
        ],
        OUTPUT_LIMIT,
    )?
    else {
        return Ok(Some("ignored files exceed the inspection limit".into()));
    };
    Ok(ignored
        .split('\0')
        .find(|entry| {
            !entry.is_empty() && *entry != "node_modules/" && !entry.ends_with("/node_modules/")
        })
        .map(|file| format!("has ignored files ({file})")))
}

/// Git status and non-forced removal both skip assume-unchanged and skip-worktree files.
fn hidden_change(cwd: &Path) -> Check<Option<String>> {
    let sparse = run(
        cwd,
        &[
            "config",
            "--type=bool",
            "--default=false",
            "core.sparseCheckout",
        ],
    )?
    .trim()
        == "true";
    let index = run(cwd, &["-c", "core.quotePath=false", "ls-files", "-s", "-v"])?;
    let reason = |file: &str| {
        Ok(Some(format!(
            "has uncommitted changes hidden from git status ({file})"
        )))
    };
    let (mut files, mut links) = (Vec::new(), Vec::new());
    let mut flagged = 0;
    for entry in index.split('\n') {
        let Some((meta, file)) = entry.split_once('\t') else {
            continue;
        };
        let mut fields = meta.split(' ');
        let (Some(tag), Some(mode), Some(id)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        // Sparse checkouts flag every file outside the cone; Git unflags those on disk.
        let hidden = tag.bytes().all(|b| b.is_ascii_lowercase()) || (!sparse && tag == "S");
        if !hidden || mode == "160000" {
            continue;
        }
        flagged += 1;
        if flagged > 10_000 {
            return Ok(Some(
                "hidden tracked files exceed the inspection limit".into(),
            ));
        }
        // Quoted and undecodable names are not the path on disk.
        if file.starts_with('"') || file.contains('\u{FFFD}') {
            return reason(file);
        }
        let path = cwd.join(file);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                continue;
            }
            Err(error) => return Err(text(error)),
        };
        if metadata.is_file() {
            // Without core.symlinks a tracked link is a file holding its target.
            if mode == "120000" {
                links.push((id, file));
            } else {
                files.push((id, file));
            }
        } else if metadata.is_symlink() && mode == "120000" {
            // Hashing the path would hash the file the link points to.
            let target = fs::read_link(&path).map_err(text)?;
            let hashed = output(
                cwd,
                &["hash-object", "--stdin"],
                Some(target.as_os_str().as_encoded_bytes()),
            )?;
            if String::from_utf8_lossy(&hashed.stdout).trim() != id {
                return reason(file);
            }
        } else {
            return reason(file);
        }
    }
    for (entries, args) in [
        (files, &["hash-object", "--stdin-paths"][..]),
        (links, &["hash-object", "--no-filters", "--stdin-paths"][..]),
    ] {
        if entries.is_empty() {
            continue;
        }
        let paths: String = entries
            .iter()
            .map(|(_, file)| format!("{file}\n"))
            .collect();
        let hashed = output(cwd, args, Some(paths.as_bytes()))?;
        if !hashed.status.success() {
            return Err(failure(args, &hashed.stderr));
        }
        let hashed = String::from_utf8_lossy(&hashed.stdout);
        let mut ids = hashed.lines();
        for (id, file) in entries {
            if ids.next() != Some(id) {
                return reason(file);
            }
        }
    }
    Ok(None)
}

/// The refusals Node mirrors from `git worktree remove` before deleting itself.
#[cfg(test)]
fn registration(worktree: &Path) -> Check<Option<&'static str>> {
    let directory = |flag: &str| run(worktree, &["rev-parse", flag]).map(line);
    let admin = resolve_path(worktree, directory("--absolute-git-dir")?);
    let common = resolve_path(worktree, directory("--git-common-dir")?);
    let points_back = fs::read_to_string(admin.join("gitdir")).is_ok_and(|gitdir| {
        let back = resolve_path(&admin, gitdir.trim());
        back.file_name().is_some_and(|name| name == ".git")
            && back
                .parent()
                .is_some_and(|parent| same_path(parent, worktree))
    });
    let registered = points_back
        && admin
            .parent()
            .is_some_and(|parent| same_path(parent, &common.join("worktrees")));
    if !registered {
        return Ok(Some("not a registered worktree"));
    }
    // Only a confirmed absence of the lock file unlocks.
    match fs::metadata(admin.join("locked")) {
        Ok(_) => Ok(Some("cannot remove a locked working tree")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(text(error)),
    }
}

fn populated_submodules(cwd: &Path) -> Check<Option<Vec<PathBuf>>> {
    let listed = limited(
        cwd,
        &[
            "submodule",
            "foreach",
            "--recursive",
            "--quiet",
            r#"printf "%s\0" "$toplevel/$sm_path""#,
        ],
        OUTPUT_LIMIT,
    )?;
    Ok(listed.map(|listed| {
        listed
            .split('\0')
            .filter(|path| !path.is_empty())
            .map(|path| resolve_path(cwd, path))
            .collect()
    }))
}

/// A gitfile whose target is missing holds no repository data. An unreadable one counts.
fn dangling_gitfile(path: &Path, directory: &Path) -> bool {
    if !fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file()) {
        return false;
    }
    let Ok(contents) = fs::read_to_string(path) else {
        return false;
    };
    let Some(target) = contents
        .trim_end_matches(['\r', '\n'])
        .strip_prefix("gitdir: ")
        .filter(|target| !target.is_empty())
    else {
        return false;
    };
    // Statting a network path makes Windows sign in to its host with the user's credentials.
    let network = target
        .bytes()
        .take(2)
        .filter(|b| matches!(b, b'/' | b'\\'))
        .count()
        == 2;
    !network && matches!(directory.join(target).try_exists(), Ok(false))
}

#[cfg(test)]
thread_local! {
    /// Runs once at the end of the next walk, for tests of what changes during one.
    pub(super) static AFTER_WALK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = Default::default();
}

/// Git status omits ignored repositories, and worktree removal deletes them.
/// Registered submodules have their own recursive checks. A `plain` folder is not a checkout, so a
/// repository at its root counts like one below it.
pub(super) fn nested_repository(worktree: &Path, plain: bool) -> Check<Option<&'static str>> {
    const INCOMPLETE: Option<&str> = Some("worktree could not be fully inspected");
    let root = real(worktree).map_err(text)?;
    let mut repositories = HashSet::new();
    if !plain {
        repositories.insert(key(&root));
    }
    let mut module_stores = Vec::new();
    if !plain && root.join(".gitmodules").try_exists().map_err(text)? {
        let Some(submodules) = populated_submodules(&root)? else {
            return Ok(INCOMPLETE);
        };
        for submodule in submodules {
            repositories.insert(key(&submodule));
            repositories.insert(key(&submodule.join(".git")));
            module_stores.push(key(&submodule.join(".git").join("modules")));
        }
    }
    let mut pending = vec![root];
    let mut entries = 1;
    while let Some(target) = pending.pop() {
        let metadata = fs::symlink_metadata(&target).map_err(text)?;
        // Links and junctions are removed, never followed.
        if metadata.is_symlink() {
            continue;
        }
        if real(&target).map_err(text)? != target {
            return Ok(INCOMPLETE);
        }
        if !metadata.is_dir() {
            continue;
        }
        let mut names = Vec::new();
        for entry in fs::read_dir(&target).map_err(text)? {
            names.push(entry.map_err(text)?.file_name());
        }
        let has = |marker: &str| names.iter().any(|name| name.eq_ignore_ascii_case(marker));
        let bare = has("head") && has("objects") && has("refs");
        let checkout = names.iter().any(|name| {
            name.eq_ignore_ascii_case(".git") && !dangling_gitfile(&target.join(name), &target)
        });
        let here = key(&target);
        let registered = repositories.contains(&here)
            || module_stores.iter().any(|store| here.starts_with(store));
        if !registered && (checkout || bare) {
            return Ok(Some("contains a nested Git repository"));
        }
        entries += names.len();
        if entries > 2_000_000 {
            return Ok(INCOMPLETE);
        }
        pending.extend(names.iter().map(|name| target.join(name)));
    }
    #[cfg(test)]
    if let Some(changed) = AFTER_WALK.take() {
        changed();
    }
    Ok(None)
}

/// Whether removal must be forced, and why it must not happen.
pub(super) fn submodules(cwd: &Path, keep_when: &str) -> (bool, Option<String>) {
    match inspect_submodules(cwd, keep_when) {
        Ok(result) => result,
        Err(_) => (false, Some("submodules could not be inspected".into())),
    }
}

fn inspect_submodules(cwd: &Path, keep_when: &str) -> Check<(bool, Option<String>)> {
    let keep = |reason: &str| Ok((false, Some(reason.to_owned())));
    const LIMIT: &str = "submodule inspection exceeded the limit";
    let admin_of = |repository: &Path| -> Check<PathBuf> {
        run(repository, &["rev-parse", "--absolute-git-dir"])
            .map(|stdout| resolve_path(repository, line(stdout)))
    };
    let modules = admin_of(cwd)?.join("modules");
    let stored = modules.try_exists().map_err(text)?;
    if !stored && !cwd.join(".gitmodules").try_exists().map_err(text)? {
        return Ok((false, None));
    }
    let Some(paths) = populated_submodules(cwd)? else {
        return keep(LIMIT);
    };
    let mut pending = vec![modules];
    for submodule in &paths {
        pending.push(admin_of(submodule)?);
    }
    let mut visited = HashSet::new();
    let work_tree = cwd.to_string_lossy();
    while let Some(directory) = pending.pop() {
        if !directory.try_exists().map_err(text)? {
            continue;
        }
        if !visited.insert(real(&directory).map_err(text)?) {
            continue;
        }
        if visited.len() > 10_000 {
            return keep(LIMIT);
        }
        if !fs::metadata(&directory).map_err(text)?.is_dir() {
            return keep("submodule repository could not be inspected");
        }
        if directory.join("HEAD").try_exists().map_err(text)? {
            let git_dir = directory.to_string_lossy();
            let unpushed = run(
                cwd,
                &[
                    "--git-dir",
                    &git_dir,
                    "--work-tree",
                    &work_tree,
                    "rev-list",
                    "--max-count=1",
                    "HEAD",
                    // Checkpoint refs hold workspace snapshots, not commits a user could lose.
                    "--exclude=refs/t3/*",
                    "--all",
                    "--reflog",
                    "--not",
                    "--remotes",
                ],
            )?;
            if !unpushed.trim().is_empty() {
                return keep("submodule has commits not on a remote-tracking ref");
            }
            pending.push(directory.join("modules"));
        } else {
            for entry in fs::read_dir(&directory).map_err(text)? {
                pending.push(entry.map_err(text)?.path());
            }
        }
    }
    // Files are checked after the history walk, to shorten the gap before forced removal.
    for submodule in &paths {
        if let Some(changes) = local_changes(submodule, keep_when)? {
            return keep(&format!("submodule {changes}"));
        }
    }
    let force = stored || !paths.is_empty();
    if force && keep_when != "tracked-changes" {
        // Git status and foreach omit files inside deinitialized gitlink directories.
        let root = real(cwd).map_err(text)?;
        let populated: HashSet<_> = paths.iter().map(|path| key(path)).collect();
        let mut unchecked = Vec::new();
        for repository in std::iter::once(&root).chain(&paths) {
            let Some(index) = limited(repository, &["ls-files", "--stage", "-z"], STAGE_LIMIT)?
            else {
                return keep(LIMIT);
            };
            for entry in index.split('\0') {
                let Some((_, file)) = entry
                    .strip_prefix("160000 ")
                    .and_then(|entry| entry.split_once('\t'))
                else {
                    continue;
                };
                let submodule = resolve_path(repository, file);
                if !inside(&root, &submodule) {
                    return keep("submodules could not be inspected");
                }
                if !populated.contains(&key(&submodule)) && submodule.try_exists().map_err(text)? {
                    unchecked.push(submodule);
                }
            }
        }
        let mut inspected = unchecked.len();
        while let Some(target) = unchecked.pop() {
            if inspected > 10_000 {
                return keep(LIMIT);
            }
            if real(&target).map_err(text)? != target
                || !fs::metadata(&target).map_err(text)?.is_dir()
            {
                return keep("submodule has local files");
            }
            if target
                .file_name()
                .is_some_and(|name| name == "node_modules")
            {
                continue;
            }
            for entry in fs::read_dir(&target).map_err(text)? {
                inspected += 1;
                unchecked.push(entry.map_err(text)?.path());
            }
        }
    }
    Ok((force, None))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(cwd: &Path, args: &[&str]) {
        let output = Command::new("git")
            .current_dir(cwd)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "protocol.file.allow=always",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// A disposable repository with one linked worktree under a managed root.
    struct Fixture {
        temp: tempfile::TempDir,
        repo: PathBuf,
        root: PathBuf,
        tree: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let base = real(temp.path()).unwrap();
            let repo = base.join("repo");
            let root = base.join("worktrees");
            let tree = root.join("repo").join("feature");
            fs::create_dir_all(&repo).unwrap();
            git(&repo, &["init", "-q", "-b", "main"]);
            git(&repo, &["config", "core.autocrlf", "false"]);
            fs::write(repo.join("tracked.txt"), "one\n").unwrap();
            fs::write(repo.join(".gitignore"), "ignored/\nnode_modules/\n").unwrap();
            git(&repo, &["add", "."]);
            git(&repo, &["commit", "-qm", "one"]);
            let path = tree.to_str().unwrap();
            git(&repo, &["worktree", "add", "-q", "-b", "feature", path]);
            Self {
                temp,
                repo,
                root,
                tree,
            }
        }

        fn reason_for(&self, tree: &Path, keep_when: &str) -> Option<String> {
            keep_reason(
                tree,
                "feature",
                keep_when,
                std::slice::from_ref(&self.root),
                std::slice::from_ref(&self.repo),
            )
        }

        fn reason(&self) -> Option<String> {
            self.reason_for(&self.tree, "uncommitted-changes")
        }
    }

    fn is(reason: Option<String>, expected: &str) {
        assert_eq!(reason.as_deref(), Some(expected));
    }

    #[test]
    fn only_a_clean_linked_worktree_inside_a_managed_root_passes() {
        let f = Fixture::new();
        assert_eq!(f.reason(), None);
        // The project checkout is not a linked worktree.
        let base = real(f.temp.path()).unwrap();
        is(
            keep_reason(&f.repo, "main", "", &[base], &[]),
            "not a linked worktree",
        );
        is(
            keep_reason(&f.tree, "feature", "", std::slice::from_ref(&f.repo), &[]),
            "outside the managed worktree folder",
        );
        is(
            keep_reason(
                &f.tree,
                "feature",
                "",
                std::slice::from_ref(&f.root),
                &[f.tree.join("sub")],
            ),
            "contains a project checkout",
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_worktree_stays() {
        let f = Fixture::new();
        let alias = f.root.join("repo").join("alias");
        std::os::unix::fs::symlink(&f.tree, &alias).unwrap();
        is(f.reason_for(&alias, ""), "worktree is a symbolic link");
    }

    #[test]
    fn another_branch_or_unreachable_detached_commits_stay() {
        let f = Fixture::new();
        git(&f.tree, &["checkout", "-q", "--detach"]);
        assert_eq!(f.reason(), None);
        git(&f.tree, &["commit", "-qm", "lost", "--allow-empty"]);
        is(f.reason(), "repository or branch changed");
        git(&f.tree, &["checkout", "-q", "-b", "other"]);
        is(f.reason(), "repository or branch changed");
    }

    #[test]
    fn local_changes_stay_according_to_the_rule() {
        let f = Fixture::new();
        fs::write(f.tree.join("new.txt"), "x").unwrap();
        is(f.reason(), "has uncommitted changes (1 file)");
        assert_eq!(f.reason_for(&f.tree, "tracked-changes"), None);
        fs::remove_file(f.tree.join("new.txt")).unwrap();

        fs::create_dir_all(f.tree.join("node_modules")).unwrap();
        fs::write(f.tree.join("node_modules/dep"), "x").unwrap();
        assert_eq!(f.reason_for(&f.tree, "any-local-files"), None);
        fs::create_dir_all(f.tree.join("ignored")).unwrap();
        fs::write(f.tree.join("ignored/secret"), "x").unwrap();
        assert_eq!(f.reason(), None);
        is(
            f.reason_for(&f.tree, "any-local-files"),
            "has ignored files (ignored/)",
        );
    }

    #[test]
    fn a_change_hidden_from_git_status_stays() {
        for flag in ["--assume-unchanged", "--skip-worktree"] {
            let f = Fixture::new();
            git(&f.tree, &["update-index", flag, "tracked.txt"]);
            assert_eq!(f.reason(), None, "{flag}");
            fs::write(f.tree.join("tracked.txt"), "two\n").unwrap();
            is(
                f.reason(),
                "has uncommitted changes hidden from git status (tracked.txt)",
            );
        }
    }

    #[test]
    fn a_locked_or_unregistered_worktree_stays() {
        let f = Fixture::new();
        let tree = f.tree.to_str().unwrap();
        git(&f.repo, &["worktree", "lock", tree]);
        is(f.reason(), "cannot remove a locked working tree");
        git(&f.repo, &["worktree", "unlock", tree]);
        // A copy shares the `.git` file but the repository points at the original.
        let copy = f.root.join("repo").join("copy");
        fs::create_dir_all(&copy).unwrap();
        for name in [".git", ".gitignore", "tracked.txt"] {
            fs::copy(f.tree.join(name), copy.join(name)).unwrap();
        }
        is(f.reason_for(&copy, ""), "not a registered worktree");
    }

    #[test]
    fn a_nested_repository_stays() {
        let f = Fixture::new();
        let nested = f.tree.join("ignored/nested");
        fs::create_dir_all(&nested).unwrap();
        // A gitfile pointing nowhere holds no repository data.
        fs::write(nested.join(".git"), "gitdir: ../missing\n").unwrap();
        assert_eq!(f.reason(), None);
        fs::remove_file(nested.join(".git")).unwrap();
        git(&nested, &["init", "-q"]);
        is(f.reason(), "contains a nested Git repository");
    }

    #[test]
    fn a_submodule_with_unpushed_commits_stays() {
        let f = Fixture::new();
        let library = f.temp.path().join("library");
        fs::create_dir_all(&library).unwrap();
        git(&library, &["init", "-q", "-b", "main"]);
        git(&library, &["commit", "-qm", "one", "--allow-empty"]);
        let url = library.to_str().unwrap();
        git(&f.tree, &["submodule", "add", "-q", url, "lib"]);
        git(&f.tree, &["commit", "-qm", "submodule"]);
        assert_eq!(f.reason(), None);
        let lib = f.tree.join("lib");
        git(&lib, &["commit", "-qm", "local", "--allow-empty"]);
        git(&f.tree, &["commit", "-qam", "bump"]);
        is(
            f.reason(),
            "submodule has commits not on a remote-tracking ref",
        );
    }

    #[test]
    fn managed_roots_drop_unusable_settings_and_worktree_dev_homes() {
        let f = Fixture::new();
        let home = real(f.temp.path()).unwrap();
        let other = home.join("elsewhere");
        fs::create_dir_all(&other).unwrap();
        let top = home
            .ancestors()
            .last()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let configured = ["", "relative", "~/elsewhere", "~/missing", &top];
        assert_eq!(
            managed_roots(&f.root, &configured, &home, &home.join(".t3")),
            [f.root.clone(), other]
        );
        // A linked worktree's own dev home is seeded from real data.
        assert_eq!(
            managed_roots(&f.root, &configured, &home, &f.tree.join(".t3")),
            std::slice::from_ref(&f.root)
        );
    }
}
