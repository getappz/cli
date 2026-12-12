//! Line comments on a review, and the `pull_request_review` tool. GitHub only.
use super::{
    pull_request_ci::Target,
    pull_request_respond::{check_branch, send},
};
use regex::Regex;
use serde_json::{Value, json};
use std::path::Path;

const DIFF_PAGES: usize = 10;

/// The error is the tool's whole message. Arguments have passed their schema.
pub(crate) fn call(dir: &Path, args: &Value, target: &Target) -> Result<Value, String> {
    check_branch(dir, target)?;
    let send = |tag: &str, operation: &str, extra: Value| send(dir, target, tag, operation, extra);
    let wanted: &[Value] = args["comments"].as_array().map_or(&[], Vec::as_slice);
    let mut placed: Vec<Option<Value>> = vec![None; wanted.len()];
    // Comments whose end line some page showed, so a failure names the line that is missing.
    let mut shown = vec![false; wanted.len()];
    let mut cursor = Value::Null;
    for _ in 0..DIFF_PAGES {
        if placed.iter().all(Option::is_some) {
            break;
        }
        let extra = match cursor {
            Value::Null => json!({}),
            _ => json!({"cursor":cursor}),
        };
        let diff = send("pullRequests.diff", "diff", extra)?;
        let patch = diff["patch"].as_str().unwrap_or("");
        for (index, comment) in wanted.iter().enumerate() {
            if placed[index].is_some() {
                continue;
            }
            let path = comment["path"].as_str().unwrap_or("");
            let side = comment["side"].as_str().unwrap_or("new");
            let at = |line: &Value| position(patch, path, line.as_u64()?, side);
            let Some(end) = at(&comment["line"]) else {
                continue;
            };
            shown[index] = true;
            let mut draft = json!({"path":path,"position":end,"body":comment["body"]});
            if !comment["startLine"].is_null() {
                let Some(start) = at(&comment["startLine"]) else {
                    continue;
                };
                draft["startPosition"] = start;
            }
            placed[index] = Some(draft);
        }
        cursor = diff["nextCursor"].clone();
        if cursor.is_null() {
            break;
        }
    }
    if let Some(index) = placed.iter().position(Option::is_none) {
        let comment = &wanted[index];
        let line = match comment["startLine"].as_u64() {
            Some(start) if shown[index] => start,
            _ => comment["line"].as_u64().unwrap_or(0),
        };
        return Err(format!(
            "{} line {line} ({} side) is not in this PR's diff. Comment on a changed line or one shown around it.",
            comment["path"].as_str().unwrap_or(""),
            comment["side"].as_str().unwrap_or("new"),
        ));
    }
    let mut extra = json!({"verdict":args["verdict"],"body":args["body"].as_str().unwrap_or(""),
        "comments":placed});
    if !args["expectedHeadSha"].is_null() {
        extra["expectedHeadSha"] = args["expectedHeadSha"].clone();
    }
    send("pullRequests.submitReview", "submitReview", extra)?;
    Ok(
        json!({"host":target.host,"repository":target.repository,"number":target.number,
        "url":target.url}),
    )
}

/// Where a line of `path` sits in a unified patch. `new` numbers the head, `old` the base.
fn position(patch: &str, path: &str, line: u64, side: &str) -> Option<Value> {
    let hunk = Regex::new(r"^@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@").ok()?;
    let new_side = side == "new";
    let (mut old_path, mut in_file, mut in_hunks) = (None, false, false);
    let (mut old_line, mut new_line) = (0u64, 0u64);
    for text in patch.split('\n') {
        if text.starts_with("diff --git ") {
            (old_path, in_file, in_hunks) = (None, false, false);
        } else if !in_hunks && text.starts_with("--- ") {
            old_path = header_path(text, "a/");
        } else if !in_hunks && text.starts_with("+++ ") {
            in_file = header_path(text, "b/")
                .or_else(|| old_path.clone())
                .as_deref()
                == Some(path);
        } else if text.starts_with("@@") {
            // Every file's hunks count, so another file's `+++ ` source line is never a header.
            let Some(header) = hunk.captures(text) else {
                continue;
            };
            in_hunks = true;
            old_line = header[1].parse().ok()?;
            new_line = header[2].parse().ok()?;
        } else if in_file && in_hunks {
            match text.as_bytes().first() {
                Some(b'+') => {
                    if new_side && new_line == line {
                        return Some(json!({"kind":"added","newLine":new_line}));
                    }
                    new_line += 1;
                }
                Some(b'-') => {
                    if !new_side && old_line == line {
                        return Some(json!({"kind":"deleted","oldLine":old_line}));
                    }
                    old_line += 1;
                }
                Some(b' ') => {
                    if (if new_side { new_line } else { old_line }) == line {
                        return Some(json!({"kind":"context","oldLine":old_line,
                            "newLine":new_line,"side":if new_side { "right" } else { "left" }}));
                    }
                    old_line += 1;
                    new_line += 1;
                }
                _ => {}
            }
        }
    }
    None
}

