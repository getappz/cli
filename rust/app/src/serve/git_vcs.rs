use super::issues::gitlab::{ReadCommandError, spawn_read_with_limit};
use super::{git_branch, git_pr};
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    io::{Read, Seek, Write},
    path::{Component, Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

const GIT_CMD_TIMEOUT: Duration = Duration::from_secs(60);
const GIT_OUTPUT_LIMIT: u64 = 16 * 1024 * 1024;

fn now_iso() -> String {
    DateTime::<Utc>::from(SystemTime::now()).to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub(crate) fn git_cmd(
    cwd: &Path,
    args: &[&str],
) -> std::result::Result<(i32, String, String), String> {
    git_cmd_input(cwd, args, None)
}

pub(super) fn git_cmd_input(
    cwd: &Path,
    args: &[&str],
    input: Option<&[u8]>,
) -> std::result::Result<(i32, String, String), String> {
    git_cmd_env(cwd, args, input, None)
}

/// `git` with its own deadline, for a commit, fetch or checkout that may run for minutes.
pub(super) fn git_cmd_timeout(
    cwd: &Path,
    args: &[&str],
    timeout: Duration,
) -> std::result::Result<(i32, String, String), String> {
    git_run(cwd, args, None, None, timeout)
}

/// `index` replaces the repository's index for this command.
pub(super) fn git_cmd_env(
    cwd: &Path,
    args: &[&str],
    input: Option<&[u8]>,
    index: Option<&Path>,
) -> std::result::Result<(i32, String, String), String> {
    git_run(cwd, args, input, index, GIT_CMD_TIMEOUT)
}

pub(super) fn git_run(
    cwd: &Path,
    args: &[&str],
    input: Option<&[u8]>,
    index: Option<&Path>,
    timeout: Duration,
) -> std::result::Result<(i32, String, String), String> {
    git_run_cancelled(cwd, args, input, index, timeout, &|| false)
}

pub(super) fn git_run_cancelled(
    cwd: &Path,
    args: &[&str],
    input: Option<&[u8]>,
    index: Option<&Path>,
    timeout: Duration,
    cancelled: &dyn Fn() -> bool,
) -> std::result::Result<(i32, String, String), String> {
    if cancelled() {
        return Err("git command canceled".into());
    }
    // A file, so that a large input cannot deadlock against the output pipes.
    let input = match input {
        None => Stdio::null(),
        Some(bytes) => tempfile::tempfile()
            .and_then(|mut file| {
                file.write_all(bytes)?;
                file.rewind()?;
                Ok(file.into())
            })
            .map_err(|e| format!("Failed to prepare git input: {e}"))?,
    };
    let mut cmd = git_command(cwd, args);
    cmd.stdin(input)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(index) = index {
        cmd.env("GIT_INDEX_FILE", index);
    }
    command_output(&mut cmd, timeout, cancelled)
}

pub(super) fn git_read_cancelled(
    cwd: &Path,
    args: &[&str],
    cancelled: &dyn Fn() -> bool,
) -> Result<Output, ReadCommandError> {
    git_read_env_cancelled(cwd, args, None, None, cancelled)
}

pub(super) fn git_read_env_cancelled(
    cwd: &Path,
    args: &[&str],
    input: Option<&str>,
    index: Option<&Path>,
    cancelled: &dyn Fn() -> bool,
) -> Result<Output, ReadCommandError> {
    let mut command = git_command(cwd, args);
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", index);
    }
    spawn_read_with_limit(
        command,
        input,
        GIT_CMD_TIMEOUT,
        GIT_OUTPUT_LIMIT,
        cancelled,
    )
}

fn git_command(cwd: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new("git");
    cmd.args(args)
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0");
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
    ] {
        cmd.env_remove(key);
    }
    cmd
}

pub(super) fn command_output(
    cmd: &mut Command,
    timeout: Duration,
    cancelled: &dyn Fn() -> bool,
) -> std::result::Result<(i32, String, String), String> {
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn git: {e}"))?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let read_pipe = |pipe: Option<std::process::ChildStdout>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(p) = pipe {
                let _ = p.take(GIT_OUTPUT_LIMIT).read_to_end(&mut buf);
            }
            buf
        })
    };
    let read_err = |pipe: Option<std::process::ChildStderr>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(p) = pipe {
                let _ = p.take(GIT_OUTPUT_LIMIT).read_to_end(&mut buf);
            }
            buf
        })
    };
    let out_thread = read_pipe(stdout_pipe);
    let err_thread = read_err(stderr_pipe);
    let deadline = Instant::now() + timeout;
    let status = loop {
        if cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            let _ = out_thread.join();
            let _ = err_thread.join();
            return Err("git command canceled".into());
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_thread.join();
                let _ = err_thread.join();
                return Err("git command timed out".to_owned());
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_thread.join();
                let _ = err_thread.join();
                return Err(format!("Failed to wait for git: {e}"));
            }
        }
    };
    let stdout_bytes = out_thread.join().unwrap_or_default();
    let stderr_bytes = err_thread.join().unwrap_or_default();
    let code = status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&stdout_bytes).into_owned();
    let stderr = String::from_utf8_lossy(&stderr_bytes).into_owned();
    Ok((code, stdout, stderr))
}

pub(crate) fn git_error(operation: &str, command: &str, cwd: &str, detail: &str, code: Option<i32>) -> Value {
    let lower = detail.to_ascii_lowercase();
    let reason = if lower.contains("not a git repository") {
        Some("not_a_repository")
    } else if lower.contains("already exists") && lower.contains("branch") {
        Some("branch_already_exists")
    } else if lower.contains("already used by worktree") || lower.contains("checked out at") {
        Some("branch_checked_out_in_worktree")
    } else if lower.contains("authentication failed") || lower.contains("could not read username") {
        Some("authentication_failed")
    } else if lower.contains("rejected") && lower.contains("push") {
        Some("push_rejected_by_remote")
    } else {
        None
    };
    let mut err = json!({
        "_tag": "GitCommandError",
        "operation": operation,
        "command": command,
        "cwd": cwd,
        "detail": detail.trim(),
    });
    if let Some(c) = code {
        err["exitCode"] = json!(c);
    }
    if let Some(r) = reason {
        err["reason"] = json!(r);
    }
    err
}

