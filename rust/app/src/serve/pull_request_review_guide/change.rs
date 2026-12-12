//! Port of `pullRequestReviewGuideNormalize.ts` and `pullRequestReviewGuideInput.ts`.
use crate::serve::pull_request_review::unquote;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

const MAX_EXCERPT_LINES: u64 = 25;
const SETTLED_REMARK_UNITS: usize = 200;

/// What a text generator answers. Unknown keys are dropped, as Node's schema decode does.
#[derive(Deserialize, Serialize)]
pub(crate) struct Guide {
    pub stops: Vec<Stop>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Stop {
    title: String,
    summary: String,
    #[serde(deserialize_with = "nullable")]
    attention: Option<Attention>,
    excerpts: Vec<Excerpt>,
    files: Vec<FileNote>,
    notes: Vec<Note>,
    questions: Vec<String>,
}

/// The key is required though its value may be null.
fn nullable<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<Attention>, D::Error> {
    Option::deserialize(input)
}

#[derive(Deserialize, Serialize)]
struct Attention {
    kind: Kind,
    note: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Tradeoff,
    Contract,
    Product,
    Risk,
    Accessibility,
}

#[derive(Clone, Copy, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Side {
    New,
    Old,
}

#[derive(Clone, Deserialize, Serialize)]
struct Excerpt {
    path: String,
    side: Side,
    start: u64,
    end: u64,
    caption: String,
}

#[derive(Deserialize, Serialize)]
struct FileNote {
    path: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    note: String,
}

#[derive(Deserialize, Serialize)]
struct Note {
    path: String,
    line: u64,
    title: String,
    body: String,
}

/// Line ranges of one file's hunks, as `(start, end)`.
#[derive(Default)]
struct Hunks {
    new: Vec<(u64, u64)>,
    old: Vec<(u64, u64)>,
}

pub(crate) struct Change {
    files: Vec<String>,
    hunks: HashMap<String, Hunks>,
}

/// Git quotes a name holding a tab, quote or backslash, and ends an unquoted name holding a space
/// with a tab, so the first literal tab is never part of what the file is called.
fn header_path(line: &str, prefix: &str) -> Option<String> {
    let rest = &line[4..];
    let token = rest.split('\t').next().unwrap_or(rest);
    let path = if token.starts_with('"') { unquote(token) } else { token.to_owned() };
    path.strip_prefix(prefix).map(str::to_owned)
}

/// `-a,b` or `+c,d`; a count of zero is a side with no lines.
fn hunk_range(token: &str) -> Option<(u64, u64)> {
    let (start, count) = token.split_once(',').unwrap_or((token, "1"));
    let (start, count) = (start.parse::<u64>().ok()?, count.parse::<u64>().ok()?);
    (count > 0).then(|| (start, start + count - 1))
}

pub(crate) fn parse(name_only: &str, patch: &str) -> Change {
    let mut hunks: HashMap<String, Hunks> = HashMap::new();
    let (mut old_path, mut current) = (None, None::<String>);
    // Inside a file's hunks a `--- ` or `+++ ` line is a removed or added source line.
    let mut in_hunks = false;
    for line in patch.split('\n') {
        if line.starts_with("diff --git ") {
            (old_path, current, in_hunks) = (None, None, false);
        } else if !in_hunks && line.starts_with("--- ") {
            old_path = header_path(line, "a/");
        } else if !in_hunks && line.starts_with("+++ ") {
            let Some(path) = header_path(line, "b/").or_else(|| old_path.clone()) else {
                continue;
            };
            hunks.entry(path.clone()).or_default();
            current = Some(path);
        } else if let Some(file) = current.as_ref().and_then(|path| hunks.get_mut(path)) {
            let mut parts = line.split(' ');
            let (Some("@@"), Some(old), Some(new), Some(end)) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            let (Some(old), Some(new)) = (old.strip_prefix('-'), new.strip_prefix('+')) else {
                continue;
            };
            if !end.starts_with("@@") {
                continue;
            }
            in_hunks = true;
            file.old.extend(hunk_range(old));
            file.new.extend(hunk_range(new));
        }
    }
    Change {
        files: name_only.split('\0').filter(|path| !path.is_empty()).map(str::to_owned).collect(),
        hunks,
    }
}

