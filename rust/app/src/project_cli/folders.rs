use super::{Result, normalized};
use crate::serve::git_vcs::loose_head_stamp;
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
    let mut units = 0;
    let name: String = name
        .chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= 128
        })
        .collect();
    let mut result =
        json!({"path":path,"name":if name.trim().is_empty(){"folder"}else{name.trim()}});
    if found {
        result["discovered"] = json!(true)
    }
    result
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
    let modules = fs::read_to_string(root.join(".gitmodules")).unwrap_or_default();
    let mut in_submodule = false;
    let mut submodules = HashSet::new();
    for line in modules.lines().map(str::trim) {
        if line.starts_with('[') {
            in_submodule = line.to_ascii_lowercase().starts_with("[submodule");
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            if in_submodule && key.trim().eq_ignore_ascii_case("path") {
                submodules.insert(root.join(value.trim().trim_matches('"')));
            }
        }
    }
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
