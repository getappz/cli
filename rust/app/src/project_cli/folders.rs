use super::{Result, normalized};
use crate::serve::git_vcs::loose_head_stamp;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

#[derive(Default)]
pub(crate) struct WorkspaceHeads(Mutex<HashMap<PathBuf, HeadCheck>>);

struct HeadCheck {
    checked: Instant,
    stamp: (String, Option<String>),
    has_no_commits: bool,
}

impl WorkspaceHeads {
    pub(super) fn cached(&self, path: &Path) -> Option<bool> {
        let stamp = loose_head_stamp(&path.join(".git"))?;
        let entries = self.0.lock().unwrap_or_else(|error| error.into_inner());
        let previous = entries.get(path)?;
        (previous.checked.elapsed() < Duration::from_secs(5) && previous.stamp == stamp)
            .then_some(previous.has_no_commits)
    }

    pub(super) fn has_no_commits(&self, path: &Path) -> bool {
        let stamp = loose_head_stamp(&path.join(".git"));
        let code = crate::serve::git_vcs::git_cmd(
            path,
            &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
        )
        .ok()
        .map(|(code, _, _)| code);
        let has_no_commits = code == Some(1);
        if let Some(stamp) = stamp
            && matches!(code, Some(0 | 1))
            && loose_head_stamp(&path.join(".git")).as_ref() == Some(&stamp)
        {
            let mut entries = self.0.lock().unwrap_or_else(|error| error.into_inner());
            if entries.len() >= 128 {
                entries.retain(|_, entry| entry.checked.elapsed() < Duration::from_secs(5));
            }
            if entries.len() < 128 {
                entries.insert(
                    path.to_owned(),
                    HeadCheck {
                        checked: Instant::now(),
                        stamp,
                        has_no_commits,
                    },
                );
            }
        }
        has_no_commits
    }
}

