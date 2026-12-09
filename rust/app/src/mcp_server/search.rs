use super::*;
use rusqlite::OptionalExtension;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
use unicode_segmentation::UnicodeSegmentation;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Input {
    query: String,
    project_id: Option<String>,
    limit: Option<usize>,
}

struct Subject {
    id: String,
    project: String,
    title: String,
    project_title: String,
    payload: Value,
}

fn fold(value: &str) -> String {
    value
        .nfc()
        .flat_map(|character| {
            let mut bytes = [0; 4];
            let mut decomposed = character
                .encode_utf8(&mut bytes)
                .nfkd()
                .filter(|c| !is_combining_mark(*c));
            let folded = match (decomposed.next(), decomposed.next()) {
                (Some(c), None) if character.len_utf16() == c.len_utf16() => c,
                _ => character,
            };
            folded.to_lowercase().map(|c| match c {
                '‘' | '’' => '\'',
                'ς' => 'σ',
                'ł' => 'l',
                'ø' => 'o',
                'đ' | 'ð' => 'd',
                'ħ' => 'h',
                'ı' => 'i',
                _ => c,
            })
        })
        .collect()
}

fn matching_text(query: &[&str], field: &str) -> bool {
    let text = fold(field);
    query.iter().all(|word| {
        if word.chars().count() < 3 {
            text.unicode_words()
                .any(|candidate| candidate.starts_with(word))
        } else {
            text.contains(word)
        }
    })
}

fn typo_match(query: &str, field: &str) -> bool {
    let query: Vec<_> = query.chars().collect();
    let len = query.len();
    if len < 3 || !query.iter().any(|c| c.is_alphabetic()) {
        return false;
    }
    fold(field)
        .split(|c: char| !c.is_alphanumeric())
        .any(|word| {
            let prefix = word.chars().take(len + 1).collect::<Vec<_>>();
            let keeps_initial = prefix.first() == query.first();
            let swaps_initial = len > 3 && prefix.starts_with(&[query[1], query[0]]);
            if !keeps_initial && !swaps_initial {
                return false;
            }
            if prefix.len() >= len {
                let mismatches = query
                    .iter()
                    .zip(&prefix)
                    .enumerate()
                    .filter_map(|(index, (a, b))| (a != b).then_some(index))
                    .collect::<Vec<_>>();
                match mismatches.as_slice() {
                    [_] if len > 4 => return true,
                    [a, b]
                        if *b == *a + 1 && query[*a] == prefix[*b] && query[*b] == prefix[*a] =>
                    {
                        return true;
                    }
                    _ => {}
                }
            }
            let deletion = |short: &[char], long: &[char]| {
                let first = short.iter().zip(long).take_while(|(a, b)| a == b).count();
                short[first..] == long[first + 1..]
            };
            prefix.len() == len + 1 && deletion(&query, &prefix)
                || len > 4 && prefix.len() >= len - 1 && deletion(&prefix[..len - 1], &query)
        })
}

fn result(subject: &Subject, environment: &str, source: &str) -> Value {
    let link = threads::hosted_link(environment, &subject.id);
    json!({"threadId":subject.id,"projectId":subject.project,"title":subject.title,
        "source":source,"link":link})
}

