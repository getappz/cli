use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
    process::Command,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant, SystemTime},
};

const LIST_REFS_CACHE_TTL: Duration = Duration::from_secs(3);

#[derive(Clone, Eq, PartialEq, Hash)]
struct ListRefsCacheKey {
    cwd: String,
    ref_kind: String,
    include_remote: bool,
    query: String,
    cursor: usize,
    limit: usize,
}

static LIST_REFS_CACHE: LazyLock<Mutex<HashMap<ListRefsCacheKey, (Instant, Value)>>> =
    LazyLock::new(Mutex::default);

fn invalidate_list_refs_cache(cwd: &str) {
    let mut cache = LIST_REFS_CACHE
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    cache.retain(|key, _| key.cwd != cwd);
}

fn now_iso() -> String {
    DateTime::<Utc>::from(SystemTime::now()).to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub(crate) fn git_cmd(cwd: &Path, args: &[&str]) -> std::result::Result<(i32, String, String), String> {
    let mut cmd = Command::new("git");
    cmd.args(args).current_dir(cwd);
    for key in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR"] {
        cmd.env_remove(key);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("Failed to spawn git: {e}"))?;
    let code = out.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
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

fn default_branch(cwd: &Path) -> Option<String> {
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

fn has_primary_remote(cwd: &Path) -> bool {
    git_cmd(cwd, &["remote"])
        .is_ok_and(|(c, out, _)| c == 0 && out.lines().any(|l| !l.trim().is_empty()))
}

pub(crate) fn origin_remote_url(cwd: &Path) -> Option<String> {
    if let Ok((0, out, _)) = git_cmd(cwd, &["remote", "get-url", "origin"]) {
        let u = out.trim();
        if !u.is_empty() {
            return Some(u.to_owned());
        }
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

fn worktree_branches(cwd: &Path) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok((0, out, _)) = git_cmd(cwd, &["worktree", "list", "--porcelain"]) else {
        return map;
    };
    let mut cur_path: Option<String> = None;
    for line in out.lines() {
        if let Some(p) = line.strip_prefix("worktree ") {
            cur_path = Some(p.trim().to_owned());
        } else if let Some(b) = line.strip_prefix("branch refs/heads/") {
            if let Some(p) = &cur_path {
                map.insert(b.trim().to_owned(), p.clone());
            }
        } else if line.trim().is_empty() {
            cur_path = None;
        }
    }
    map
}

pub(crate) fn handle(tag: &str, payload: &Value) -> std::result::Result<Value, Value> {
    let cwd_str = payload["cwd"].as_str().unwrap_or("").trim();
    if cwd_str.is_empty() {
        return Err(git_error(tag, "git", "", "Missing cwd", None));
    }
    let cwd = Path::new(cwd_str);
    match tag {
        "vcs.init" => {
            let res = vcs_init(cwd, cwd_str);
            invalidate_list_refs_cache(cwd_str);
            res
        }
        "vcs.refreshBranch" => Ok(Value::Null),
        "vcs.refreshStatus" => vcs_refresh_status(cwd, cwd_str),
        "vcs.listRefs" => vcs_list_refs(cwd, cwd_str, payload),
        "vcs.createRef" => {
            let res = vcs_create_ref(cwd, cwd_str, payload);
            invalidate_list_refs_cache(cwd_str);
            res
        }
        "vcs.switchRef" => {
            let res = vcs_switch_ref(cwd, cwd_str, payload);
            invalidate_list_refs_cache(cwd_str);
            res
        }
        "vcs.pull" => {
            let res = vcs_pull(cwd, cwd_str);
            invalidate_list_refs_cache(cwd_str);
            res
        }
        "vcs.createWorktree" => {
            let res = vcs_create_worktree(cwd, cwd_str, payload);
            invalidate_list_refs_cache(cwd_str);
            res
        }
        "vcs.removeWorktree" => {
            let res = vcs_remove_worktree(cwd, cwd_str, payload);
            invalidate_list_refs_cache(cwd_str);
            res
        }
        "review.getBranchCommits" => review_branch_commits(cwd, cwd_str, payload),
        "review.getDiffPreview" => review_diff_preview(cwd, cwd_str, payload),
        "review.getDiffFileContents" => review_diff_file_contents(cwd, cwd_str, payload),
        "git.resolvePullRequest" => git_resolve_pull_request(cwd, cwd_str, payload),
        "git.preparePullRequestThread" => git_prepare_pull_request_thread(cwd, cwd_str, payload),
        _ => Err(git_error(tag, "git", cwd_str, "Unsupported git operation", None)),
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

fn vcs_refresh_status(cwd: &Path, _cwd_str: &str) -> std::result::Result<Value, Value> {
    let Ok((0, status_out, _)) = git_cmd(cwd, &["status", "--porcelain=v2", "--branch"]) else {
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

    if has_tracked_changes {
        let has_head = git_cmd(cwd, &["rev-parse", "--verify", "HEAD"]).is_ok_and(|(c, _, _)| c == 0);
        let diff_args: &[&str] = if has_head {
            &["diff", "--numstat", "HEAD"]
        } else {
            &["diff", "--numstat", "--cached"]
        };
        if let Ok((0, out, _)) = git_cmd(cwd, diff_args) {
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

    let mut working_tree = json!({
        "files": files,
        "insertions": total_ins,
        "deletions": total_del,
    });
    if let Some(r) = root {
        working_tree["rootPath"] = json!(r);
    }

    Ok(json!({
        "isRepo": true,
        "hasPrimaryRemote": has_remote,
        "isDefaultRef": is_default,
        "refName": branch,
        "hasWorkingTreeChanges": has_changes,
        "workingTree": working_tree,
        "hasUpstream": has_upstream,
        "aheadCount": ahead,
        "behindCount": behind,
        "pr": null
    }))
}

fn vcs_list_refs(cwd: &Path, cwd_str: &str, payload: &Value) -> std::result::Result<Value, Value> {
    let ref_kind = payload["refKind"].as_str().unwrap_or("all");
    let include_remote = payload["includeMatchingRemoteRefs"].as_bool().unwrap_or(false)
        || matches!(ref_kind, "all" | "remote");
    let query = payload["query"].as_str().unwrap_or("").trim().to_ascii_lowercase();
    let cursor = payload["cursor"].as_u64().unwrap_or(0) as usize;
    let limit = payload["limit"].as_u64().unwrap_or(200).clamp(1, 200) as usize;
    let cache_key = ListRefsCacheKey {
        cwd: cwd_str.to_owned(),
        ref_kind: ref_kind.to_owned(),
        include_remote,
        query: query.clone(),
        cursor,
        limit,
    };
    if let Some(cached) = LIST_REFS_CACHE
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(&cache_key)
        .filter(|(at, _)| at.elapsed() < LIST_REFS_CACHE_TTL)
        .map(|(_, value)| value.clone())
    {
        return Ok(cached);
    }
    if !is_git_repo(cwd) {
        return Ok(json!({
            "isRepo": false,
            "hasPrimaryRemote": false,
            "refs": [],
            "nextCursor": null,
            "totalCount": 0
        }));
    }
    let top = git_cmd(cwd, &["rev-parse", "--show-toplevel"])
        .ok()
        .filter(|(c, _, _)| *c == 0)
        .map(|(_, o, _)| o.trim().to_owned());
    let is_at_root = top
        .as_deref()
        .and_then(|t| {
            let a = Path::new(t).canonicalize().ok()?;
            let b = cwd.canonicalize().ok()?;
            Some(a == b)
        })
        .unwrap_or(false);
    let has_remote = has_primary_remote(cwd);
    let def = default_branch(cwd);
    let cur = current_branch(cwd);
    let worktrees = worktree_branches(cwd);

    let mut refs = Vec::new();
    if matches!(ref_kind, "all" | "local") {
        if let Ok((0, out, _)) = git_cmd(
            cwd,
            &[
                "for-each-ref",
                "--sort=-committerdate",
                "--format=%(refname:short)\t%(HEAD)\t%(upstream:short)",
                "refs/heads",
            ],
        ) {
            for line in out.lines() {
                let mut parts = line.splitn(3, '\t');
                let name = parts.next().unwrap_or("").trim();
                if name.is_empty() {
                    continue;
                }
                let head_mark = parts.next().unwrap_or("").trim();
                let upstream = parts.next().unwrap_or("").trim();
                if !query.is_empty() && !name.to_ascii_lowercase().contains(&query) {
                    continue;
                }
                let is_current = head_mark == "*" || cur.as_deref() == Some(name);
                let is_default = def.as_deref() == Some(name);
                let wt = worktrees.get(name).cloned();
                let mut item = json!({
                    "name": name,
                    "isRemote": false,
                    "current": is_current,
                    "isDefault": is_default,
                    "worktreePath": wt,
                });
                if !upstream.is_empty() {
                    item["upstreamRef"] = json!(format!("refs/remotes/{upstream}"));
                }
                refs.push(item);
            }
        }
    }
    if include_remote {
        if let Ok((0, out, _)) = git_cmd(
            cwd,
            &[
                "for-each-ref",
                "--sort=-committerdate",
                "--format=%(refname:short)",
                "refs/remotes",
            ],
        ) {
            for line in out.lines() {
                let name = line.trim();
                if name.is_empty() || name.ends_with("/HEAD") {
                    continue;
                }
                if !query.is_empty() && !name.to_ascii_lowercase().contains(&query) {
                    continue;
                }
                let remote_name = name.split('/').next().unwrap_or("origin");
                refs.push(json!({
                    "name": name,
                    "isRemote": true,
                    "remoteName": remote_name,
                    "current": false,
                    "isDefault": false,
                    "worktreePath": null,
                }));
            }
        }
    }

    let total = refs.len();
    let start = cursor.min(total);
    let end = (start + limit).min(total);
    let next_cursor = if end < total { Some(end) } else { None };
    let page = refs[start..end].to_vec();
    let result = json!({
        "isAtRepositoryRoot": is_at_root,
        "refs": page,
        "isRepo": true,
        "hasPrimaryRemote": has_remote,
        "nextCursor": next_cursor,
        "totalCount": total,
    });
    LIST_REFS_CACHE
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(cache_key, (Instant::now(), result.clone()));
    Ok(result)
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
        fs::read_to_string(cwd.join(new_path)).unwrap_or_default()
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
    let resolved = git_resolve_pull_request(cwd, cwd_str, payload)?;
    let pr = &resolved["pullRequest"];
    let number = pr["number"].as_u64().unwrap_or(0);
    let head_branch = pr["headBranch"].as_str().unwrap_or("").to_owned();
    let mode = payload["mode"].as_str().unwrap_or("local");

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