fn clamp(excerpt: Excerpt, change: &Change) -> Option<Excerpt> {
    let (start, end) = (excerpt.start.min(excerpt.end), excerpt.start.max(excerpt.end));
    let file = change.hunks.get(&excerpt.path)?;
    let side = match excerpt.side {
        Side::New => &file.new,
        Side::Old => &file.old,
    };
    let mut overlapping = side.iter().filter(|hunk| hunk.0 <= end && start <= hunk.1);
    let first = *overlapping.next()?;
    let last = overlapping.next_back().copied().unwrap_or(first);
    Some(Excerpt { start: start.max(first.0), end: end.min(last.1), ..excerpt })
}

fn merge(excerpts: Vec<Excerpt>) -> Vec<Excerpt> {
    let mut merged: Vec<Excerpt> = Vec::new();
    for excerpt in excerpts {
        let touching: Vec<usize> = (0..merged.len())
            .filter(|&at| {
                let other = &merged[at];
                other.path == excerpt.path
                    && other.side == excerpt.side
                    && other.start <= excerpt.end + 1
                    && excerpt.start <= other.end + 1
            })
            .collect();
        let Some((&first, rest)) = touching.split_first() else {
            merged.push(excerpt);
            continue;
        };
        // An excerpt can bridge several earlier ones; fold them all into the first.
        let caption = touching
            .iter()
            .map(|&at| &merged[at].caption)
            .find(|caption| !caption.is_empty())
            .cloned()
            .unwrap_or(excerpt.caption);
        let start = touching.iter().map(|&at| merged[at].start).fold(excerpt.start, u64::min);
        let end = touching.iter().map(|&at| merged[at].end).fold(excerpt.end, u64::max);
        for &at in rest.iter().rev() {
            merged.remove(at);
        }
        let kept = &mut merged[first];
        (kept.start, kept.end, kept.caption) = (start, end, caption);
    }
    for excerpt in &mut merged {
        excerpt.end = excerpt.end.min(excerpt.start + MAX_EXCERPT_LINES - 1);
    }
    merged
}

fn trim(text: &mut String) -> bool {
    *text = text.trim().to_owned();
    !text.is_empty()
}

pub(crate) fn normalize(guide: Guide, change: &Change) -> Guide {
    let changed: HashSet<&str> = change.files.iter().map(String::as_str).collect();
    let mut stops: Vec<Stop> = guide
        .stops
        .into_iter()
        .filter_map(|mut stop| {
            if !trim(&mut stop.title) {
                return None;
            }
            let excerpts = merge(
                std::mem::take(&mut stop.excerpts)
                    .into_iter()
                    .filter(|excerpt| changed.contains(excerpt.path.as_str()))
                    .filter_map(|excerpt| clamp(excerpt, change))
                    .collect(),
            );
            stop.attention = stop.attention.take().and_then(|mut attention| {
                trim(&mut attention.note).then_some(attention)
            });
            stop.files.retain(|file| changed.contains(file.path.as_str()));
            for file in &mut stop.files {
                if file.note.trim().is_empty() {
                    file.note.clear();
                }
            }
            stop.notes.retain_mut(|note| {
                trim(&mut note.title)
                    && excerpts.iter().any(|excerpt| {
                        excerpt.path == note.path
                            && excerpt.start <= note.line
                            && note.line <= excerpt.end
                    })
            });
            stop.questions.retain_mut(trim);
            stop.excerpts = excerpts;
            Some(stop)
        })
        .collect();

    let mut placed: HashSet<String> = stops
        .iter()
        .flat_map(|stop| stop.excerpts.iter().map(|excerpt| excerpt.path.clone()))
        .collect();
    for stop in &mut stops {
        stop.files.retain(|file| !placed.contains(&file.path));
        placed.extend(stop.files.iter().map(|file| file.path.clone()));
    }
    let unplaced: Vec<FileNote> = change
        .files
        .iter()
        .filter(|path| !placed.contains(*path))
        .map(|path| FileNote { path: path.clone(), note: String::new() })
        .collect();
    if !unplaced.is_empty() {
        stops.push(Stop {
            title: "Other files".into(),
            summary: "Changed files the tour does not otherwise cover.".into(),
            attention: None,
            excerpts: Vec::new(),
            files: unplaced,
            notes: Vec::new(),
            questions: Vec::new(),
        });
    }
    Guide { stops }
}