pub(super) fn call(dir: &Path, principal: &McpPrincipal, args: &Value) -> Result<Value> {
    let input = Input::deserialize(args)?;
    let query = input.query.trim();
    let limit = input.limit.unwrap_or(50);
    if !(2..=200).contains(&query.encode_utf16().count())
        || !(1..=50).contains(&limit)
        || input
            .project_id
            .as_deref()
            .is_some_and(|id| id.trim().is_empty())
    {
        return Err("Invalid thread search input.".into());
    }
    let db =
        Connection::open_with_flags(dir.join("statev2.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::from_secs(5))?;
    let tx = db.unchecked_transaction()?;
    let caller = queue::caller(&tx, principal)?;
    let caller_project: Option<String> = if let Some(id) = &caller {
        tx.query_row("SELECT project_id FROM orchestration_v2_projection_threads WHERE thread_id=? AND deleted_at IS NULL",
            [id], |row| row.get(0)).optional()?
    } else {
        None
    };
    let project = input.project_id.as_deref().or(caller_project.as_deref());
    let environment = fs::read_to_string(dir.join("environment-id"))?;
    let environment = environment.trim();
    let folded = fold(query);
    let quotes = ['"', '“', '”'];
    let exact =
        folded.chars().count() > 2 && folded.starts_with(quotes) && folded.ends_with(quotes);
    let words = folded
        .trim_matches(quotes)
        .split_whitespace()
        .collect::<Vec<_>>();
    let phrase = words.join(" ");
    let mut select = tx.prepare(
        "SELECT t.thread_id,t.project_id,t.title,p.title,t.payload_json
         FROM orchestration_v2_projection_threads t
         JOIN projection_projects p ON p.project_id=t.project_id
         WHERE t.deleted_at IS NULL AND t.archived_at IS NULL AND p.deleted_at IS NULL
           AND (?1 IS NULL OR t.project_id=?1)
           AND json_extract(t.payload_json,'$.lineage.relationshipToParent') IS NOT 'subagent'
           AND json_extract(t.payload_json,'$.lineage.sideChat') IS NOT 1
         ORDER BY COALESCE(
           (SELECT max(created_at) FROM orchestration_v2_projection_messages m
            WHERE m.thread_id=t.thread_id AND m.role='user'),t.created_at) DESC,t.thread_id",
    )?;
    let mut rows = select.query([project])?;
    let mut subjects = HashMap::new();
    let mut titles = Vec::new();
    let mut typos = Vec::new();
    while let Some(row) = rows.next()? {
        let subject = Subject {
            id: row.get(0)?,
            project: row.get(1)?,
            title: row.get(2)?,
            project_title: row.get(3)?,
            payload: serde_json::from_str(&row.get::<_, String>(4)?)?,
        };
        let mut fields = vec![
            subject.title.as_str(),
            subject.payload["branch"].as_str().unwrap_or(""),
            subject.project_title.as_str(),
        ];
        let pulls = ["linkedPullRequest", "branchPullRequest"]
            .into_iter()
            .map(|key| &subject.payload[key])
            .chain(
                subject.payload["pullRequests"]
                    .as_array()
                    .into_iter()
                    .flatten(),
            );
        let metadata = pulls
            .flat_map(|pr| {
                [
                    pr["title"].as_str().unwrap_or("").to_owned(),
                    pr["number"]
                        .as_u64()
                        .map(|number| format!("#{number}"))
                        .unwrap_or_default(),
                ]
            })
            .collect::<Vec<_>>();
        fields.extend(metadata.iter().map(String::as_str));
        // shortcut: basic word and single-token typo ranking, until the shared Node palette scoring is ported.
        let score = (!phrase.is_empty())
            .then(|| {
                fields
                    .iter()
                    .enumerate()
                    .filter_map(|(index, field)| {
                        let field_text = fold(field);
                        if field_text == phrase {
                            Some((0, index))
                        } else if field_text.starts_with(&phrase) {
                            Some((1, index))
                        } else if field_text.contains(&phrase)
                            || (!exact && matching_text(&words, field))
                        {
                            Some((2, index))
                        } else {
                            None
                        }
                    })
                    .min()
            })
            .flatten();
        if let Some(score) = score {
            titles.push((score, subject.id.clone()));
        } else if !exact
            && words.len() == 1
            && let Some(index) = fields.iter().position(|field| typo_match(words[0], field))
        {
            typos.push(((3, index), subject.id.clone()));
        }
        subjects.insert(subject.id.clone(), subject);
    }
    if titles.is_empty() {
        titles = typos;
    }
    titles.sort_by_key(|(score, _)| *score);
    let shown = titles
        .iter()
        .map(|(_, id)| id.as_str())
        .collect::<HashSet<_>>();
    let snippets = message_matches(
        &tx,
        &words,
        exact,
        &subjects,
        &shown,
        limit / 5,
        environment,
    )?;
    let matches = titles
        .iter()
        .take(limit - snippets.len())
        .map(|(_, id)| result(&subjects[id], environment, "title"))
        .chain(snippets)
        .collect::<Vec<_>>();
    Ok(json!({"currentThreadId": caller, "matches": matches}))
}

fn message_matches(
    db: &Connection,
    words: &[&str],
    exact: bool,
    subjects: &HashMap<String, Subject>,
    shown: &HashSet<&str>,
    limit: usize,
    environment: &str,
) -> Result<Vec<Value>> {
    let terms = words
        .iter()
        .filter(|word| word.chars().count() >= 3)
        .map(|word| format!("\"{}\"", word.replace('"', "\"\"")))
        .collect::<Vec<_>>();
    if terms.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    let condition = crate::migrations::message_search_condition("m");
    let index = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='orchestration_v2_message_search')",
        [],
        |row| row.get::<_, bool>(0),
    )?;
    let (from, filter) = if index {
        (
            "orchestration_v2_message_search f JOIN orchestration_v2_projection_messages m ON m.rowid=f.rowid",
            "orchestration_v2_message_search MATCH ?1",
        )
    } else {
        (
            "orchestration_v2_projection_messages m",
            "?1 IS NOT NULL AND m.rowid > (SELECT COALESCE(max(rowid),0)-20000 FROM orchestration_v2_projection_messages)",
        )
    };
    let omitted = serde_json::to_string(shown)?;
    let eligible = serde_json::to_string(&subjects.keys().collect::<Vec<_>>())?;
    let mut select = db.prepare(&format!(
        "SELECT m.thread_id,m.role,m.created_at,COALESCE(m.search_text,json_extract(m.payload_json,'$.text'))
         FROM {from}
         WHERE {filter} AND {condition}
           AND m.thread_id IN (SELECT value FROM json_each(?2))
           AND m.thread_id NOT IN (SELECT value FROM json_each(?3))
           AND m.message_id NOT LIKE 'async-answer:%'
           AND NOT EXISTS (
             SELECT 1 FROM orchestration_v2_projection_runs r WHERE r.run_id=m.run_id
             AND (r.status='rolled_back' OR (r.status='cancelled' AND NOT EXISTS (
                 SELECT 1 FROM orchestration_v2_projection_turn_items item
                 WHERE item.thread_id=m.thread_id AND item.run_id=r.run_id
                   AND item.type IN ('user_message','assistant_message')
                   AND json_extract(item.payload_json,'$.messageId')=m.message_id
                   AND (json_extract(item.payload_json,'$.inputIntent') IS NOT 'queued_turn'
                     OR json_extract(r.payload_json,'$.startedAt') IS NOT NULL)
             )))
           )
         ORDER BY m.rowid DESC LIMIT 2000"
    ))?;
    let mut rows = select.query(params![terms.join(" "), eligible, omitted])?;
    let mut matches = Vec::new();
    let mut seen = HashSet::new();
    let phrase = words.join(" ");
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        if seen.contains(&id) {
            continue;
        }
        let text: String = row.get(3)?;
        let safe = threads::WEBHOOK.replace_all(&text, "${1}[withheld]");
        if !(if exact {
            fold(&safe).contains(&phrase)
        } else {
            matching_text(words, &safe)
        }) {
            continue;
        }
        let role: String = row.get(1)?;
        let mut item = result(&subjects[&id], environment, &role);
        item["messageCreatedAt"] = row.get::<_, String>(2)?.into();
        item["snippet"] = snippet(&safe, words[0]).into();
        seen.insert(id);
        matches.push(item);
        if matches.len() == limit {
            break;
        }
    }
    Ok(matches)
}

fn snippet(text: &str, word: &str) -> String {
    let shown = text.replace("**", "").replace('`', "");
    let shown = shown.split_whitespace().collect::<Vec<_>>().join(" ");
    let clusters = shown.graphemes(true).collect::<Vec<_>>();
    let offset = fold(&shown).find(word).unwrap_or_default();
    let start = clusters
        .iter()
        .scan(0, |count, value| {
            *count += fold(value).len();
            Some(*count)
        })
        .take_while(|&end| end <= offset)
        .count()
        .saturating_sub(24);
    let mut output = if start > 0 {
        "…".to_owned()
    } else {
        String::new()
    };
    let mut used = 0;
    for cluster in &clusters[start..] {
        used += cluster.encode_utf16().count();
        if used > 238 {
            output.push('…');
            break;
        }
        output.push_str(cluster);
    }
    output
}