fn header_path(line: &str, prefix: &str) -> Option<String> {
    let token = line.get(4..)?.split('\t').next()?;
    let path = if token.starts_with('"') {
        unquote(token)
    } else {
        token.to_owned()
    };
    path.strip_prefix(prefix).map(str::to_owned)
}

/// Git's C-style quoting: octal escapes are bytes, so they join before UTF-8 decoding.
pub(super) fn unquote(token: &str) -> String {
    let body = token
        .strip_prefix('"')
        .and_then(|token| token.strip_suffix('"'))
        .unwrap_or(token)
        .as_bytes();
    let mut bytes = Vec::with_capacity(body.len());
    let mut at = 0;
    while at < body.len() {
        let (byte, used) = match (body[at], body.get(at + 1)) {
            (b'\\', Some(&escaped)) => match escaped {
                b'a' => (7, 2),
                b'b' => (8, 2),
                b'f' => (12, 2),
                b'n' => (b'\n', 2),
                b'r' => (b'\r', 2),
                b't' => (b'\t', 2),
                b'v' => (11, 2),
                _ => body
                    .get(at + 1..at + 4)
                    .and_then(|digits| std::str::from_utf8(digits).ok())
                    .and_then(|digits| u8::from_str_radix(digits, 8).ok())
                    .map_or((escaped, 2), |byte| (byte, 4)),
            },
            (byte, _) => (byte, 1),
        };
        bytes.push(byte);
        at += used;
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// One draft comment as GitHub's REST review takes it.
pub(super) fn rest_comment(draft: &Value) -> Value {
    let place = |position: &Value| {
        let left = position["kind"] == "deleted" || position["side"] == "left";
        let line = &position[if left { "oldLine" } else { "newLine" }];
        (line.clone(), if left { "LEFT" } else { "RIGHT" })
    };
    let (line, side) = place(&draft["position"]);
    let mut comment = json!({"path":draft["path"],"line":line,"side":side,"body":draft["body"]});
    if !draft["startPosition"].is_null() {
        // GitHub refuses a start that is the end itself, so a one-line range is sent as one line.
        let (start_line, start_side) = place(&draft["startPosition"]);
        if (&start_line, start_side) != (&line, side) {
            comment["start_line"] = start_line;
            comment["start_side"] = start_side.into();
        }
    }
    comment
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATCH: &str = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -3,3 +3,3 @@\n keep\n-gone\n+came\n tail\ndiff --git \"a/\\303\\251\" \"b/\\303\\251\"\n--- \"a/\\303\\251\"\n+++ \"b/\\303\\251\"\n@@ -1 +1 @@\n-x\n+y\n";

    #[test]
    fn places_lines_by_side_and_builds_github_comments() {
        assert_eq!(
            position(PATCH, "a.rs", 4, "new"),
            Some(json!({"kind":"added","newLine":4}))
        );
        assert_eq!(
            position(PATCH, "a.rs", 4, "old"),
            Some(json!({"kind":"deleted","oldLine":4}))
        );
        assert_eq!(
            position(PATCH, "é", 1, "new"),
            Some(json!({"kind":"added","newLine":1}))
        );
        assert_eq!(position(PATCH, "a.rs", 9, "new"), None);
        let start = position(PATCH, "a.rs", 3, "old").unwrap();
        let end = position(PATCH, "a.rs", 4, "new").unwrap();
        assert_eq!(
            rest_comment(&json!({"path":"a.rs","position":end,"startPosition":start,"body":"b"})),
            json!({"path":"a.rs","line":4,"side":"RIGHT","start_line":3,"start_side":"LEFT","body":"b"})
        );
        assert_eq!(
            rest_comment(&json!({"path":"a.rs","position":end,"startPosition":end,"body":"b"})),
            json!({"path":"a.rs","line":4,"side":"RIGHT","body":"b"})
        );
    }
}
