//! Node's `pullRequestWatch.ts`: what a read of a watched pull request is news for, and the
//! message that wakes the agent with it.
use chrono::{DateTime, SecondsFormat};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::LazyLock;

/// Bounds consecutive comment-only wakes to stop bot reply loops.
pub(super) const WAKE_LIMIT: u64 = 10;
/// How long a head may go without any check before the agent is told none reported.
pub(super) const NO_CHECKS_MS: i64 = 15 * 60_000;
const LISTED_ITEMS: usize = 10;
const SNIPPET_LENGTH: usize = 200;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(super) struct Watch {
    pub started_at: String,
    pub head_sha: Option<String>,
    pub failed_checks: Vec<String>,
    pub passed: bool,
    pub passed_checks: Vec<String>,
    pub owed_checks: Vec<String>,
    pub awaiting_approval: Vec<String>,
    pub approval_announced: bool,
    pub remarks_through: String,
    pub remark_ids: Vec<String>,
    pub conflicting: bool,
    pub wakes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub awaiting_baseline: Option<String>,
    pub checks_awaited_since: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checks_pending: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
    /// Fields only Node's host reads fill, kept as saved.
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

pub(super) struct Report {
    pub changes: Vec<Change>,
    pub next: Watch,
    pub exhausted: bool,
}

pub(super) enum Change {
    ChecksFailed(Vec<Value>),
    ChecksPassed { count: usize, required: bool },
    ChecksFinished { passed: usize, failing: Vec<Value> },
    AwaitingApproval(Vec<Value>),
    Remarks(Vec<Value>),
    NoChecks { minutes: i64 },
    Conflicting,
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

fn status(check: &Value) -> &str {
    text(check, "status")
}

fn failed(check: &Value) -> bool {
    matches!(status(check), "failure" | "cancelled")
}

fn names<'a>(checks: impl IntoIterator<Item = &'a Value>) -> Vec<String> {
    checks
        .into_iter()
        .map(|check| text(check, "name").to_owned())
        .collect()
}

/// A GitHub Actions job's URL extends its workflow run's URL.
fn workflow_run(url: &str) -> Option<&str> {
    static RUN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^.*/actions/runs/\d+").expect("valid pattern"));
    RUN.find(url).map(|found| found.as_str())
}

fn millis(value: &str) -> i64 {
    DateTime::parse_from_rfc3339(value).map_or(0, |at| at.timestamp_millis())
}

fn iso(millis: i64) -> String {
    DateTime::from_timestamp_millis(millis)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn review_acknowledgement(remark: &Value) -> bool {
    static ACK: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"<!-- This is an auto-generated reply by CodeRabbit -->[\s\S]*?<summary>[^\p{L}<]*Actions? performed</summary>\s*(?:<dl>\s*<dd>\s*<br>\s*)?(?:Full review|Review) triggered\.")
            .expect("valid pattern")
    });
    let login = text(&remark["author"], "login").to_lowercase();
    login.strip_suffix("[bot]").unwrap_or(&login) == "coderabbitai"
        && ACK.is_match(&text(remark, "body").chars().take(1_000).collect::<String>())
}

fn active_at(remark: &Value) -> &str {
    remark["editedAt"]
        .as_str()
        .unwrap_or_else(|| text(remark, "createdAt"))
}

