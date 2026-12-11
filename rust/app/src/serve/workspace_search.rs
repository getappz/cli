//! The file index behind path and content search: the files git and `.ignore` do not exclude.

use super::workspace_entries::{git_command, real, trim, workspace_root};
use icu_collator::Collator;
use regex::{Regex, RegexBuilder};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

const MAX_LISTED: usize = 25_000;
const MAX_SCANNED: usize = 200_000;
const MAX_MATCHES_PER_FILE: usize = 100;
const MAX_LINE_UNITS: usize = 512;
const MAX_SEARCHED_BYTES: u64 = 10 * 1024 * 1024;
const CONTENT_TIME_BUDGET: Duration = Duration::from_secs(10);
/// Long enough that typing a query does not walk the tree for every key.
const SCAN_TTL: Duration = Duration::from_secs(2);

struct Scan {
    files: Vec<String>,
    truncated: bool,
}

fn scan(root: &Path) -> Arc<Scan> {
    static CACHE: LazyLock<Mutex<HashMap<PathBuf, (Instant, Arc<Scan>)>>> =
        LazyLock::new(Default::default);
    let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    cache.retain(|_, (at, _)| at.elapsed() < SCAN_TTL);
    if let Some((_, found)) = cache.get(root) {
        return found.clone();
    }
    drop(cache);
    let found = Arc::new(walk(root, MAX_SCANNED));
    CACHE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(root.to_owned(), (Instant::now(), found.clone()));
    found
}

fn walk(root: &Path, limit: usize) -> Scan {
    let real_root = real(root).unwrap_or_else(|_| root.to_owned());
    let mut files = Vec::new();
    let entries = ignore::WalkBuilder::new(root)
        .hidden(false)
        .sort_by_file_name(Ord::cmp)
        .filter_entry(|entry| entry.file_name() != ".git")
        .build();
    for entry in entries.flatten() {
        let Some(kind) = entry.file_type() else {
            continue;
        };
        // A link counts when it names a file that stays inside the workspace.
        let file = kind.is_file()
            || (kind.is_symlink()
                && real(entry.path()).is_ok_and(|p| p.starts_with(&real_root) && p.is_file()));
        let Ok(relative) = entry.path().strip_prefix(root) else {
            continue;
        };
        if !file {
            continue;
        }
        if files.len() == limit {
            return Scan {
                files,
                truncated: true,
            };
        }
        let relative = relative.to_string_lossy();
        files.push(if cfg!(windows) {
            relative.replace('\\', "/")
        } else {
            relative.into_owned()
        });
    }
    Scan {
        files,
        truncated: false,
    }
}

fn directories(files: &[String]) -> BTreeSet<&str> {
    let mut found = BTreeSet::new();
    for file in files {
        let mut path = file.as_str();
        while let Some((parent, _)) = path.rsplit_once('/') {
            if !found.insert(parent) {
                break;
            }
            path = parent;
        }
    }
    found
}

fn entry(path: &str, kind: &str) -> Value {
    json!({"path":path, "kind":kind})
}

fn failure(
    tag: &str,
    cwd: &str,
    what: &str,
    fields: serde_json::Map<String, Value>,
    extra: Value,
) -> Value {
    let mut e = json!({"_tag":tag, "cwd":cwd,
        "message":format!("Failed to {what} in '{cwd}'.")});
    for (key, value) in fields.into_iter().chain(
        extra
            .as_object()
            .into_iter()
            .flatten()
            .map(|(k, v)| (k.clone(), v.clone())),
    ) {
        e[key] = value;
    }
    e
}

pub(super) fn list(input: &Value) -> Result<Value, Value> {
    let cwd = input["cwd"]
        .as_str()
        .map(trim)
        .filter(|s| !s.is_empty())
        .ok_or(Value::Null)?;
    let root = workspace_root(cwd).map_err(|fields| {
        failure(
            "ProjectListEntriesError",
            cwd,
            "list workspace entries",
            fields,
            Value::Null,
        )
    })?;
    let scan = scan(&root);
    let files = &scan.files[..scan.files.len().min(MAX_LISTED)];
    let mut entries: Vec<(&str, &str)> = files
        .iter()
        .map(|path| (path.as_str(), "file"))
        .chain(directories(files).into_iter().map(|p| (p, "directory")))
        .collect();
    match Collator::try_new(Default::default(), Default::default()) {
        Ok(collator) => entries.sort_by(|a, b| collator.compare(a.0, b.0)),
        Err(_) => entries.sort(),
    }
    let truncated = scan.truncated || files.len() < scan.files.len() || entries.len() > MAX_LISTED;
    entries.truncate(MAX_LISTED);
    let entries: Vec<_> = entries.into_iter().map(|(p, k)| entry(p, k)).collect();
    Ok(json!({"entries":entries, "truncated":truncated}))
}

