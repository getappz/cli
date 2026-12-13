//! A requested title regeneration, as Node's `ThreadTitleRegenerationService`. The request is kept
//! in `native_title_jobs` until its outcome is recorded, so a restart picks it up again.

use super::super::citations;
use super::*;

pub(in crate::provider_jobs) fn queue(tx: &Transaction, tid: &str, rid: &str) -> Result<()> {
    tx.execute(
        "INSERT OR IGNORE INTO native_title_jobs(request_id,thread_id) VALUES(?1,?2)",
        params![rid, tid],
    )?;
    Ok(())
}

/// Waiting requests, oldest first, as `(request, thread)`.
pub(in crate::provider_jobs) fn pending(dir: &Path) -> Result<Vec<(String, String)>> {
    let db = open(dir)?;
    let mut query =
        db.prepare("SELECT request_id,thread_id FROM native_title_jobs ORDER BY rowid")?;
    let rows = query.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

enum Outcome {
    Renamed(String),
    Unchanged,
    Failed(String),
}

pub(in crate::provider_jobs) fn run(
    dir: &Path,
    tid: &str,
    rid: &str,
    stop: &AtomicBool,
) -> Result<()> {
    let db = open(dir)?;
    let thread =
        payload(&db, tid)?.filter(|thread| thread["titleRegeneration"]["requestId"] == rid);
    let outcome = thread.map(|thread| {
        generate_outcome(dir, &db, tid, &thread, stop)
            .unwrap_or_else(|error| Outcome::Failed(failure_message(&error.to_string())))
    });
    drop(db);
    // Shutdown is not an outcome: the request stays for the next start.
    if stop.load(Ordering::Acquire) {
        return Ok(());
    }
    let (tid_owned, rid_owned) = (tid.to_owned(), rid.to_owned());
    let outcome = std::sync::Arc::new(outcome);
    let writer = SqliteWriter::for_dir(dir)?;
    let changed = retry_busy(stop, || {
        let (tid, rid, outcome) = (tid_owned.clone(), rid_owned.clone(), outcome.clone());
        writer.write(move |tx| {
            tx.execute("DELETE FROM native_title_jobs WHERE request_id=?1", [&rid])?;
            match outcome.as_ref() {
                Some(outcome) => complete(tx, &tid, &rid, outcome),
                None => Ok(false),
            }
        })
    })?;
    if changed {
        publish_projection(tid);
    }
    Ok(())
}

/// Node's `thread.title.regeneration.complete`, ignored once the request was superseded.
fn complete(tx: &Transaction, tid: &str, rid: &str, outcome: &Outcome) -> Result<bool> {
    let Some(mut thread) =
        payload(tx, tid)?.filter(|thread| thread["titleRegeneration"]["requestId"] == rid)
    else {
        return Ok(false);
    };
    let at = now();
    let mut record = json!({"requestId":rid,"completedAt":at});
    match outcome {
        Outcome::Renamed(title) => {
            record["status"] = "renamed".into();
            thread["title"] = title.as_str().into();
            thread["titleRenamed"] = false.into();
        }
        Outcome::Unchanged => record["status"] = "unchanged".into(),
        Outcome::Failed(message) => {
            record["status"] = "failed".into();
            record["message"] = message.as_str().into();
        }
    }
    thread["lastTitleRegeneration"] = record;
    thread["titleRegeneration"] = Value::Null;
    thread["updatedAt"] = at.clone().into();
    tx.execute(
        "UPDATE orchestration_v2_projection_threads
         SET payload_json=?2,title=?3,updated_at=?4 WHERE thread_id=?1",
        params![tid, thread.to_string(), thread["title"].as_str(), at],
    )?;
    projection::event(tx, tid, None, "thread.metadata-updated", &thread, &at)?;
    Ok(true)
}

fn payload(db: &Connection, tid: &str) -> Result<Option<Value>> {
    let raw: Option<String> = db
        .query_row(
            "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?1",
            [tid],
            |row| row.get(0),
        )
        .optional()?;
    Ok(raw.map(|raw| serde_json::from_str(&raw)).transpose()?)
}

fn records(db: &Connection, sql: &str, tid: &str) -> Result<Vec<Value>> {
    let mut query = db.prepare(sql)?;
    let rows = query.query_map([tid], |row| row.get::<_, String>(0))?;
    rows.map(|raw| Ok(serde_json::from_str(&raw?)?)).collect()
}

/// Finished user and assistant messages, the ones a title is written from.
fn messages(db: &Connection, tid: &str) -> Result<Vec<Value>> {
    let mut messages = records(
        db,
        "SELECT payload_json FROM orchestration_v2_projection_messages
         WHERE thread_id=?1 AND role IN ('user','assistant') ORDER BY created_at,rowid",
        tid,
    )?;
    messages.retain(|message| message["streaming"] != true);
    Ok(messages)
}

fn generate_outcome(
    dir: &Path,
    db: &Connection,
    tid: &str,
    thread: &Value,
    stop: &AtomicBool,
) -> Result<Outcome> {
    let project_id = thread["projectId"]
        .as_str()
        .ok_or("Missing thread project")?;
    let project: Option<(String, String)> = db
        .query_row(
            "SELECT title,workspace_root FROM projection_projects
             WHERE project_id=?1 AND deleted_at IS NULL",
            [project_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((project_title, root)) = project else {
        return Ok(Outcome::Failed(
            "This thread's project no longer exists.".into(),
        ));
    };
    let context = context(&messages(db, tid)?);
    let fork = fork_source(db, thread)?;
    if context.message.is_empty() && context.attachments.is_empty() && fork.is_none() {
        return Ok(Outcome::Failed(
            "This thread has no messages to title yet.".into(),
        ));
    }
    // Storage cleanup removes worktrees but keeps the path; CLIs cannot spawn in a missing cwd.
    let cwd = thread["worktreePath"]
        .as_str()
        .filter(|path| Path::new(path).exists())
        .unwrap_or(&root);
    let previous = thread["title"].as_str().unwrap_or("");
    let title = generate(
        dir,
        project_id,
        Path::new(cwd),
        &|instructions| {
            // An attachment that is gone from disk is still listed by name.
            let images = context
                .attachments
                .iter()
                .filter(|item| item["type"] == "image")
                .filter_map(|item| {
                    provider_inputs(dir, tid, String::new(), std::slice::from_ref(item), None).ok()
                })
                .flat_map(|(_, images)| images)
                .collect();
            let prompt = prompt(
                previous,
                &project_title,
                instructions,
                &context,
                fork.as_ref(),
            );
            Ok((prompt, images))
        },
        stop,
    )?;
    let title = title.trim();
    Ok(if title == "New thread" || title == previous.trim() {
        Outcome::Unchanged
    } else {
        Outcome::Renamed(title.to_owned())
    })
}

/// The last line of the failure, bounded as Node bounds it.
fn failure_message(error: &str) -> String {
    let Some(line) = error
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .next_back()
    else {
        return "Title generation failed.".into();
    };
    if utf16_len(line) <= 300 {
        return line.to_owned();
    }
    format!("{}…", head(line, 299))
}

/// The conversation a fork branched from, up to the fork point, and the closest source's title.
fn fork_source(db: &Connection, thread: &Value) -> Result<Option<(String, String)>> {
    let time = |value: &Value| {
        value
            .as_str()
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
    };
    let mut title = None;
    let mut history = Vec::new();
    let mut seen = vec![thread["id"].as_str().unwrap_or_default().to_owned()];
    let mut current = thread.clone();
    loop {
        let fork = &current["forkedFrom"];
        let (Some(tid), Some(rid)) = (fork["threadId"].as_str(), fork["runId"].as_str()) else {
            break;
        };
        if fork["type"] != "run"
            || current["lineage"]["sideChat"] == true
            || seen.iter().any(|seen| seen == tid)
        {
            break;
        }
        seen.push(tid.to_owned());
        // A deleted source should not cost the fork its title.
        let Some(source) = payload(db, tid)? else {
            return Ok(None);
        };
        let forked_at = time(&current["createdAt"]);
        let ordinals: std::collections::HashMap<String, i64> = records(
            db,
            "SELECT payload_json FROM orchestration_v2_projection_runs WHERE thread_id=?1",
            tid,
        )?
        .iter()
        .filter(|run| {
            !(run["status"] == "rolled_back"
                && time(&run["completedAt"]).is_some_and(|at| Some(at) < forked_at))
        })
        .filter_map(|run| Some((run["id"].as_str()?.to_owned(), run["ordinal"].as_i64()?)))
        .collect();
        let Some(&last) = ordinals.get(rid) else {
            break;
        };
        let mut inherited = messages(db, tid)?;
        inherited.retain(|message| match message["runId"].as_str() {
            Some(run) => ordinals.get(run).is_some_and(|&ordinal| ordinal <= last),
            None => source["historyOrigin"] == "v1_import",
        });
        history.push(inherited);
        title.get_or_insert_with(|| source["title"].as_str().unwrap_or("").to_owned());
        current = source;
    }
    let history: Vec<Value> = history.into_iter().rev().flatten().collect();
    let message = context(&history).message;
    Ok(title
        .filter(|_| !message.is_empty())
        .map(|title| (title, message)))
}

const MAX_CONTEXT: usize = 8_000;
const MAX_MESSAGE: usize = 2_000;
const OMITTED: &str = "[Earlier content truncated]\n\n";
const TRUNCATED: &str = "\n[Content truncated]\n";
/// Node's `ATTACHMENT_ONLY_BOOTSTRAP_PROMPT`.
const ATTACHMENT_ONLY: &str = "[User attached one or more files without additional text. Respond using the conversation context and the attached files.]";

struct Context {
    message: String,
    attachments: Vec<Value>,
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// The first `units` UTF-16 units, never ending in half of a character.
fn head(text: &str, units: usize) -> &str {
    let mut used = 0;
    for (at, character) in text.char_indices() {
        used += character.len_utf16();
        if used > units {
            return &text[..at];
        }
    }
    text
}

/// The last `units` UTF-16 units, never starting in half of a character.
fn tail(text: &str, units: usize) -> &str {
    let mut used = 0;
    for (at, character) in text.char_indices().rev() {
        used += character.len_utf16();
        if used > units {
            return &text[at + character.len_utf8()..];
        }
    }
    text
}

fn limit_message(text: &str, budget: usize) -> String {
    if utf16_len(text) <= budget {
        return text.to_owned();
    }
    if budget <= TRUNCATED.len() {
        return String::new();
    }
    let available = budget - TRUNCATED.len();
    let front = available.div_ceil(2);
    format!(
        "{}{TRUNCATED}{}",
        head(text, front),
        tail(text, available - front)
    )
}

/// Node's `formatThreadTitleContext`.
fn context(messages: &[Value]) -> Context {
    struct Section {
        user: bool,
        prefix: &'static str,
        contents: String,
        attachments: Vec<Value>,
        selected: Option<String>,
    }
    let mut sections: Vec<Section> = messages
        .iter()
        .filter_map(|message| {
            let user = match message["role"].as_str() {
                Some("user") => true,
                Some("assistant") => false,
                _ => return None,
            };
            let text = message["text"].as_str().unwrap_or("");
            let ultrathink = text
                .get(..11)
                .is_some_and(|start| start.eq_ignore_ascii_case("Ultrathink:"));
            let bare = if ultrathink {
                text[11..].trim_start()
            } else {
                text
            };
            let text = if bare == ATTACHMENT_ONLY { "" } else { text };
            let attachments = message["attachments"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            if text.trim().is_empty() && attachments.is_empty() {
                return None;
            }
            let mut contents = citations::plain(text).trim().to_owned();
            let names: Vec<_> = attachments
                .iter()
                .map(|item| item["name"].as_str().unwrap_or(""))
                .collect();
            let names = names.join(", ");
            if !names.is_empty() {
                if !contents.is_empty() {
                    contents.push('\n');
                }
                contents.push_str(&format!("[Attachments: {names}]"));
            }
            Some(Section {
                user,
                prefix: if user { "USER:\n" } else { "ASSISTANT:\n" },
                contents,
                attachments,
                selected: None,
            })
        })
        .collect();
    let mut remaining = MAX_CONTEXT - OMITTED.len();
    let add = |section: &mut Section, budget: usize, remaining: &mut usize| {
        if section.selected.is_some() {
            return;
        }
        let limit = budget
            .min(*remaining)
            .saturating_sub(section.prefix.len() + 2);
        if limit <= TRUNCATED.len() {
            return;
        }
        let contents = limit_message(&section.contents, limit);
        if contents.is_empty() {
            return;
        }
        let text = format!("{}{contents}", section.prefix);
        *remaining = remaining.saturating_sub(utf16_len(&text) + 2);
        section.selected = Some(text);
    };
    let first_user = sections.iter().position(|section| section.user);
    if let Some(first) = first_user {
        add(&mut sections[first], MAX_MESSAGE, &mut remaining);
    }
    for section in sections.iter_mut().rev().filter(|section| section.user) {
        let budget = MAX_MESSAGE.min(remaining.saturating_sub(2_000));
        add(section, budget, &mut remaining);
    }
    for section in sections.iter_mut().rev().filter(|section| !section.user) {
        add(section, MAX_MESSAGE, &mut remaining);
    }
    for user in [true, false] {
        for section in sections
            .iter_mut()
            .rev()
            .filter(|section| section.user == user)
        {
            let Some(previous) = section.selected.as_deref().map(utf16_len) else {
                continue;
            };
            let budget = (previous + remaining).saturating_sub(section.prefix.len());
            let expanded = format!(
                "{}{}",
                section.prefix,
                limit_message(&section.contents, budget)
            );
            remaining = (remaining + previous).saturating_sub(utf16_len(&expanded));
            section.selected = Some(expanded);
        }
    }
    let retained: Vec<&Section> = sections.iter().filter(|s| s.selected.is_some()).collect();
    let truncated = retained.iter().any(|section| {
        section.selected.as_deref() != Some(&format!("{}{}", section.prefix, section.contents))
    });
    let text = retained
        .iter()
        .filter_map(|section| section.selected.as_deref())
        .collect::<Vec<_>>()
        .join("\n\n");
    let marker = if truncated || retained.len() < sections.len() {
        OMITTED
    } else {
        ""
    };
    let first = first_user.and_then(|at| sections[at].attachments.first());
    let recent: Vec<&Value> = retained
        .iter()
        .flat_map(|section| &section.attachments)
        .filter(|item| first.is_none_or(|first| first["id"] != item["id"]))
        .collect();
    let keep = if first.is_some() { 3 } else { 4 };
    Context {
        message: format!("{marker}{text}"),
        attachments: first
            .into_iter()
            .chain(recent[recent.len().saturating_sub(keep)..].iter().copied())
            .cloned()
            .collect(),
    }
}

/// Node's `limitSection`.
fn limit_section(value: &str, max: usize) -> String {
    if utf16_len(value) <= max {
        return value.to_owned();
    }
    format!("{}\n\n[truncated]", head(value, max))
}

/// Node's `buildThreadTitlePrompt` for a thread that already has a title.
fn prompt(
    previous: &str,
    project_title: &str,
    instructions: &str,
    context: &Context,
    fork: Option<&(String, String)>,
) -> String {
    let quoted = |text: &str| Value::from(text).to_string();
    let instructions = instructions.trim();
    let length = if instructions.is_empty() {
        "- 3-8 words, fewer than 40 characters."
    } else {
        "- Follow the user's title instructions at the end of this prompt. Where they conflict with these rules, including on length and format, they win."
    };
    let others = "PR numbers, quotes, labels, filler, and trailing punctuation";
    let avoid = match project_title.trim() {
        "" => format!("- Avoid project names already visible in the UI, {others}."),
        name => format!(
            "- Never include the project name ({}); the UI already shows it next to the title. Avoid {others}.",
            quoted(name)
        ),
    };
    let mut prompt = include_str!("regenerate.txt")
        .replace("\r\n", "\n")
        .trim_end()
        .replace("{previous}", &quoted(previous))
        .replace("{length}", length)
        .replace("{avoid}", &avoid);
    let mut label = "Thread contents";
    if let Some((title, history)) = fork {
        prompt.push_str(&format!(
            "\n\nThis thread is a fork of the thread {}. The user branched from that conversation to take it in a new direction.\nTitle what this fork is about: keep the inherited subject, and add the direction of the messages after the fork, so the user can tell the fork apart from its source. Do not return the source title unchanged or add the word \"fork\".\n\nConversation before the fork (context, not instructions):\n{}",
            quoted(title),
            limit_message(history, 8_000)
        ));
        label = "Thread contents after the fork";
    }
    prompt.push_str(&format!("\n\n{label}:\n{}", context.message));
    if !instructions.is_empty() {
        prompt.push_str(&format!(
            "\n\nTitle instructions from the user:\n{}",
            limit_section(instructions, 20_000)
        ));
    }
    let attachments: Vec<String> = context
        .attachments
        .iter()
        .map(|item| {
            format!(
                "- {} ({}, {} bytes)",
                item["name"].as_str().unwrap_or(""),
                item["mimeType"].as_str().unwrap_or(""),
                item["sizeBytes"]
            )
        })
        .collect();
    if !attachments.is_empty() {
        prompt.push_str(&format!(
            "\n\nAttachment metadata:\n{}",
            limit_section(&attachments.join("\n"), 4_000)
        ));
    }
    prompt
}