/// `remarks` is `None` when the comments could not all be read.
pub(super) fn evaluate(
    watch: &Watch,
    detail: &Value,
    remarks: Option<&[Value]>,
    now: i64,
) -> Report {
    let mut changes = Vec::new();
    // A read without a head says nothing about pushes, so it keeps the last known one.
    let head_sha = detail["headSha"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| watch.head_sha.clone());
    let head_moved = watch.head_sha.is_some() && head_sha != watch.head_sha;
    let baseline = watch.awaiting_baseline.is_some() && !head_moved;
    let mut next = if head_moved {
        Watch {
            failed_checks: Vec::new(),
            passed: false,
            passed_checks: Vec::new(),
            owed_checks: Vec::new(),
            awaiting_approval: Vec::new(),
            approval_announced: false,
            checks_pending: Some(false),
            ..watch.clone()
        }
    } else {
        let pending = watch
            .checks_pending
            .unwrap_or(watch.checks_awaited_since.is_some());
        Watch {
            checks_pending: Some(pending),
            ..watch.clone()
        }
    };
    let checks: Vec<Value> = detail["checks"].as_array().cloned().unwrap_or_default();
    let failing: Vec<Value> = checks.iter().filter(|c| failed(c)).cloned().collect();
    let awaiting: Vec<Value> = checks
        .iter()
        .filter(|c| status(c) == "action-required")
        .cloned()
        .collect();
    let failed_before = next.failed_checks.clone();
    let newly_failed: Vec<Value> = failing
        .iter()
        .filter(|c| !failed_before.iter().any(|name| name == text(c, "name")))
        .cloned()
        .collect();
    let mut told_failed = false;
    if !checks.is_empty() {
        next.checks_pending = Some(checks.iter().any(|c| status(c) == "pending"));
        // The baseline hides failures from before the watch, but CI running at the start can
        // fail before the first read.
        told_failed = !newly_failed.is_empty() && (!baseline || watch.checks_pending == Some(true));
        if told_failed {
            changes.push(Change::ChecksFailed(newly_failed.clone()));
        }
        if !next.approval_announced && !awaiting.is_empty() {
            if !baseline {
                changes.push(Change::AwaitingApproval(awaiting.clone()));
            }
            next.approval_announced = true;
        }
        next.failed_checks = names(&failing);

        // Approval reads can omit gated runs. Keep each hold until its jobs finish.
        let key = |c: &Value| {
            workflow_run(text(c, "url"))
                .unwrap_or_else(|| text(c, "name"))
                .to_owned()
        };
        let mut holds: Vec<String> = Vec::new();
        for held in awaiting.iter().map(key) {
            if !holds.contains(&held) {
                holds.push(held);
            }
        }
        let jobs_pending = checks.iter().any(|c| {
            status(c) == "pending" && (c["url"].is_null() || workflow_run(text(c, "url")).is_some())
        });
        let finished = |held: &str| {
            !jobs_pending
                && checks.iter().any(|c| {
                    !matches!(status(c), "action-required" | "pending")
                        && workflow_run(text(c, "url")) == Some(held)
                })
        };
        let unfinished = |name: &str| {
            let mut matching = checks.iter().filter(|c| text(c, "name") == name).peekable();
            matching.peek().is_none()
                || matching.any(|c| matches!(status(c), "pending" | "action-required"))
        };
        for held in &next.awaiting_approval {
            let kept = if workflow_run(held) == Some(held.as_str()) {
                !finished(held)
            } else {
                unfinished(held)
            };
            if kept && !holds.contains(held) {
                holds.push(held.clone());
            }
        }
        next.awaiting_approval = holds;
    }
    let required: Vec<&Value> = checks.iter().filter(|c| c["required"] == true).collect();
    let gate: Vec<&Value> = if required.is_empty() {
        checks.iter().collect()
    } else {
        required.clone()
    };
    let passed_now = next.awaiting_approval.is_empty()
        && gate.iter().all(|c| status(c) != "pending" && !failed(c));
    if !checks.is_empty() {
        let gate_names = names(gate.iter().copied());
        let told = if next.passed && next.passed_checks.is_empty() {
            gate_names.clone()
        } else {
            next.passed_checks.clone()
        };
        // Checks can start and finish between sweeps; a new name in the gate is news.
        let gate_grew = gate_names.iter().any(|name| !told.contains(name));
        let owed_before = next.owed_checks.clone();
        // Other checks still pending when required ones passed are owed one wake when all settle.
        let owed: Vec<String> = if passed_now && next.passed {
            names(checks.iter().filter(|c| {
                c["required"] != true && owed_before.iter().any(|name| name == text(c, "name"))
            }))
        } else {
            Vec::new()
        };
        let settled = failing.is_empty()
            && next.awaiting_approval.is_empty()
            && checks.iter().all(|c| status(c) != "pending");
        let owes = !owed.is_empty();
        next.owed_checks = owed;
        if passed_now && (!next.passed || gate_grew) {
            // CI running at the start that has since settled green is news.
            if !baseline || (watch.checks_pending == Some(true) && settled) {
                changes.push(Change::ChecksPassed {
                    count: gate.len(),
                    required: !required.is_empty(),
                });
            }
            next.owed_checks = if required.is_empty() {
                Vec::new()
            } else {
                names(
                    checks
                        .iter()
                        .filter(|c| c["required"] != true && status(c) == "pending"),
                )
            };
        } else if settled && owes {
            changes.push(Change::ChecksPassed {
                count: checks.len(),
                required: false,
            });
            next.owed_checks = Vec::new();
        } else if gate.iter().any(|c| failed(c)) {
            // A failed gate owes one wake once every check has finished.
            let rerun = failed_before
                .iter()
                .any(|name| !next.failed_checks.contains(name));
            let running = !next.awaiting_approval.is_empty()
                || checks
                    .iter()
                    .any(|c| matches!(status(c), "pending" | "action-required"));
            if running {
                if !owed_before.is_empty() || rerun || !newly_failed.is_empty() {
                    next.owed_checks = next.failed_checks.clone();
                }
            } else if !owed_before.is_empty()
                || rerun
                || (told_failed && failing.len() < checks.len())
            {
                changes.push(Change::ChecksFinished {
                    passed: checks.iter().filter(|c| status(c) == "success").count(),
                    failing: failing.clone(),
                });
            }
        }
        next.passed = passed_now;
        // Without required checks, told names add up, so a varying check list cannot wake twice.
        next.passed_checks = if !passed_now {
            Vec::new()
        } else if !required.is_empty() {
            gate_names
        } else {
            let mut told = told;
            for name in gate_names {
                if !told.contains(&name) {
                    told.push(name);
                }
            }
            told
        };
    }

    // Only a head never read with checks waits for them.
    let awaited_before = if head_moved || watch.awaiting_baseline.as_deref() == Some("all") {
        Some(iso(now))
    } else {
        watch.checks_awaited_since.clone()
    };
    next.checks_awaited_since = if checks.is_empty() {
        awaited_before
    } else {
        None
    };
    let awaited = next
        .checks_awaited_since
        .as_deref()
        .map_or(0, |since| now - millis(since));
    if awaited >= NO_CHECKS_MS {
        if detail["capabilities"]["checksAlwaysReport"] == true {
            changes.push(Change::NoChecks {
                minutes: (awaited + 30_000) / 60_000,
            });
        }
        next.checks_awaited_since = None;
        next.checks_pending = Some(false);
    } else if next.checks_awaited_since.is_some() {
        next.checks_pending = Some(true);
    }

    let own = detail["viewer"]
        .as_str()
        .or_else(|| detail["author"]["login"].as_str())
        .map(str::to_lowercase);
    let through = millis(&watch.remarks_through);
    // Hosts can stamp remarks to the second, so remarks at the boundary are told apart by ID.
    let fresh: Vec<&Value> = remarks
        .unwrap_or_default()
        .iter()
        .filter(|remark| {
            let at = millis(active_at(remark));
            (at > through
                || (at == through && !watch.remark_ids.iter().any(|id| id == text(remark, "id"))))
                && remark["author"]["login"].as_str().map(str::to_lowercase) != own
        })
        .collect();
    let actionable: Vec<Value> = fresh
        .iter()
        .filter(|remark| !review_acknowledgement(remark))
        .map(|remark| (*remark).clone())
        .collect();
    if !actionable.is_empty() {
        changes.push(Change::Remarks(actionable));
    }
    let latest = fresh
        .iter()
        .map(|remark| millis(active_at(remark)))
        .fold(through, i64::max);
    let at_latest: Vec<&&Value> = fresh
        .iter()
        .filter(|remark| millis(active_at(remark)) == latest)
        .collect();
    if latest != through {
        next.remarks_through = at_latest
            .first()
            .map(|remark| active_at(remark).to_owned())
            .unwrap_or_default();
        next.remark_ids.clear();
    }
    next.remark_ids
        .extend(at_latest.iter().map(|remark| text(remark, "id").to_owned()));

    // A conflict a push did not resolve is news for the new head.
    let told_conflict = !head_moved && watch.conflicting;
    let mergeability = text(detail, "mergeability");
    if watch.awaiting_baseline.as_deref() != Some("all")
        && mergeability == "conflicting"
        && !told_conflict
    {
        changes.push(Change::Conflicting);
    }
    // "unknown" is a host still computing after a push.
    next.conflicting = if mergeability == "unknown" {
        told_conflict
    } else {
        mergeability == "conflicting"
    };

    let comments_only =
        !changes.is_empty() && changes.iter().all(|c| matches!(c, Change::Remarks(_)));
    let progress = head_moved || (!changes.is_empty() && !comments_only);
    next.wakes = if progress { 0 } else { watch.wakes } + u64::from(comments_only);
    next.head_sha = head_sha;
    // Only a read that cannot be trusted to show the checks leaves the baseline to the next one.
    next.awaiting_baseline =
        (baseline && detail["headSha"].is_null() && checks.is_empty()).then(|| "checks".into());
    Report {
        exhausted: comments_only && next.wakes >= WAKE_LIMIT,
        changes,
        next,
    }
}