fn is_git_repo(cwd: &Path) -> bool {
    cwd.is_dir()
        && git_cmd(cwd, &["rev-parse", "--is-inside-work-tree"])
            .is_ok_and(|(c, out, _)| c == 0 && out.trim() == "true")
}

fn current_branch(cwd: &Path) -> Option<String> {
    let (code, out, _) = git_cmd(cwd, &["rev-parse", "--abbrev-ref", "HEAD"]).ok()?;
    if code != 0 {
        return None;
    }
    let name = out.trim();
    if name.is_empty() || name == "HEAD" {
        None
    } else {
        Some(name.to_owned())
    }
}

pub(super) fn default_branch(cwd: &Path) -> Option<String> {
    if let Ok((0, out, _)) = git_cmd(cwd, &["symbolic-ref", "refs/remotes/origin/HEAD", "--short"]) {
        let trimmed = out.trim().strip_prefix("origin/").unwrap_or(out.trim());
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    for candidate in ["main", "master"] {
        if git_cmd(cwd, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{candidate}")])
            .is_ok_and(|(c, _, _)| c == 0)
        {
            return Some(candidate.to_owned());
        }
    }
    None
}

/// Commits on `branch` since the base it was most likely cut from.
fn ahead_of_base(read: &dyn Fn(&[&str]) -> Option<String>, branch: &str) -> u64 {
    git_branch::base_with_read(read, branch, false)
        .and_then(|base| {
            let range = format!("{}..HEAD", base.reference);
            read(&["rev-list", "--count", "--end-of-options", &range])
        })
        .and_then(|out| out.trim().parse().ok())
        .unwrap_or(0)
}

fn has_primary_remote(cwd: &Path) -> bool {
    git_cmd(cwd, &["remote"])
        .is_ok_and(|(c, out, _)| c == 0 && out.lines().any(|l| !l.trim().is_empty()))
}

pub(crate) fn remote_url(cwd: &Path, name: &str) -> Option<String> {
    let (0, out, _) = git_cmd(cwd, &["remote", "get-url", name]).ok()? else {
        return None;
    };
    Some(out.trim().to_owned()).filter(|url| !url.is_empty())
}

pub(crate) fn origin_remote_url(cwd: &Path) -> Option<String> {
    if let Some(url) = remote_url(cwd, "origin") {
        return Some(url);
    }
    if let Ok((0, out, _)) = git_cmd(cwd, &["remote"]) {
        if let Some(first) = out.lines().map(str::trim).find(|l| !l.is_empty()) {
            if let Ok((0, u, _)) = git_cmd(cwd, &["remote", "get-url", first]) {
                let u = u.trim();
                if !u.is_empty() {
                    return Some(u.to_owned());
                }
            }
        }
    }
    None
}

pub(super) fn handle(
    tag: &str,
    payload: &Value,
    ref_cache: &RefCache,
) -> std::result::Result<Value, Value> {
    let cwd_str = payload["cwd"].as_str().unwrap_or("").trim();
    if cwd_str.is_empty() {
        return Err(git_error(tag, "git", "", "Missing cwd", None));
    }
    let cwd = Path::new(cwd_str);
    match tag {
        "vcs.init" => vcs_init(cwd, cwd_str),
        "vcs.refreshBranch" => Ok(Value::Null),
        "vcs.refreshStatus" => vcs_refresh_status(cwd, true).map(|mut status| {
            git_pr::apply(cwd, &mut status, default_branch(cwd), true);
            if let Some(digest) = refs_digest(cwd, &|| false) {
                // A client that reloads for a new digest must not get the older list.
                ref_cache.invalidate();
                status["refsDigest"] = digest.into();
            }
            status
        }),
        "vcs.listRefs" => vcs_list_refs(cwd, payload, ref_cache),
        "vcs.createRef" => vcs_create_ref(cwd, cwd_str, payload),
        "vcs.switchRef" => vcs_switch_ref(cwd, cwd_str, payload),
        "vcs.pull" => vcs_pull(cwd, cwd_str),
        "vcs.createWorktree" => vcs_create_worktree(cwd, cwd_str, payload),
        "vcs.removeWorktree" => vcs_remove_worktree(cwd, cwd_str, payload),
        "review.getBranchCommits" => review_branch_commits(cwd, cwd_str, payload),
        "review.getDiffPreview" => review_diff_preview(cwd, cwd_str, payload),
        "review.getDiffFileContents" => review_diff_file_contents(cwd, cwd_str, payload),
        "git.resolvePullRequest" => git_resolve_pull_request(cwd, cwd_str, payload),
        "git.preparePullRequestThread" => git_prepare_pull_request_thread(cwd, cwd_str, payload),
        _ => Err(git_error(
            tag,
            "git",
            cwd_str,
            "Unsupported git operation",
            None,
        )),
    }
}

fn vcs_init(cwd: &Path, cwd_str: &str) -> std::result::Result<Value, Value> {
    if !cwd.is_dir() {
        fs::create_dir_all(cwd)
            .map_err(|e| git_error("vcs.init", "git init", cwd_str, &e.to_string(), None))?;
    }
    let (code, _, stderr) = git_cmd(cwd, &["init"])
        .map_err(|e| git_error("vcs.init", "git init", cwd_str, &e, None))?;
    if code != 0 {
        return Err(git_error("vcs.init", "git init", cwd_str, &stderr, Some(code)));
    }
    Ok(Value::Null)
}

/// Changes when the refs, `HEAD`, the shallow boundary or a worktree does, so a client can tell
/// whether its branch list still holds. `None` when they cannot all be read.
pub(super) fn refs_digest(cwd: &Path, cancelled: &dyn Fn() -> bool) -> Option<String> {
    let read = |args: &[&str]| {
        let output = git_read_cancelled(cwd, args, cancelled).ok()?;
        Some((
            output.status.code()?,
            String::from_utf8_lossy(&output.stdout).into_owned(),
        ))
    };
    let read_success = |args: &[&str]| read(args).filter(|(code, _)| *code == 0);
    let (_, refs) = read_success(&["show-ref", "--head"])?;
    // Exit 1 is a detached head.
    let (code, head) = read(&["symbolic-ref", "--quiet", "HEAD"])?;
    if code > 1 {
        return None;
    }
    let (_, common) = read_success(&["rev-parse", "--git-common-dir"])?;
    let shallow = match fs::read_to_string(cwd.join(common.trim()).join("shallow")) {
        Ok(shallow) => shallow,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(_) => return None,
    };
    let (_, worktrees) = read_success(&["worktree", "list", "--porcelain"])?;
    let snapshot = [refs, head, shallow, worktrees].join("\0");
    let digest = Sha256::digest(snapshot.as_bytes());
    Some(digest.iter().take(16).map(|byte| format!("{byte:02x}")).collect())
}

/// `with_changes` adds the branch's totals since its base, which costs more Git processes.
pub(super) fn vcs_refresh_status(
    cwd: &Path,
    with_changes: bool,
) -> std::result::Result<Value, Value> {
    vcs_refresh_status_with_cancel(cwd, with_changes, None)
}

pub(super) fn vcs_refresh_status_with_cancel(
    cwd: &Path,
    with_changes: bool,
    cancelled: Option<&dyn Fn() -> bool>,
) -> std::result::Result<Value, Value> {
    // No optional locks: rewriting the index would look like a change to a status stream.
    let args = [
        "--no-optional-locks",
        "status",
        "--porcelain=v2",
        "--branch",
    ];
    let read = |args: &[&str]| match cancelled {
        Some(cancelled) => git_read_cancelled(cwd, args, cancelled)
            .ok()
            .filter(|out| out.status.success() && !cancelled())
            .map(|out| String::from_utf8_lossy(&out.stdout).into_owned()),
        None => git_cmd(cwd, args)
            .ok()
            .and_then(|(code, out, _)| (code == 0).then_some(out)),
    };
    let Some(status_out) = read(&args) else {
        return Ok(json!({
            "isRepo": false,
            "hasPrimaryRemote": false,
            "isDefaultRef": false,
            "refName": null,
            "hasWorkingTreeChanges": false,
            "workingTree": { "files": [], "insertions": 0, "deletions": 0 },
            "hasUpstream": false,
            "aheadCount": 0,
            "behindCount": 0,
            "pr": null
        }));
    };
    let mut branch: Option<String> = None;
    let mut has_upstream = false;
    let mut ahead = 0u64;
    let mut behind = 0u64;
    let mut has_tracked_changes = false;
    let mut files_map: HashMap<String, (u64, u64)> = HashMap::new();

    for line in status_out.lines() {
        if let Some(rest) = line.strip_prefix("# branch.head ") {
            let b = rest.trim();
            if !b.is_empty() && b != "(detached)" {
                branch = Some(b.to_owned());
            }
        } else if line.starts_with("# branch.upstream ") {
            has_upstream = true;
        } else if let Some(rest) = line.strip_prefix("# branch.ab ") {
            for part in rest.split_whitespace() {
                if let Some(a) = part.strip_prefix('+') {
                    ahead = a.parse::<u64>().unwrap_or(0);
                } else if let Some(b) = part.strip_prefix('-') {
                    behind = b.parse::<u64>().unwrap_or(0);
                }
            }
        } else if let Some(path) = line.strip_prefix("? ") {
            let p = path.trim();
            if !p.is_empty() {
                files_map.entry(p.to_owned()).or_insert((0, 0));
            }
        } else if !line.starts_with('#') && !line.trim().is_empty() {
            has_tracked_changes = true;
        }
    }

    let root = git_cmd(cwd, &["rev-parse", "--show-toplevel"])
        .ok()
        .filter(|(c, _, _)| *c == 0)
        .map(|(_, o, _)| o.trim().to_owned());
    let default_ref = default_branch(cwd);
    let is_default = branch.is_some() && branch == default_ref;
    let has_remote = has_primary_remote(cwd);
    let mut ahead_of_default = 0;
    if let Some(branch) = &branch {
        if !has_upstream {
            ahead = ahead_of_base(&read, branch);
        }
        if !is_default {
            ahead_of_default = if has_upstream {
                ahead_of_base(&read, branch)
            } else {
                ahead
            };
        }
    }

    if has_tracked_changes {
        let has_head = git_cmd(cwd, &["rev-parse", "--verify", "HEAD"]).is_ok_and(|(c, _, _)| c == 0);
        let diff_args: &[&str] = if has_head {
            &["--no-optional-locks", "diff", "--numstat", "HEAD"]
        } else {
            &["--no-optional-locks", "diff", "--numstat", "--cached"]
        };
        if let Some(out) = read(diff_args) {
            for line in out.lines() {
                let mut parts = line.splitn(3, '\t');
                let ins = parts.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
                let del = parts.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
                if let Some(path) = parts.next() {
                    let entry = files_map.entry(path.to_owned()).or_insert((0, 0));
                    entry.0 += ins;
                    entry.1 += del;
                }
            }
        }
    }
    let mut total_ins = 0u64;
    let mut total_del = 0u64;
    let mut files = Vec::with_capacity(files_map.len());
    for (path, (ins, del)) in &files_map {
        total_ins += ins;
        total_del += del;
        files.push(json!({ "path": path, "insertions": ins, "deletions": del }));
    }
    let has_changes = !files.is_empty();
    let branch_changes = root.as_deref().filter(|_| with_changes).and_then(|root| {
        // A moved HEAD or other untracked names are counted again despite a failure.
        let lines = |prefix: &str| {
            status_out
                .lines()
                .filter(|line| line.starts_with(prefix))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let (head, untracked) = (lines("# branch.oid "), lines("? "));
        git_branch::changes(Path::new(root), branch.as_deref(), &head, &untracked, cancelled)
    });

    let mut working_tree = json!({
        "files": files,
        "insertions": total_ins,
        "deletions": total_del,
    });
    if let Some(r) = root {
        working_tree["rootPath"] = json!(r);
    }

    // The branch's own remote, then origin.
    let provider = has_remote
        .then(|| {
            branch
                .as_deref()
                .and_then(|branch| {
                    let key = format!("branch.{branch}.remote");
                    let (0, out, _) = git_cmd(cwd, &["config", "--get", &key]).ok()? else {
                        return None;
                    };
                    Some(out.trim().to_owned()).filter(|name| !name.is_empty())
                })
                .and_then(|name| remote_url(cwd, &name))
                .or_else(|| remote_url(cwd, "origin"))
        })
        .flatten()
        .and_then(|url| super::forge_probe::provider_info(cwd, &url));

    let mut status = json!({
        "isRepo": true,
        "hasPrimaryRemote": has_remote,
        "isDefaultRef": is_default,
        "refName": branch,
        "hasWorkingTreeChanges": has_changes,
        "workingTree": working_tree,
        "hasUpstream": has_upstream,
        "aheadCount": ahead,
        "behindCount": behind,
        "aheadOfDefaultCount": ahead_of_default,
        "pr": null
    });
    if let Some(provider) = provider {
        status["sourceControlProvider"] = provider;
    }
    if let Some(changes) = branch_changes {
        status["branchChanges"] = changes;
    }
    Ok(status)
}

pub(crate) fn loose_head_stamp(git: &Path) -> Option<(String, Option<String>)> {
    let head = fs::read_to_string(git.join("HEAD")).ok()?;
    let reference = loose_head_target(git, &head)?;
    Some((head, reference))
}

fn loose_head_target(git: &Path, head: &str) -> Option<Option<String>> {
    for unsupported in ["commondir", "reftable"] {
        if git.join(unsupported).try_exists().ok()? {
            return None;
        }
    }
    let reference = head.trim_end().strip_prefix("ref: ")?;
    if !reference.starts_with("refs/heads/")
        || reference.contains(['\\', ':'])
        || !Path::new(reference)
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
    {
        return None;
    }
    let target = match fs::read_to_string(git.join(reference)) {
        Ok(target) if !target.starts_with("ref:") => Some(target),
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && !git.join("packed-refs").try_exists().ok()? =>
        {
            None
        }
        _ => return None,
    };
    Some(target)
}

#[derive(Default)]
pub(super) struct RefCache(Mutex<RefCacheState>);

#[derive(Default)]
struct RefCacheState {
    generation: u64,
    entries: VecDeque<(PathBuf, Arc<RefSnapshot>)>,
}

struct RefSnapshot {
    started: Instant,
    git_dir: PathBuf,
    head: Option<Vec<u8>>,
    loose_head_target: Option<Option<String>>,
    is_at_root: bool,
    remotes: String,
    rows: String,
}

impl RefCache {
    pub(super) fn invalidate(&self) {
        let mut cache = self.0.lock().unwrap_or_else(|error| error.into_inner());
        cache.generation = cache.generation.wrapping_add(1);
        cache.entries.clear();
    }

    fn read(&self, cwd: &Path, refresh: bool) -> Result<Option<Arc<RefSnapshot>>, Value> {
        let (generation, previous) = {
            let cache = self.0.lock().unwrap_or_else(|error| error.into_inner());
            let previous = cache
                .entries
                .iter()
                .find(|(path, snapshot)| {
                    path == cwd && snapshot.started.elapsed() < Duration::from_secs(5)
                })
                .map(|(_, snapshot)| Arc::clone(snapshot));
            (cache.generation, previous)
        };
        if !refresh
            && let Some(snapshot) = previous
            && cwd.is_dir()
            && let Ok(head) = fs::read(snapshot.git_dir.join("HEAD"))
            && snapshot.head.as_deref() == Some(head.as_slice())
            && snapshot.loose_head_target == cached_head_target(&snapshot.git_dir, &head)
        {
            return Ok(Some(snapshot));
        }

        let Some(snapshot) = read_refs(cwd)?.map(Arc::new) else {
            return Ok(None);
        };
        let mut cache = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if generation == cache.generation
            && snapshot.head.is_some()
            && snapshot.rows.len() + snapshot.remotes.len() <= 1024 * 1024
            && !cache
                .entries
                .iter()
                .any(|(path, cached)| path == cwd && cached.started > snapshot.started)
        {
            cache.entries.retain(|(path, _)| path != cwd);
            if cache.entries.len() >= 64 {
                cache.entries.pop_front();
            }
            cache.entries.push_back((cwd.to_owned(), Arc::clone(&snapshot)));
        }
        Ok(Some(snapshot))
    }
}

fn cached_head_target(git_dir: &Path, head: &[u8]) -> Option<Option<String>> {
    loose_head_target(git_dir, std::str::from_utf8(head).ok()?)
}

fn read_refs(cwd: &Path) -> Result<Option<RefSnapshot>, Value> {
    let started = Instant::now();
    let Ok((0, paths, _)) = git_cmd(cwd, &["rev-parse", "--show-toplevel", "--absolute-git-dir"])
    else {
        return Ok(None);
    };
    let Some((root, git_dir)) = paths.trim_end_matches(['\r', '\n']).split_once('\n') else {
        return Ok(None);
    };
    let git_dir = PathBuf::from(git_dir);
    let head_path = git_dir.join("HEAD");
    // Check this again on a hit so an external checkout is visible immediately.
    let head = fs::read(&head_path).ok();
    let loose_head_target = head.as_deref().and_then(|head| cached_head_target(&git_dir, head));
    let is_at_root = Path::new(root.trim_end_matches('\r'))
        .canonicalize()
        .ok()
        .zip(cwd.canonicalize().ok())
        .is_some_and(|(root, cwd)| root == cwd);
    let (remotes, rows) = std::thread::scope(|scope| {
        let remotes = scope.spawn(|| git_cmd(cwd, &["remote"]));
        // Read HEAD, upstreams, remote symrefs and worktree occupancy in the same Git process.
        let rows = git_cmd(
            cwd,
            &[
                "for-each-ref",
                "--sort=refname",
                "--sort=-committerdate",
                "--format=%(refname)%09%(HEAD)%09%(symref)%09%(upstream)%09%(worktreepath)",
                "refs/heads",
                "refs/remotes",
            ],
        );
        (remotes.join().unwrap(), rows)
    });
    let remotes = remotes
        .ok()
        .filter(|(code, _, _)| *code == 0)
        .map(|(_, out, _)| out)
        .unwrap_or_default();
    let rows = rows.map_err(|err| {
        git_error(
            "vcs.listRefs",
            "git for-each-ref",
            &cwd.to_string_lossy(),
            &err,
            None,
        )
    })?;
    let (code, stdout, stderr) = rows;
    if code != 0 {
        return Err(git_error(
            "vcs.listRefs",
            "git for-each-ref",
            &cwd.to_string_lossy(),
            &stderr,
            Some(code),
        ));
    }
    let head = head.filter(|value| {
        fs::read(&head_path).ok().as_ref() == Some(value)
            && loose_head_target == cached_head_target(&git_dir, value)
    });
    Ok(Some(RefSnapshot {
        started,
        git_dir,
        head,
        loose_head_target,
        is_at_root,
        remotes,
        rows: stdout,
    }))
}

fn vcs_list_refs(cwd: &Path, payload: &Value, cache: &RefCache) -> Result<Value, Value> {
    let Some(snapshot) = cache.read(cwd, payload["refresh"] == true)? else {
        return Ok(json!({
            "isRepo": false,
            "hasPrimaryRemote": false,
            "refs": [],
            "nextCursor": null,
            "totalCount": 0
        }));
    };
    let mut remote_names: Vec<_> = snapshot
        .remotes
        .lines()
        .filter(|name| !name.is_empty())
        .collect();
    let primary = remote_names
        .iter()
        .copied()
        .find(|name| *name == "origin")
        .or_else(|| remote_names.first().copied());
    remote_names.sort_by_key(|name| std::cmp::Reverse(name.len()));
    let rows: Vec<_> = snapshot
        .rows
        .lines()
        .filter_map(|line| {
            let mut fields = line.splitn(5, '\t');
            Some((
                fields.next()?,
                fields.next()?,
                fields.next()?,
                fields.next()?,
                fields.next()?,
            ))
        })
        .collect();
    let primary_prefix = primary.map(|name| format!("refs/remotes/{name}/"));
    let default_branch = primary_prefix.as_deref().and_then(|prefix| {
        let head_ref = format!("{prefix}HEAD");
        rows.iter()
            .find(|(name, _, _, _, _)| *name == head_ref)
            .and_then(|(_, _, target, _, _)| target.strip_prefix(prefix))
    });
    let locals: HashSet<_> = rows
        .iter()
        .filter(|(_, _, symref, _, _)| symref.is_empty())
        .filter_map(|(name, _, _, _, _)| name.strip_prefix("refs/heads/"))
        .collect();
    let ref_kind = payload["refKind"].as_str().unwrap_or("all");
    let matching_remote = payload["includeMatchingRemoteRefs"] == true;
    let query = payload["query"].as_str().unwrap_or("").to_lowercase();
    let mut refs = Vec::new();
    for (full_name, head, symref, upstream, worktree) in rows {
        if !symref.is_empty() {
            continue;
        }
        if let Some(name) = full_name.strip_prefix("refs/heads/") {
            if ref_kind == "remote" || !name.to_lowercase().contains(&query) {
                continue;
            }
            let mut item = json!({
                "name": name, "isRemote": false, "current": head == "*",
                "isDefault": default_branch == Some(name),
                // Git prints forward slashes on Windows; Node returns native paths.
                "worktreePath": (!worktree.is_empty())
                    .then(|| Path::new(worktree).components().collect::<PathBuf>()),
            });
            if !upstream.is_empty() {
                item["upstreamRef"] = json!(upstream);
            }
            refs.push(item);
        } else if let Some(name) = full_name.strip_prefix("refs/remotes/") {
            if ref_kind == "local" || !name.to_lowercase().contains(&query) {
                continue;
            }
            let remote = remote_names.iter().find_map(|&remote| {
                name.strip_prefix(remote)?
                    .strip_prefix('/')
                    .map(|branch| (remote, branch))
            });
            if !matching_remote
                && remote
                    .is_some_and(|(remote, branch)| remote == "origin" && locals.contains(branch))
            {
                continue;
            }
            if !matching_remote && ref_kind != "remote" && locals.contains(name) {
                continue;
            }
            let mut item = json!({
                "name": name, "isRemote": true, "current": false,
                "isDefault": remote.is_some_and(|(remote, branch)| primary == Some(remote) && default_branch == Some(branch)),
                "worktreePath": null,
            });
            if let Some((remote, _)) = remote {
                item["remoteName"] = json!(remote);
            }
            refs.push(item);
        }
    }
    refs.sort_by_key(|item| {
        (
            item["current"] != true,
            item["isDefault"] != true,
            item["isRemote"] == true,
        )
    });
    let total = refs.len();
    let limit = payload["limit"].as_u64().unwrap_or(100).clamp(1, 200) as usize;
    let start = payload["cursor"].as_u64().unwrap_or(0).min(total as u64) as usize;
    let end = (start + limit).min(total);
    Ok(json!({
        "isAtRepositoryRoot": snapshot.is_at_root,
        "refs": &refs[start..end],
        "isRepo": true,
        "hasPrimaryRemote": !remote_names.is_empty(),
        "nextCursor": (end < total).then_some(end),
        "totalCount": total,
    }))
}

/// Node leases the checkout's root around a branch change, so its nested folders share one lease.
fn checkout_lease(cwd: &Path) -> crate::workspace_lease::Lease {
    let root = git_cmd(cwd, &["rev-parse", "--show-toplevel"])
        .ok()
        .filter(|(code, ..)| *code == 0)
        .map(|(_, stdout, _)| PathBuf::from(stdout.trim()));
    crate::workspace_lease::acquire(root.as_deref().unwrap_or(cwd))
}

fn vcs_create_ref(cwd: &Path, cwd_str: &str, payload: &Value) -> std::result::Result<Value, Value> {
    let ref_name = payload["refName"].as_str().unwrap_or("").trim();
    if ref_name.is_empty() {
        return Err(git_error("vcs.createRef", "git branch", cwd_str, "Missing refName", None));
    }
    let switch = payload["switchRef"].as_bool().unwrap_or(false);
    let args: Vec<&str> = if switch {
        vec!["checkout", "-b", ref_name]
    } else {
        vec!["branch", ref_name]
    };
    let _lease = switch.then(|| checkout_lease(cwd));
    let (code, _, stderr) = git_cmd(cwd, &args)
        .map_err(|e| git_error("vcs.createRef", "git branch", cwd_str, &e, None))?;
    if code != 0 {
        return Err(git_error("vcs.createRef", "git branch", cwd_str, &stderr, Some(code)));
    }
    Ok(json!({ "refName": ref_name }))
}

fn vcs_switch_ref(cwd: &Path, cwd_str: &str, payload: &Value) -> std::result::Result<Value, Value> {
    let ref_name = payload["refName"].as_str().unwrap_or("").trim();
    if ref_name.is_empty() {
        return Err(git_error("vcs.switchRef", "git checkout", cwd_str, "Missing refName", None));
    }
    let _lease = checkout_lease(cwd);
    let (code, _, stderr) = git_cmd(cwd, &["checkout", ref_name])
        .map_err(|e| git_error("vcs.switchRef", "git checkout", cwd_str, &e, None))?;
    if code != 0 {
        return Err(git_error("vcs.switchRef", "git checkout", cwd_str, &stderr, Some(code)));
    }
    Ok(json!({ "refName": current_branch(cwd).unwrap_or_else(|| ref_name.to_owned()) }))
}

fn vcs_pull(cwd: &Path, cwd_str: &str) -> std::result::Result<Value, Value> {
    let branch = current_branch(cwd).ok_or_else(|| {
        git_error("vcs.pull", "git pull", cwd_str, "Cannot pull while HEAD is detached", None)
    })?;
    let upstream = git_cmd(cwd, &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"])
        .ok()
        .filter(|(c, _, _)| *c == 0)
        .map(|(_, o, _)| o.trim().to_owned())
        .filter(|s| !s.is_empty());
    let (code, stdout, stderr) = git_cmd(cwd, &["pull", "--ff-only"])
        .map_err(|e| git_error("vcs.pull", "git pull", cwd_str, &e, None))?;
    if code != 0 {
        return Err(git_error("vcs.pull", "git pull", cwd_str, &stderr, Some(code)));
    }
    let status = if stdout.contains("Already up to date") || stdout.contains("Already up-to-date") {
        "skipped_up_to_date"
    } else {
        "pulled"
    };
    Ok(json!({
        "status": status,
        "refName": branch,
        "upstreamRef": upstream,
    }))
}

fn vcs_create_worktree(cwd: &Path, cwd_str: &str, payload: &Value) -> std::result::Result<Value, Value> {
    let ref_name = payload["refName"].as_str().unwrap_or("").trim();
    let new_ref = payload["newRefName"].as_str().map(str::trim).filter(|s| !s.is_empty());
    let base_ref = payload["baseRefName"].as_str().map(str::trim).filter(|s| !s.is_empty());
    let target_branch = new_ref.unwrap_or(ref_name);
    if target_branch.is_empty() {
        return Err(git_error("vcs.createWorktree", "git worktree add", cwd_str, "Missing refName", None));
    }
    let repo_name = cwd
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("repo");
    let sanitized: String = target_branch
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') { c } else { '-' })
        .collect();
    let base_dir = std::env::temp_dir().join("t3-worktrees").join(repo_name);
    fs::create_dir_all(&base_dir).map_err(|e| {
        git_error("vcs.createWorktree", "git worktree add", cwd_str, &e.to_string(), None)
    })?;
    let wt_path = base_dir.join(sanitized);
    let wt_str = wt_path.to_string_lossy().into_owned();
    let mut args = vec!["worktree", "add"];
    if let Some(new_b) = new_ref {
        args.extend(["-b", new_b, &wt_str, base_ref.unwrap_or(ref_name)]);
    } else {
        args.extend([&wt_str, ref_name]);
    }
    let (code, _, stderr) = git_cmd(cwd, &args)
        .map_err(|e| git_error("vcs.createWorktree", "git worktree add", cwd_str, &e, None))?;
    if code != 0 {
        return Err(git_error("vcs.createWorktree", "git worktree add", cwd_str, &stderr, Some(code)));
    }
    Ok(json!({
        "worktree": {
            "path": wt_str,
            "refName": target_branch,
        }
    }))
}

fn vcs_remove_worktree(cwd: &Path, cwd_str: &str, payload: &Value) -> std::result::Result<Value, Value> {
    let path = payload["path"].as_str().unwrap_or("").trim();
    if path.is_empty() {
        return Err(git_error("vcs.removeWorktree", "git worktree remove", cwd_str, "Missing path", None));
    }
    let force = payload["force"].as_bool().unwrap_or(false);
    let args: Vec<&str> = if force {
        vec!["worktree", "remove", "--force", path]
    } else {
        vec!["worktree", "remove", path]
    };
    let (code, _, stderr) = git_cmd(cwd, &args)
        .map_err(|e| git_error("vcs.removeWorktree", "git worktree remove", cwd_str, &e, None))?;
    if code != 0 {
        return Err(git_error("vcs.removeWorktree", "git worktree remove", cwd_str, &stderr, Some(code)));
    }
    Ok(Value::Null)
}

fn review_branch_commits(cwd: &Path, cwd_str: &str, payload: &Value) -> std::result::Result<Value, Value> {
    let limit = payload["limit"].as_u64().unwrap_or(50).clamp(1, 200) as usize;
    let Some(base_ref) = payload["baseRef"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(json!({
            "commits": [],
            "truncated": false,
        }));
    };
    let range = format!("{base_ref}..HEAD");
    let limit_arg = format!("-n{}", limit + 1);
    let args = vec!["log", &limit_arg, "--format=%H%x09%s%x09%cI", &range];
    let (code, out, stderr) = git_cmd(cwd, &args)
        .map_err(|e| git_error("review.getBranchCommits", "git log", cwd_str, &e, None))?;
    if code != 0 {
        return Err(git_error("review.getBranchCommits", "git log", cwd_str, &stderr, Some(code)));
    }
    let mut commits = Vec::new();
    for line in out.lines() {
        let mut parts = line.splitn(3, '\t');
        let Some(sha) = parts.next().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let subject = parts.next().unwrap_or("").trim();
        let committed_at = parts.next().unwrap_or("").trim();
        commits.push(json!({
            "sha": sha,
            "subject": subject,
            "committedAt": committed_at,
        }));
    }
    let truncated = commits.len() > limit;
    if truncated {
        commits.truncate(limit);
    }
    Ok(json!({
        "commits": commits,
        "truncated": truncated,
    }))
}

fn review_diff_preview(cwd: &Path, cwd_str: &str, payload: &Value) -> std::result::Result<Value, Value> {
    if !is_git_repo(cwd) {
        return Err(json!({
            "_tag": "VcsError",
            "message": format!("Not a git repository: {cwd_str}")
        }));
    }
    let ignore_ws = payload["ignoreWhitespace"].as_bool().unwrap_or(false);
    let commit_sha = payload["commitSha"].as_str().map(str::trim).filter(|s| !s.is_empty());
    let base_ref = payload["baseRef"].as_str().map(str::trim).filter(|s| !s.is_empty());

    let mut sources = Vec::new();
    if let Some(sha) = commit_sha {
        let parent_spec = format!("{sha}^!");
        let num_args: Vec<&str> = if ignore_ws {
            vec!["diff-tree", "--no-commit-id", "--numstat", "-r", "-w", &parent_spec]
        } else {
            vec!["diff-tree", "--no-commit-id", "--numstat", "-r", &parent_spec]
        };
        if let Ok((0, out, _)) = git_cmd(cwd, &num_args) {
            let files = parse_numstat(&out);
            let (ins, del) = sum_numstat(&files);
            sources.push(json!({
                "kind": "commit",
                "headRef": sha,
                "baseRef": format!("{sha}~1"),
                "files": files,
                "insertions": ins,
                "deletions": del,
            }));
        }
    } else {
        if let Some(base) = base_ref {
            let range = format!("{base}...HEAD");
            let num_args: Vec<&str> = if ignore_ws {
                vec!["diff", "--numstat", "-w", &range]
            } else {
                vec!["diff", "--numstat", &range]
            };
            if let Ok((0, out, _)) = git_cmd(cwd, &num_args) {
                let files = parse_numstat(&out);
                let (ins, del) = sum_numstat(&files);
                sources.push(json!({
                    "kind": "branch-range",
                    "baseRef": base,
                    "headRef": current_branch(cwd).unwrap_or_else(|| "HEAD".into()),
                    "files": files,
                    "insertions": ins,
                    "deletions": del,
                }));
            }
        }
        let has_head = git_cmd(cwd, &["rev-parse", "--verify", "HEAD"]).is_ok_and(|(c, _, _)| c == 0);
        let wt_args: Vec<&str> = match (has_head, ignore_ws) {
            (true, true) => vec!["diff", "--numstat", "-w", "HEAD"],
            (true, false) => vec!["diff", "--numstat", "HEAD"],
            (false, true) => vec!["diff", "--numstat", "-w", "--cached"],
            (false, false) => vec!["diff", "--numstat", "--cached"],
        };
        let mut files = git_cmd(cwd, &wt_args)
            .ok()
            .filter(|(c, _, _)| *c == 0)
            .map(|(_, out, _)| parse_numstat(&out))
            .unwrap_or_default();
        let mut seen: HashSet<String> = files
            .iter()
            .filter_map(|f| f["path"].as_str().map(str::to_owned))
            .collect();
        if let Ok((0, untracked, _)) = git_cmd(cwd, &["ls-files", "--others", "--exclude-standard"]) {
            for p in untracked.lines().map(str::trim).filter(|l| !l.is_empty()) {
                if seen.insert(p.to_owned()) {
                    files.push(json!({ "path": p, "insertions": 0, "deletions": 0, "status": "added" }));
                }
            }
        }
        let (ins, del) = sum_numstat(&files);
        sources.push(json!({
            "kind": "working-tree",
            "files": files,
            "insertions": ins,
            "deletions": del,
        }));
    }

    Ok(json!({
        "cwd": cwd_str,
        "generatedAt": now_iso(),
        "sources": sources,
    }))
}

fn parse_numstat(out: &str) -> Vec<Value> {
    out.lines()
        .filter_map(|line| {
            let mut parts = line.splitn(3, '\t');
            let ins = parts.next()?.parse::<u64>().unwrap_or(0);
            let del = parts.next()?.parse::<u64>().unwrap_or(0);
            let path = parts.next()?.trim();
            if path.is_empty() {
                return None;
            }
            Some(json!({ "path": path, "insertions": ins, "deletions": del }))
        })
        .collect()
}

fn sum_numstat(files: &[Value]) -> (u64, u64) {
    files.iter().fold((0, 0), |(ia, da), f| {
        (
            ia + f["insertions"].as_u64().unwrap_or(0),
            da + f["deletions"].as_u64().unwrap_or(0),
        )
    })
}

fn review_diff_file_contents(
    cwd: &Path,
    cwd_str: &str,
    payload: &Value,
) -> std::result::Result<Value, Value> {
    let old_path = payload["oldPath"]
        .as_str()
        .or_else(|| payload["path"].as_str())
        .or_else(|| payload["filePath"].as_str())
        .unwrap_or("")
        .trim();
    let new_path = payload["newPath"]
        .as_str()
        .or_else(|| payload["path"].as_str())
        .or_else(|| payload["filePath"].as_str())
        .unwrap_or("")
        .trim();
    if old_path.is_empty() && new_path.is_empty() {
        return Err(git_error("review.getDiffFileContents", "git show", cwd_str, "Missing path", None));
    }
    let base_ref = payload["baseRef"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("HEAD");
    let head_ref = payload["headRef"]
        .as_str()
        .or_else(|| payload["commitSha"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let old_contents = if old_path.is_empty() {
        String::new()
    } else {
        let old_spec = format!("{base_ref}:{old_path}");
        git_cmd(cwd, &["show", &old_spec])
            .ok()
            .filter(|(c, _, _)| *c == 0)
            .map(|(_, o, _)| o)
            .unwrap_or_default()
    };

    let new_contents = if new_path.is_empty() {
        String::new()
    } else if let Some(h) = head_ref {
        let new_spec = format!("{h}:{new_path}");
        git_cmd(cwd, &["show", &new_spec])
            .ok()
            .filter(|(c, _, _)| *c == 0)
            .map(|(_, o, _)| o)
            .unwrap_or_default()
    } else {
        let path = cwd.join(new_path);
        if fs::metadata(&path).is_ok_and(|m| m.len() <= GIT_OUTPUT_LIMIT) {
            fs::read_to_string(&path).unwrap_or_default()
        } else {
            String::new()
        }
    };

    Ok(json!({
        "oldContents": old_contents,
        "newContents": new_contents,
    }))
}

fn git_resolve_pull_request(
    cwd: &Path,
    cwd_str: &str,
    payload: &Value,
) -> std::result::Result<Value, Value> {
    let reference = payload["reference"].as_str().unwrap_or("").trim();
    let (owner_repo, number) = super::pull_requests::parse_pr_reference(cwd, reference)
        .map_err(|e| json!({ "_tag": "GitManagerServiceError", "message": e }))?;
    let detail = super::pull_requests::fetch_github_pr_summary(&owner_repo, "github.com", number)
        .map_err(|e| json!({ "_tag": "GitManagerServiceError", "message": e }))?;
    let _ = cwd_str;
    Ok(json!({
        "pullRequest": {
            "number": detail["number"],
            "title": detail["title"],
            "url": detail["url"],
            "baseBranch": detail["baseBranch"],
            "headBranch": detail["headBranch"],
            "state": detail["state"],
        }
    }))
}

fn git_prepare_pull_request_thread(
    cwd: &Path,
    cwd_str: &str,
    payload: &Value,
) -> std::result::Result<Value, Value> {
    let mode = payload["mode"].as_str().unwrap_or("local");
    // Only local mode switches this checkout.
    let _lease = (mode != "worktree").then(|| checkout_lease(cwd));
    let resolved = git_resolve_pull_request(cwd, cwd_str, payload)?;
    let pr = &resolved["pullRequest"];
    let number = pr["number"].as_u64().unwrap_or(0);
    let head_branch = pr["headBranch"].as_str().unwrap_or("").to_owned();

    let fetch_ref = format!("pull/{number}/head:{head_branch}");
    let _ = git_cmd(cwd, &["fetch", "origin", &fetch_ref]);

    if mode == "worktree" {
        let wt = vcs_create_worktree(
            cwd,
            cwd_str,
            &json!({ "refName": head_branch, "path": null }),
        )?;
        Ok(json!({
            "pullRequest": pr,
            "branch": head_branch,
            "worktreePath": wt["worktree"]["path"],
            "isOnPullRequestHead": true,
        }))
    } else {
        let (code, _, stderr) = git_cmd(cwd, &["checkout", &head_branch])
            .map_err(|e| git_error("git.preparePullRequestThread", "git checkout", cwd_str, &e, None))?;
        if code != 0 {
            return Err(git_error(
                "git.preparePullRequestThread",
                "git checkout",
                cwd_str,
                &stderr,
                Some(code),
            ));
        }
        Ok(json!({
            "pullRequest": pr,
            "branch": head_branch,
            "worktreePath": null,
            "isOnPullRequestHead": true,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, thread};

    #[test]
    fn a_leased_checkout_holds_off_branch_changes_from_any_folder_in_it() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let nested = repo.join("nested");
        fs::create_dir_all(&nested).unwrap();
        let git = |args: &[&str]| {
            let (code, stdout, stderr) = git_cmd(&repo, args).unwrap();
            assert_eq!(code, 0, "{stderr}");
            stdout
        };
        git(&["init", "-q", "-b", "main"]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "first",
        ]);
        git(&["branch", "other"]);
        // As git names it, which is how a worktree's path is stored.
        let root = PathBuf::from(git(&["rev-parse", "--show-toplevel"]).trim());
        let run = |tag: &'static str, mut payload: Value| {
            payload["cwd"] = json!(nested);
            let (done, wait) = mpsc::channel();
            thread::spawn(move || done.send(handle(tag, &payload, &RefCache::default())));
            wait
        };
        let lease = crate::workspace_lease::acquire(&root);
        // A ref created without switching changes no checkout.
        run("vcs.createRef", json!({"refName":"kept"}))
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .unwrap();
        let waiting = [
            run("vcs.switchRef", json!({"refName":"other"})),
            run("vcs.createRef", json!({"refName":"new","switchRef":true})),
            // Refused without reaching GitHub, once it has the lease.
            run(
                "git.preparePullRequestThread",
                json!({"reference":"nonsense","mode":"local"}),
            ),
        ];
        assert!(waiting[0].recv_timeout(Duration::from_secs(1)).is_err());
        assert!(waiting.iter().all(|wait| wait.try_recv().is_err()));
        assert_eq!(current_branch(&repo).as_deref(), Some("main"));
        drop(lease);
        for wait in waiting {
            // switchRef and createRef succeed, the bad reference is refused.
            let _ = wait.recv_timeout(Duration::from_secs(10)).unwrap();
        }
        assert_ne!(current_branch(&repo).as_deref(), Some("main"));
    }
}