/// Lower is closer: whole name, name prefix, name part, path part, then letters in order.
fn rank(path: &str, tokens: &[&str]) -> Option<u32> {
    let name = path.rsplit('/').next().unwrap_or(path);
    let in_order = |text: &str, token: &str| {
        let mut chars = text.chars();
        token.chars().all(|wanted| chars.any(|c| c == wanted))
    };
    tokens.iter().try_fold(0, |total, token| {
        let rank = if name == *token {
            0
        } else if name.starts_with(token) {
            1
        } else if name.contains(token) {
            2
        } else if path.contains(token) {
            3
        } else if in_order(name, token) {
            4
        } else if in_order(path, token) {
            5
        } else {
            return None;
        };
        Some(total + rank)
    })
}

fn image(path: &str) -> bool {
    path.rsplit_once('.').is_some_and(|(_, extension)| {
        [
            "avif", "gif", "icns", "ico", "jpg", "jpeg", "png", "svg", "webp",
        ]
        .iter()
        .any(|known| extension.eq_ignore_ascii_case(known))
    })
}

/// The index skips ignored folders, where agents often put worktrees (`.worktrees/x`).
/// A path relative to such a worktree is found only when it names an existing file exactly.
fn nested_worktree_files(root: &Path, query: &str, indexed: &[(&str, &str)]) -> Vec<String> {
    let mut relative = query.replace('\\', "/");
    while let Some(rest) = relative.strip_prefix("./") {
        relative = rest.to_owned();
    }
    if !relative.contains('/')
        || relative.ends_with('/')
        || Path::new(&relative).has_root()
        || relative.get(1..3) == Some(":/")
        || relative.split('/').any(|s| s == "..")
        || indexed.iter().any(|(path, kind)| {
            *kind == "file"
                && path
                    .strip_suffix(&relative)
                    .is_some_and(|head| head.is_empty() || head.ends_with('/'))
        })
    {
        return Vec::new();
    }
    let Some((0, listed)) = git_command(root, &["worktree", "list", "--porcelain", "-z"], None)
    else {
        return Vec::new();
    };
    let Ok(real_root) = real(root) else {
        return Vec::new();
    };
    listed
        .split("\0\0")
        .filter_map(|record| {
            let fields: Vec<_> = record.split('\0').collect();
            // A prunable record's folder is gone; another checkout may now sit there.
            if fields.iter().any(|f| f.starts_with("prunable")) {
                return None;
            }
            let worktree = fields.iter().find_map(|f| f.strip_prefix("worktree "))?;
            let worktree = real(Path::new(worktree)).ok()?;
            let inside = worktree.strip_prefix(&real_root).ok()?.to_str()?;
            if inside.is_empty() {
                return None;
            }
            let candidate = format!("{}/{relative}", inside.replace('\\', "/"));
            real_root.join(&candidate).is_file().then_some(candidate)
        })
        .collect()
}

fn limit_of(input: &Value, max: u64) -> Result<usize, Value> {
    input["limit"]
        .as_u64()
        .filter(|n| (1..=max).contains(n))
        .map(|n| n as usize)
        .ok_or(Value::Null)
}