fn utf16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

const TAG_NAMES: &str = "a abbr b blockquote br caption cite code dd del details div dl dt em h1 h2 h3 h4 h5 h6 hr i img ins kbd li mark ol p picture pre q s samp small source span strike strong sub summary sup table tbody td tfoot th thead tr tt ul var";

/// The length of the known HTML tag at the start of `rest`, with its name and whether it closes.
fn tag(rest: &str) -> Option<(usize, &str, bool)> {
    let closing = rest[1..].starts_with('/');
    let start = 1 + usize::from(closing);
    let end = start + rest[start..].find(|c: char| c.is_whitespace() || c == '/' || c == '>')?;
    let name = &rest[start..end];
    if !TAG_NAMES.split(' ').any(|known| known == name) {
        return None;
    }
    let mut quote = None;
    for (at, c) in rest[end..].char_indices() {
        match (quote, c) {
            (Some(open), c) if c == open => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '<') => return None,
            (None, '>') => return Some((end + at + 1, name, closing)),
            (None, _) => {}
        }
    }
    None
}

fn without_tags(prose: &str) -> String {
    // An opener glued to an identifier is a type argument (`Vec<code>`); it and its closer stay.
    let mut kept: HashMap<&str, usize> = HashMap::new();
    let mut out = String::new();
    let mut at = 0;
    while at < prose.len() {
        let rest = &prose[at..];
        if rest.starts_with('`') {
            let ticks = rest.len() - rest.trim_start_matches('`').len();
            // A code span keeps its tags; it cannot cross a blank line.
            let paragraph = rest.split("\n\n").next().unwrap_or(rest);
            let mut from = ticks;
            let mut span = ticks;
            while let Some(found) = paragraph.get(from..).and_then(|text| text.find('`')) {
                let start = from + found;
                let run =
                    paragraph[start..].len() - paragraph[start..].trim_start_matches('`').len();
                if run == ticks {
                    span = start + run;
                    break;
                }
                from = start + run;
            }
            out.push_str(&rest[..span]);
            at += span;
            continue;
        }
        if rest.starts_with('<')
            && let Some((length, name, closing)) = tag(rest)
        {
            let held = kept.get(name).copied().unwrap_or_default();
            let glued = prose[..at]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
            if closing && held > 0 {
                kept.insert(name, held - 1);
                out.push_str(&rest[..length]);
            } else if !closing && glued {
                kept.insert(name, held + 1);
                out.push_str(&rest[..length]);
            } else {
                out.push(' ');
            }
            at += length;
            continue;
        }
        let next = rest.chars().next().unwrap_or(' ');
        out.push(next);
        at += next.len_utf8();
    }
    out
}