pub(super) fn limit(n: usize) -> Result<()> {
    if n > 128 {
        Err(format!("--track names {n} folders, but a project tracks at most 128.").into())
    } else {
        Ok(())
    }
}
pub(super) fn entry(path: &Path, custom: Option<&str>, found: bool) -> Value {
    let name = custom
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| path.file_name()?.to_str())
        .or_else(|| path.to_str())
        .unwrap_or("folder")
        .trim();
    let name = bounded(name);
    let mut result =
        json!({"path":path,"name":if name.trim().is_empty(){"folder"}else{name.trim()}});
    if found {
        result["discovered"] = json!(true)
    }
    result
}
/// A folder name holds at most 128 UTF-16 units.
fn bounded(name: &str) -> String {
    let mut units = 0;
    name.trim_start()
        .chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= 128
        })
        .collect::<String>()
        .trim_end()
        .to_owned()
}
/// The folders `.gitmodules` declares; they follow their parent repository.
fn submodules(root: &Path) -> HashSet<PathBuf> {
    let modules = fs::read_to_string(root.join(".gitmodules")).unwrap_or_default();
    let mut in_submodule = false;
    let mut found = HashSet::new();
    for line in modules.lines().map(str::trim) {
        if line.starts_with('[') {
            in_submodule = line.to_ascii_lowercase().starts_with("[submodule");
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            if in_submodule && key.trim().eq_ignore_ascii_case("path") {
                found.insert(root.join(value.trim().trim_matches('"')));
            }
        }
    }
    found
}
/// The folders a `.code-workspace` file lists, or `None` when it cannot be read as one.
fn listed(root: &Path, file: &Path) -> Option<Vec<(PathBuf, String)>> {
    let document = read_config(file)?;
    let folders = match document.as_object()?.get("folders") {
        None => return Some(Vec::new()),
        Some(folders) => folders.as_array()?,
    };
    let mut found = Vec::new();
    for folder in folders {
        let folder = folder.as_object()?;
        let text = |key| folder.get(key).map_or(Some(""), Value::as_str);
        let (path, name) = (text("path")?, text("name")?);
        if path.is_empty() {
            continue;
        }
        let Some(path) = normalized(&root.join(path))
            .ok()
            .filter(|path| path.to_str().is_some_and(|p| p == p.trim()))
        else {
            continue;
        };
        let name = match bounded(name.trim()) {
            name if name.is_empty() => base_name(&path),
            name => name,
        };
        found.push((path, name));
    }
    Some(found)
}
fn base_name(path: &Path) -> String {
    bounded(
        path.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default(),
    )
}
/// `workspace.scanFolders`: the repositories under `root` and the folders its
/// `.code-workspace` file lists. `None` when `root` cannot be read.
pub(super) fn scan(root: &Path) -> Option<Value> {
    fs::read_dir(root).ok()?;
    let paths = children(root);
    let file = paths.iter().find(|p| {
        p.file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n.ends_with(".code-workspace"))
    });
    let workspace = file.and_then(|file| Some((file, listed(root, file)?)));
    let mut candidates: Vec<(PathBuf, String, &str)> = workspace
        .iter()
        .flat_map(|(_, folders)| folders)
        .map(|(path, name)| (path.clone(), name.clone(), "code-workspace"))
        .collect();
    // A worktree of another repository is that repository's; a plain folder is looked into
    // once, since wrappers keep repositories under folders such as `packages`.
    let owns = |path: &Path| path.join(".git").is_dir();
    for path in paths.iter().filter(|p| visible(p)) {
        if owns(path) {
            candidates.push((path.clone(), base_name(path), "child"));
        } else if !path.join(".git").exists() {
            candidates.extend(
                children(path)
                    .into_iter()
                    .filter(|p| visible(p) && owns(p))
                    .map(|p| {
                        let name = base_name(&p);
                        (p, name, "child")
                    }),
            );
        }
    }
    let skipped = submodules(root);
    let real_root = root.canonicalize().unwrap_or_else(|_| root.to_owned());
    let mut seen = HashSet::new();
    let folders: Vec<Value> = candidates
        .into_iter()
        .filter(|(path, _, _)| {
            let real = path.canonicalize().unwrap_or_else(|_| path.clone());
            // The scanned folder and its parents are never tracked.
            !real_root.starts_with(&real)
                && seen.insert(real)
                && !skipped.contains(path)
                && path.exists()
        })
        .take(128)
        .map(|(path, name, source)| {
            json!({"path":path,"name":name,"source":source,
                "isGitRepository":path.join(".git").exists()})
        })
        .collect();
    Some(json!({
        "workspaceRoot": root,
        "isGitRepository": root.join(".git").exists(),
        "codeWorkspaceFile": workspace.map(|(file, _)| file),
        "folders": folders,
    }))
}
/// `target` with its existing part resolved through links.
fn real_location(target: &Path) -> PathBuf {
    if let Ok(real) = target.canonicalize() {
        return real;
    }
    match (target.parent(), target.file_name()) {
        (Some(parent), Some(name)) => real_location(parent).join(name),
        _ => target.to_owned(),
    }
}
/// `workspace.taskFolder`: the task folder that is, or contains, `target`.
pub(crate) fn task_folder(db: &Connection, target: &Path) -> rusqlite::Result<Value> {
    let Some(named) = target
        .is_absolute()
        .then(|| normalized(target).ok())
        .flatten()
    else {
        return Ok(Value::Null);
    };
    let real = real_location(&named);
    // Windows resolves to verbatim paths; rows written by Node do not carry that prefix.
    let plain = real
        .to_str()
        .and_then(|p| p.strip_prefix(r"\\?\"))
        .map_or_else(|| real.clone(), PathBuf::from);
    let candidates: Vec<&Path> = [&named, &real, &plain]
        .into_iter()
        .flat_map(|path| path.ancestors())
        .collect();
    db.query_row(
        "SELECT root,project_id,project_root,anchor,project_path,project_is_worktree,repositories_json
         FROM task_folders WHERE root IN (SELECT value FROM json_each(?1))
         OR real_root IN (SELECT value FROM json_each(?1)) ORDER BY length(root) DESC LIMIT 1",
        [json!(candidates).to_string()],
        |row| {
            let text = |column| row.get::<_, String>(column);
            Ok(json!({
                "root": text(0)?,
                "projectId": text(1)?,
                "projectRoot": text(2)?,
                "anchor": text(3)?,
                "projectPath": text(4)?,
                "projectIsWorktree": row.get::<_, bool>(5)?,
                "repositories": serde_json::from_str::<Value>(&text(6)?).unwrap_or_else(|_| json!([])),
            }))
        },
    )
    .optional()
    .map(Option::unwrap_or_default)
}
fn children(dir: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .collect();
    paths.sort();
    paths
}
fn visible(p: &Path) -> bool {
    p.file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|n| !n.starts_with('.') && n != "node_modules")
}
fn read_config(path: &Path) -> Option<Value> {
    crate::theme_cli::parse_settings(&fs::read_to_string(path).ok()?)
}
pub(super) fn merge(root: &Path, mut named: Vec<Value>) -> Vec<Value> {
    let Ok(real_root) = root.canonicalize() else {
        return named;
    };
    let config = read_config(&root.join("t3.json")).unwrap_or_default();
    let ignored: Vec<_> = config["ignoreRepositories"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(|s| normalized(&root.join(s)).ok())
        .collect();
    let submodules = submodules(root);
    let paths = children(root);
    let mut candidates = Vec::new();
    if let Some(config) = paths
        .iter()
        .find(|p| p.extension().is_some_and(|s| s == "code-workspace"))
        .and_then(|p| read_config(p))
    {
        for f in config["folders"].as_array().into_iter().flatten() {
            if let Some(p) = f["path"]
                .as_str()
                .filter(|s| !s.is_empty())
                .and_then(|p| normalized(&root.join(p)).ok())
                .filter(|p| p.join(".git").is_dir())
            {
                candidates.push((p, f["name"].as_str().map(String::from)))
            }
        }
    }
    for p in paths.into_iter().filter(|p| visible(p)) {
        match p.join(".git").metadata() {
            Ok(git) if git.is_dir() => candidates.push((p, None)),
            Err(_) => candidates.extend(
                children(&p)
                    .into_iter()
                    .filter(|p| visible(p) && p.join(".git").is_dir())
                    .map(|p| (p, None)),
            ),
            Ok(_) => {}
        }
    }
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    for (p, name) in candidates {
        if !p.starts_with(root)
            || ignored.iter().any(|i| p.starts_with(i))
            || submodules.contains(&p)
        {
            continue;
        }
        if let Ok(real) = p.canonicalize() {
            if real != real_root && real.starts_with(&real_root) && seen.insert(real) {
                found.push(entry(&p, name.as_deref(), true))
            }
        }
    }
    named.retain(|v| !found.iter().any(|f| f["path"] == v["path"]));
    found.truncate(128usize.saturating_sub(named.len()));
    found.extend(named);
    found
}