pub(super) fn search(input: &Value) -> Result<Value, Value> {
    let cwd = input["cwd"]
        .as_str()
        .map(trim)
        .filter(|s| !s.is_empty())
        .ok_or(Value::Null)?;
    let raw = trim(input["query"].as_str().ok_or(Value::Null)?);
    if raw.encode_utf16().count() > 256 {
        return Err(Value::Null);
    }
    let limit = limit_of(input, 200)?;
    let kind = match input.get("kind") {
        None => None,
        Some(v) => Some(
            v.as_str()
                .filter(|k| matches!(*k, "file" | "directory"))
                .ok_or(Value::Null)?,
        ),
    };
    let image_only = match input.get("imageOnly") {
        None => false,
        Some(v) => v.as_bool().ok_or(Value::Null)?,
    };
    let root = workspace_root(cwd).map_err(|fields| {
        failure(
            "ProjectSearchEntriesError",
            cwd,
            "search workspace entries",
            fields,
            json!({"queryLength":raw.encode_utf16().count(), "limit":limit}),
        )
    })?;
    static PREFIX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(?:[@/]|\.{1,2}(?:/|$))+").unwrap());
    let query = PREFIX.replace(raw, "").to_lowercase();
    let tokens: Vec<&str> = query.split_whitespace().collect();
    let scan = scan(&root);
    let wanted = if image_only { Some("file") } else { kind };
    let folders = directories(&scan.files);
    let candidates = scan
        .files
        .iter()
        .map(|path| (path.as_str(), "file"))
        .chain(folders.into_iter().map(|p| (p, "directory")));
    let mut matches: Vec<(u32, usize, &str, &str)> = candidates
        .filter(|(path, kind)| wanted.is_none_or(|w| w == *kind) && (!image_only || image(path)))
        .filter_map(|(path, kind)| {
            rank(&path.to_lowercase(), &tokens).map(|rank| (rank, path.len(), path, kind))
        })
        .collect();
    // With no query the order carries no meaning, so keep it by path.
    if tokens.is_empty() {
        matches.sort_by_key(|m| m.2);
    } else {
        matches.sort();
    }
    let indexed: Vec<(&str, &str)> = matches.iter().map(|m| (m.2, m.3)).collect();
    let nested = if kind == Some("directory") || image_only {
        Vec::new()
    } else {
        nested_worktree_files(&root, raw, &indexed)
    };
    let truncated = scan.truncated || nested.len() + indexed.len() > limit;
    let entries: Vec<_> = nested
        .iter()
        .map(|path| entry(path, "file"))
        .chain(indexed.iter().map(|(path, kind)| entry(path, kind)))
        .take(limit)
        .collect();
    Ok(json!({"entries":entries, "truncated":truncated}))
}

fn units(text: &str) -> usize {
    text.encode_utf16().count()
}

fn word(c: Option<char>) -> bool {
    static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[\p{L}\p{M}\p{N}_]$").unwrap());
    c.is_some_and(|c| WORD.is_match(c.encode_utf8(&mut [0; 4])))
}

/// UTF-16 offsets, as the browser indexes strings.
fn ranges(line: &str, pattern: &Regex, whole_word: bool) -> Option<Vec<(usize, usize)>> {
    let found: Vec<_> = pattern
        .find_iter(line)
        .filter(|m| {
            !whole_word
                || (!word(line[..m.start()].chars().next_back())
                    && !word(line[m.end()..].chars().next()))
        })
        .map(|m| {
            let start = units(&line[..m.start()]);
            (start, start + units(m.as_str()))
        })
        .collect();
    (!found.is_empty()).then_some(found)
}

fn shown(line: &str) -> &str {
    let mut count = 0;
    for (index, c) in line.char_indices() {
        count += c.len_utf16();
        if count > MAX_LINE_UNITS {
            return &line[..index];
        }
    }
    line
}