/// Drops HTML tags from Markdown prose. Fenced and indented code pass through untouched.
fn without_markup(body: &str) -> String {
    static FENCE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^ {0,3}(`{3,}|~{3,})(.*?)\r?$").expect("valid pattern"));
    static INDENTED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(?: {4}| {0,3}\t)\s*\S").expect("valid pattern"));
    let mut parts: Vec<String> = Vec::new();
    let mut prose: Vec<&str> = Vec::new();
    let mut fence: Option<String> = None;
    let mut after_text = false;
    for line in body.split('\n') {
        let marker = FENCE.captures(line);
        let code = if let Some(open) = &fence {
            if marker.as_ref().is_some_and(|found| {
                found[1].starts_with(&open[..1])
                    && found[1].len() >= open.len()
                    && found[2].trim().is_empty()
            }) {
                fence = None;
            }
            true
        } else if let Some(found) = marker
            .as_ref()
            .filter(|found| !(found[1].starts_with('`') && found[2].contains('`')))
        {
            fence = Some(found[1].to_owned());
            true
        } else {
            !after_text && INDENTED.is_match(line)
        };
        if code {
            if !prose.is_empty() {
                parts.push(without_tags(&prose.join("\n")));
                prose.clear();
            }
            parts.push(line.to_owned());
            after_text = false;
        } else {
            prose.push(line);
            after_text = !line.trim().is_empty();
        }
    }
    if !prose.is_empty() {
        parts.push(without_tags(&prose.join("\n")));
    }
    parts.join("\n")
}

fn snippet(body: &str) -> String {
    static COMMENT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"<!--[\s\S]*?-->").expect("valid pattern"));
    let text = without_markup(&COMMENT.replace_all(body, " "))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if utf16_len(&text) <= SNIPPET_LENGTH {
        return text;
    }
    let mut cut = String::new();
    for c in text.chars() {
        if utf16_len(&cut) + c.len_utf16() > SNIPPET_LENGTH - 3 {
            break;
        }
        cut.push(c);
    }
    cut + "..."
}

fn listed(items: &[Value], line: impl Fn(&Value) -> String) -> Vec<String> {
    let mut lines: Vec<String> = items.iter().take(LISTED_ITEMS).map(line).collect();
    if items.len() > LISTED_ITEMS {
        lines.push(format!("  - and {} more", items.len() - LISTED_ITEMS));
    }
    lines
}

fn link_suffix(value: &Value) -> String {
    value["url"]
        .as_str()
        .filter(|url| !url.is_empty())
        .map(|url| format!(" {url}"))
        .unwrap_or_default()
}

fn failed_line(check: &Value) -> String {
    let how = match status(check) {
        "failure" => String::new(),
        other => format!(" ({other})"),
    };
    format!("  - {}{how}{}", text(check, "name"), link_suffix(check))
}

fn lines(change: &Change, base_branch: &str, commit: &str) -> Vec<String> {
    let with = |head: String, rest: Vec<String>| [vec![head], rest].concat();
    match change {
        Change::ChecksFailed(checks) => with(
            format!("- Checks failed{commit}:"),
            listed(checks, failed_line),
        ),
        Change::ChecksFinished { passed, failing } => with(
            format!(
                "- Every check has finished{commit}: {passed} passed, {} still failing:",
                failing.len()
            ),
            listed(failing, failed_line),
        ),
        Change::AwaitingApproval(checks) => with(
            format!("- Checks are waiting for approval or action from a maintainer{commit}:"),
            listed(checks, |check| {
                format!("  - {}{}", text(check, "name"), link_suffix(check))
            }),
        ),
        Change::ChecksPassed { count, required } => vec![format!(
            "- All {count} {}{} passed{commit}.",
            if *required { "required " } else { "" },
            if *count == 1 { "check" } else { "checks" }
        )],
        Change::Remarks(remarks) => with(
            format!(
                "- {} new {}:",
                remarks.len(),
                if remarks.len() == 1 {
                    "comment"
                } else {
                    "comments"
                }
            ),
            listed(remarks, |remark| {
                let place = remark["path"]
                    .as_str()
                    .map(|path| format!(" on {path}"))
                    .unwrap_or_default();
                let body = snippet(text(remark, "body"));
                let said = if body.is_empty() {
                    remark["reviewState"]
                        .as_str()
                        .unwrap_or("reviewed")
                        .to_owned()
                } else {
                    format!("\"{body}\"")
                };
                let who = remark["author"]["login"].as_str().unwrap_or("someone");
                format!("  - {who}{place}: {said}{}", link_suffix(remark))
            }),
        ),
        Change::NoChecks { minutes } => vec![format!(
            "- No checks have reported{commit} after {minutes} minutes. None may be configured to run on this change."
        )],
        Change::Conflicting => vec![format!("- The branch now conflicts with {base_branch}.")],
    }
}

fn summary_of(change: &Change) -> &'static str {
    match change {
        Change::ChecksFailed(_) => "checks failed",
        Change::ChecksPassed { .. } => "checks passed",
        Change::ChecksFinished { .. } => "checks finished",
        Change::AwaitingApproval(_) => "checks await approval",
        Change::Remarks(_) => "new comments",
        Change::NoChecks { .. } => "no checks reported",
        Change::Conflicting => "merge conflict",
    }
}

const CLOSING: &str = "Look into each item and act on it as your task requires. This PR stays linked and watched, so do not link, watch, or list it again. End your turn when you are done, and T3 Code wakes you on the next change. When you hand the work back to the user, call unwatch_pull_request first so the thread returns to their inbox.";
const CLOSING_PLURAL: &str = "Look into each item and act on it as your task requires. Each PR T3 Code still watches stays linked and watched, so do not link, watch, or list them again. End your turn when you are done, and T3 Code wakes you on the next change. When you hand the work back to the user, call unwatch_pull_request for each first so the thread returns to their inbox.";

#[derive(Clone)]
pub(super) struct Wake {
    pub text: String,
    pub outcome: &'static str,
    pub summary: String,
}

impl Wake {
    pub(super) fn notification(&self, source: Value) -> Value {
        json!({"source":source,"outcome":self.outcome,"summary":self.summary})
    }
}

/// One wake for news on several pull requests, with the closing instructions said once.
pub(super) fn combine(wakes: &[Wake]) -> Wake {
    if let [only] = wakes {
        return only.clone();
    }
    let closing = format!("\n\n{CLOSING}");
    let watching = wakes.iter().any(|wake| wake.text.ends_with(&closing));
    let mut text: Vec<&str> = wakes
        .iter()
        .map(|wake| wake.text.strip_suffix(&closing).unwrap_or(&wake.text))
        .collect();
    if watching {
        text.push(CLOSING_PLURAL);
    }
    let outcome = if wakes.iter().any(|wake| wake.outcome == "failed") {
        "failed"
    } else if wakes.iter().all(|wake| wake.outcome == "completed") {
        "completed"
    } else {
        "updated"
    };
    Wake {
        text: text.join("\n\n"),
        outcome,
        summary: wakes
            .iter()
            .map(|wake| wake.summary.as_str())
            .collect::<Vec<_>>()
            .join("; "),
    }
}

/// The last wake of a watch on a merged or closed pull request.
pub(super) fn end_message(number: u64, url: &str, detail: &Value) -> Wake {
    let merged = detail["state"] == "merged";
    let how = if merged {
        let by = detail["mergedBy"]["login"]
            .as_str()
            .map(|login| format!(" by {login}"))
            .unwrap_or_default();
        let commit = detail["mergeCommitSha"]
            .as_str()
            .map(|sha| format!(" as {}", sha.get(..7).unwrap_or(sha)))
            .unwrap_or_default();
        let base = detail["baseBranch"].as_str().unwrap_or("its base branch");
        format!("was merged into {base}{by}{commit}")
    } else {
        "was closed without merging".into()
    };
    let again = if merged {
        ""
    } else {
        " If it is reopened, call watch_pull_request to watch it again."
    };
    Wake {
        text: format!(
            "Pull request #{number} ({url}) {how}, so T3 Code stopped watching it.{again}"
        ),
        outcome: if merged { "completed" } else { "updated" },
        summary: format!(
            "#{number}: {}, stopped watching",
            if merged { "merged" } else { "closed" }
        ),
    }
}

pub(super) fn message(number: u64, url: &str, base_branch: &str, report: &Report) -> Wake {
    let commit = report
        .next
        .head_sha
        .as_deref()
        .map(|sha| format!(" on {}", sha.get(..7).unwrap_or(sha)))
        .unwrap_or_default();
    let mut body = vec![format!(
        "Update on pull request #{number} ({url}), which T3 Code is watching for you:"
    )];
    body.extend(
        report
            .changes
            .iter()
            .flat_map(|change| lines(change, base_branch, &commit)),
    );
    body.push(String::new());
    body.push(if report.exhausted {
        format!("T3 Code stopped watching after {WAKE_LIMIT} comment-only updates in a row. Call watch_pull_request to watch it again.")
    } else {
        CLOSING.into()
    });
    let outcome = if report.changes.iter().any(|change| {
        matches!(
            change,
            Change::ChecksFailed(_) | Change::ChecksFinished { .. } | Change::Conflicting
        )
    }) {
        "failed"
    } else if report
        .changes
        .iter()
        .all(|change| matches!(change, Change::ChecksPassed { .. }))
    {
        "completed"
    } else {
        "updated"
    };
    let mut summary: Vec<&str> = report.changes.iter().map(summary_of).collect();
    if report.exhausted {
        summary.push("stopped watching");
    }
    Wake {
        text: body.join("\n"),
        outcome,
        summary: format!("#{number}: {}", summary.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AT: &str = "2026-01-01T00:00:00.000Z";

    fn check(name: &str, status: &str) -> Value {
        json!({"name":name,"status":status,"url":null,"required":false})
    }

    fn detail(head: &str, checks: &[Value]) -> Value {
        json!({"headSha":head,"checks":checks,"mergeability":"mergeable","viewer":"me",
            "capabilities":{"checksAlwaysReport":true}})
    }

    fn started() -> Watch {
        Watch {
            started_at: AT.into(),
            remarks_through: AT.into(),
            awaiting_baseline: Some("all".into()),
            ..Watch::default()
        }
    }

    fn kinds(report: &Report) -> Vec<&'static str> {
        report.changes.iter().map(summary_of).collect()
    }

    #[test]
    fn the_first_read_records_and_later_news_wakes() {
        let now = millis(AT);
        let first = evaluate(
            &started(),
            &detail("a", &[check("ci", "failure")]),
            Some(&[]),
            now,
        );
        assert!(first.changes.is_empty());
        let pushed = evaluate(
            &first.next,
            &detail("b", &[check("ci", "pending")]),
            Some(&[]),
            now,
        );
        assert!(pushed.changes.is_empty());
        assert_eq!(pushed.next.checks_pending, Some(true));
        let red = evaluate(
            &pushed.next,
            &detail("b", &[check("ci", "failure")]),
            Some(&[]),
            now,
        );
        assert_eq!(kinds(&red), ["checks failed"]);
        let same = evaluate(
            &red.next,
            &detail("b", &[check("ci", "failure")]),
            Some(&[]),
            now,
        );
        assert!(same.changes.is_empty());
        let green = evaluate(
            &same.next,
            &detail("b", &[check("ci", "success")]),
            Some(&[]),
            now,
        );
        assert_eq!(kinds(&green), ["checks passed"]);
    }

    #[test]
    fn comment_only_wakes_run_out_and_own_comments_do_not_wake() {
        let remark = |id: &str, who: &str, second: u64| {
            json!({"id":id,"author":{"login":who},"body":"<b>Please</b> fix `<p>`","url":null,
                "createdAt":format!("2026-01-01T00:00:{second:02}.000Z")})
        };
        let now = millis(AT);
        let detail = detail("a", &[check("ci", "success")]);
        let mut watch = evaluate(&started(), &detail, Some(&[]), now).next;
        assert!(
            evaluate(&watch, &detail, Some(&[remark("own", "Me", 1)]), now)
                .changes
                .is_empty()
        );
        for round in 1..=WAKE_LIMIT {
            let report = evaluate(
                &watch,
                &detail,
                Some(&[remark(&round.to_string(), "bot", round)]),
                now,
            );
            assert_eq!(kinds(&report), ["new comments"]);
            assert_eq!(report.exhausted, round == WAKE_LIMIT);
            let wake = message(7, "u", "main", &report);
            assert!(
                wake.text.contains("bot: \"Please fix `<p>`\""),
                "{}",
                wake.text
            );
            watch = report.next;
        }
    }

    #[test]
    fn a_head_without_checks_is_reported_after_the_wait() {
        let now = millis(AT);
        let first = evaluate(&started(), &detail("a", &[]), Some(&[]), now);
        assert_eq!(first.next.checks_pending, Some(true));
        let late = evaluate(
            &first.next,
            &detail("a", &[]),
            Some(&[]),
            now + NO_CHECKS_MS,
        );
        assert_eq!(kinds(&late), ["no checks reported"]);
        assert_eq!(late.next.checks_awaited_since, None);
        assert_eq!(late.next.checks_pending, Some(false));
    }
}