/// The first `units` UTF-16 units, never half a surrogate pair, and whether any were cut.
pub(crate) fn clip(text: &str, units: usize) -> (&str, bool) {
    let mut used = 0;
    for (at, c) in text.char_indices() {
        used += c.len_utf16();
        if used > units {
            return (&text[..at], true);
        }
    }
    (text, false)
}

/// A remark without HTML comments, on one line.
fn one_line(text: &str) -> String {
    let mut bare = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, comment)) = rest.split_once("<!--") {
        let Some((_, after)) = comment.split_once("-->") else {
            break;
        };
        bare.push_str(before);
        rest = after;
    }
    bare.push_str(rest);
    let flat = bare.split_whitespace().collect::<Vec<_>>().join(" ");
    match clip(&flat, SETTLED_REMARK_UNITS) {
        (head, true) => format!("{head}…"),
        (_, false) => flat,
    }
}

/// The review threads already resolved or outdated, one line each.
pub(crate) fn settled_review(activity: &Value) -> String {
    activity["reviewThreads"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|thread| thread["isResolved"] == true || thread["isOutdated"] == true)
        .filter_map(|thread| {
            let opener = thread["comments"].get(0)?;
            let state = if thread["isResolved"] == true { "resolved" } else { "outdated" };
            Some(format!(
                "- {} ({state}, {}): {}",
                thread["path"].as_str().unwrap_or(""),
                opener["author"]["login"].as_str().unwrap_or("ghost"),
                one_line(opener["body"].as_str().unwrap_or("")),
            ))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn normalizes_as_node_does() {
        let change = parse(
            "src/a b.rs\0gone.rs\0extra.rs\0",
            "diff --git a/src/a b.rs b/src/a b.rs\n--- a/src/a b.rs\t\n+++ b/src/a b.rs\t\n@@ -1 +1,40 @@\n+++ not a header\n@@ -50,0 +90,2 @@\ndiff --git a/gone.rs b/gone.rs\n--- a/gone.rs\n+++ /dev/null\n@@ -1,3 +0,0 @@\n",
        );
        let excerpt = |start: u64, end: u64, caption: &str| {
            json!({"path":"src/a b.rs","side":"new","start":start,"end":end,"caption":caption})
        };
        let guide = serde_json::from_value(json!({"stops":[{
            "title":" Shape ","summary":"s","attention":{"kind":"risk","note":" "},
            "excerpts":[excerpt(95, 30, ""), excerpt(2, 9, "two"), excerpt(10, 12, "")],
            "files":[{"path":"src/a b.rs","note":"dropped"},{"path":"gone.rs","note":" "},{"path":"no.rs","note":""}],
            "notes":[{"path":"src/a b.rs","line":3,"title":"kept","body":""},{"path":"src/a b.rs","line":80,"title":"out","body":""}],
            "questions":["", " why "]
        }]}))
        .unwrap();
        let stops = serde_json::to_value(normalize(guide, &change)).unwrap()["stops"].take();
        assert_eq!(stops[0]["title"], "Shape");
        assert_eq!(stops[0]["attention"], Value::Null);
        // 30..95 clamps to the hunks it overlaps and is cut to 25 lines; 2..12 merge.
        assert_eq!(stops[0]["excerpts"], json!([excerpt(30, 54, ""), excerpt(2, 12, "two")]));
        assert_eq!(stops[0]["files"], json!([{"path":"gone.rs"}]));
        assert_eq!(stops[0]["notes"].as_array().unwrap().len(), 1);
        assert_eq!(stops[0]["questions"], json!(["why"]));
        assert_eq!(stops[1]["files"], json!([{"path":"extra.rs"}]));
    }

    #[test]
    fn summarizes_settled_threads_on_one_line() {
        let long = format!("<!-- bot -->\nfirst\n\n{}", "x".repeat(300));
        let text = settled_review(&json!({"reviewThreads":[
            {"path":"a","isResolved":true,"comments":[{"author":{"login":"me"},"body":long}]},
            {"path":"b","isResolved":false,"isOutdated":false,"comments":[{"body":"open"}]},
        ]}));
        assert_eq!(text, format!("- a (resolved, me): first {}…", "x".repeat(194)));
    }
}