pub(super) fn search_contents(input: &Value) -> Result<Value, Value> {
    let cwd = input["cwd"]
        .as_str()
        .map(trim)
        .filter(|s| !s.is_empty())
        .ok_or(Value::Null)?;
    let query = input["query"]
        .as_str()
        .filter(|s| !s.is_empty() && units(s) <= 256)
        .ok_or(Value::Null)?;
    let limit = limit_of(input, 500)?;
    let flag = |key: &str| input[key].as_bool().ok_or(Value::Null);
    let (case_sensitive, whole_word, use_regex) = (
        flag("caseSensitive")?,
        flag("wholeWord")?,
        flag("useRegex")?,
    );
    let root = workspace_root(cwd).map_err(|fields| {
        failure(
            "ProjectSearchContentsError",
            cwd,
            "search workspace contents",
            fields,
            json!({"queryLength":units(query), "limit":limit}),
        )
    })?;
    let build = |pattern: &str| {
        RegexBuilder::new(pattern)
            .case_insensitive(!case_sensitive)
            .build()
    };
    let literal = || build(&regex::escape(query)).map_err(|_| Value::Null);
    let mut fallback = None;
    let pattern = if use_regex {
        match build(query) {
            Ok(pattern) => pattern,
            Err(error) => {
                let text = error.to_string();
                fallback = Some(text.lines().last().unwrap_or("Invalid regex").to_owned());
                literal()?
            }
        }
    } else {
        literal()?
    };
    let deadline = Instant::now() + CONTENT_TIME_BUDGET;
    let scan = scan(&root);
    let mut matches = Vec::new();
    let mut cut_off = scan.truncated;
    'files: for path in &scan.files {
        if Instant::now() > deadline {
            cut_off = true;
            break;
        }
        let file = root.join(path);
        if !fs::metadata(&file).is_ok_and(|m| m.is_file() && m.len() <= MAX_SEARCHED_BYTES) {
            continue;
        }
        let Ok(bytes) = fs::read(&file) else {
            continue;
        };
        if bytes[..bytes.len().min(8000)].contains(&0) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        let found = text
            .strip_prefix('\u{feff}')
            .unwrap_or(&text)
            .lines()
            .enumerate()
            .filter_map(|(index, line)| {
                ranges(line, &pattern, whole_word).map(|found| (index + 1, line, found))
            })
            .take(MAX_MATCHES_PER_FILE);
        for (number, line, found) in found {
            let content = shown(line);
            let end = units(content);
            let found: Vec<_> = found
                .into_iter()
                .filter(|range| range.1 <= end)
                .map(|(start, end)| json!({"start":start, "end":end}))
                .collect();
            matches.push(
                json!({"path":path, "lineNumber":number, "lineContent":content,
                "matchRanges":found}),
            );
            if matches.len() > limit {
                break 'files;
            }
        }
    }
    let truncated = cut_off || matches.len() > limit;
    matches.truncate(limit);
    let mut result = json!({"matches":matches, "truncated":truncated});
    if let Some(error) = fallback {
        result["regexFallbackError"] = error.into();
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> tempfile::TempDir {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        assert!(matches!(
            git_command(root, &["init", "-q"], None),
            Some((0, _))
        ));
        fs::create_dir_all(root.join("src/ui")).unwrap();
        fs::create_dir(root.join("build")).unwrap();
        fs::write(root.join(".gitignore"), "build/\n").unwrap();
        fs::write(root.join("build/app.rs"), "needle").unwrap();
        fs::write(root.join("src/app.rs"), "a needle\r\n😀 Needles needle_x\n").unwrap();
        fs::write(root.join("src/ui/logo.PNG"), b"\0needle").unwrap();
        temp
    }

    fn paths(value: &Value) -> Vec<&str> {
        value["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["path"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn lists_and_ranks_unignored_paths() {
        let temp = fixture();
        let root = temp.path();
        let listed = list(&json!({"cwd":root})).unwrap();
        assert_eq!(
            paths(&listed),
            [
                ".gitignore",
                "src",
                "src/app.rs",
                "src/ui",
                "src/ui/logo.PNG"
            ]
        );
        let find = |query: &str, extra: Value| {
            let mut input = json!({"cwd":root, "query":query, "limit":10});
            for (key, value) in extra.as_object().into_iter().flatten() {
                input[key] = value.clone();
            }
            search(&input).unwrap()
        };
        assert_eq!(paths(&find("@./app", Value::Null)), ["src/app.rs"]);
        assert_eq!(paths(&find("u", json!({"kind":"directory"}))), ["src/ui"]);
        assert_eq!(
            paths(&find("", json!({"imageOnly":true}))),
            ["src/ui/logo.PNG"]
        );
        assert_eq!(find("s", json!({"limit":1}))["truncated"], true);
    }

    #[test]
    fn searches_text_files_with_utf16_ranges() {
        let temp = fixture();
        let find = |query: &str, whole: bool, regex: bool| {
            search_contents(&json!({"cwd":temp.path(), "query":query, "limit":10,
                "caseSensitive":false, "wholeWord":whole, "useRegex":regex}))
            .unwrap()
        };
        assert_eq!(
            find("needle", false, false)["matches"],
            json!([
                {"path":"src/app.rs","lineNumber":1,"lineContent":"a needle",
                 "matchRanges":[{"start":2,"end":8}]},
                {"path":"src/app.rs","lineNumber":2,"lineContent":"😀 Needles needle_x",
                 "matchRanges":[{"start":3,"end":9},{"start":11,"end":17}]},
            ])
        );
        assert_eq!(
            find("needle", true, false)["matches"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let invalid = find("need(", false, true);
        assert!(invalid["regexFallbackError"].is_string());
        assert_eq!(invalid["matches"], json!([]));
    }
}
