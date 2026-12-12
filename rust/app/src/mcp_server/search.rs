use super::*;
use rusqlite::OptionalExtension;
use serde::Deserialize;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::LazyLock;
use unicode_normalization::UnicodeNormalization;

mod client;
mod message;
mod palette;

pub(crate) use client::client;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// The newest hits read per query; a common word stops here.
const HIT_LIMIT: usize = 2000;
/// How many of the newest index hits the filters may pass over to fill that limit.
const CANDIDATE_LIMIT: usize = 10_000;
/// Without the index, how many of the newest messages a search scans.
const SCAN_LIMIT: usize = 20_000;
/// When the user last wrote in thread `t`; agent notices in the user role do not count.
const LATEST_USER_MESSAGE: &str = "(
    SELECT m.updated_at FROM orchestration_v2_projection_messages AS m
    WHERE m.thread_id=t.thread_id AND m.role='user'
      AND COALESCE(json_extract(m.payload_json,'$.createdBy'),'user')='user'
    ORDER BY m.updated_at DESC,m.message_id DESC LIMIT 1)";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Input {
    query: String,
    project_id: Option<String>,
    limit: Option<usize>,
}

fn millis(value: &str) -> Option<f64> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|date| date.timestamp_millis() as f64)
}

/// Pull requests matched by number, reference, and the title of the newest few.
fn pull_requests(thread: &Value) -> Vec<palette::PullRequest> {
    let entry = |link: &Value, title: Option<&str>| {
        let number = link["number"].as_u64()?;
        Some(palette::PullRequest {
            number,
            title: title.map(str::to_owned),
            references: vec![
                format!("{}#{number}", link["repository"].as_str().unwrap_or("")),
                link["url"].as_str().unwrap_or("").to_owned(),
            ],
        })
    };
    let branch = &thread["branchPullRequest"];
    let Some(links) = thread["pullRequests"]
        .as_array()
        .filter(|links| !links.is_empty())
    else {
        return [branch, &thread["linkedPullRequest"]]
            .into_iter()
            .filter_map(|link| entry(link, None))
            .collect();
    };
    let host = |link: &Value| {
        url::Url::parse(link["url"].as_str()?)
            .ok()
            .map(|url| url[url::Position::BeforeHost..url::Position::AfterPort].to_owned())
    };
    let updated = |link: &Value| {
        link["snapshot"]["updatedAt"]
            .as_str()
            .or_else(|| link["linkedAt"].as_str())
            .and_then(millis)
            .unwrap_or(0.0)
    };
    let mut newest: Vec<_> = links
        .iter()
        .filter(|link| link["source"] != "stack-dismissed")
        .collect();
    newest.sort_by(|a, b| updated(b).total_cmp(&updated(a)));
    // The synced link carries the title, so the same PR from the branch would only shadow it.
    let branch_host = host(branch);
    let branch_link = links.iter().find(|link| {
        branch_host.is_some()
            && link["number"] == branch["number"]
            && link["repository"]
                .as_str()
                .zip(branch["repository"].as_str())
                .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
            && host(link) == branch_host
    });
    branch_link
        .is_none()
        .then(|| entry(branch, None))
        .flatten()
        .into_iter()
        .chain(newest.into_iter().enumerate().filter_map(|(index, link)| {
            let title = (index < 3)
                .then(|| link["snapshot"]["title"].as_str())
                .flatten();
            let mut found = entry(link, title)?;
            if branch_link.is_some_and(|other| std::ptr::eq(other, link))
                && link["url"] != branch["url"]
                && let Some(url) = branch["url"].as_str()
            {
                found.references.push(url.to_owned());
            }
            Some(found)
        }))
        .collect()
}

fn opens(value: &Value) -> Option<palette::Opens> {
    Some(palette::Opens {
        opened_at: value["openedAt"].as_f64()?,
        scored_at: value["scoredAt"].as_f64(),
        score: value["score"].as_f64()?,
        picks: value["picks"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|pick| Some((pick["query"].as_str()?.to_owned(), pick["at"].as_f64()?)))
            .collect(),
    })
}

fn result(subject: &palette::Subject, project: &str, environment: &str, source: &str) -> Value {
    let link = threads::hosted_link(environment, &subject.id);
    json!({"threadId":subject.id,"projectId":project,"title":subject.title,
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
    let now = chrono::Utc::now().timestamp_millis() as f64;
    // Unordered, as Node reads them, so equal ranks keep the same order.
    let mut select = tx.prepare(&format!(
        "SELECT t.thread_id,t.project_id,p.title,t.payload_json,t.title,{LATEST_USER_MESSAGE}
         FROM orchestration_v2_projection_threads AS t
         INNER JOIN projection_projects AS p ON p.project_id=t.project_id
         WHERE t.deleted_at IS NULL AND t.archived_at IS NULL AND p.deleted_at IS NULL
           AND json_extract(t.payload_json,'$.lineage.relationshipToParent') IS NOT 'subagent'
           AND json_extract(t.payload_json,'$.lineage.sideChat') IS NOT 1
           AND (?1 IS NULL OR t.project_id=?1)"
    ))?;
    let mut rows = select.query([project])?;
    let mut subjects = Vec::new();
    let mut projects = Vec::new();
    while let Some(row) = rows.next()? {
        let thread: Value = serde_json::from_str(&row.get::<_, String>(3)?)?;
        let latest: Option<String> = row.get(5)?;
        subjects.push(palette::Subject {
            id: row.get(0)?,
            title: row.get(4)?,
            branch: thread["branch"].as_str().map(str::to_owned),
            project_title: row.get(2)?,
            environment_label: String::new(),
            pull_requests: pull_requests(&thread),
            activity_at: latest
                .as_deref()
                .or_else(|| thread["createdAt"].as_str())
                .and_then(millis),
            opens: opens(&thread["opens"]),
        });
        projects.push(row.get::<_, String>(1)?);
    }
    let by_id: HashMap<&str, usize> = subjects
        .iter()
        .enumerate()
        .map(|(index, subject)| (subject.id.as_str(), index))
        .collect();
    let titles = palette::rank(&palette::fold_search_query(query), &subjects, now, false);
    // The message slots are for threads the titles miss.
    let shown: Vec<&str> = titles
        .iter()
        .map(|&index| subjects[index].id.as_str())
        .collect();
    let scope = project.map(|id| json!([id]).to_string());
    let messages = message_matches(&tx, query, scope.as_deref(), &shown, now, false)?
        .into_iter()
        .filter_map(|hit| {
            let &index = by_id.get(hit.thread.as_str())?;
            let mut item = result(&subjects[index], &projects[index], environment, &hit.role);
            item["messageCreatedAt"] = hit.created_at.into();
            item["snippet"] = message::snippet(&hit.text, hit.offset).into();
            Some(item)
        })
        .collect::<Vec<_>>();
    // Titles come first, but a fifth of the slots stay for message matches.
    let slots = messages.len().min(limit / 5);
    let matches = titles
        .iter()
        .take(limit - slots)
        .map(|&index| result(&subjects[index], &projects[index], environment, "title"))
        .chain(messages)
        .take(limit)
        .collect::<Vec<_>>();
    Ok(json!({"currentThreadId": caller, "matches": matches}))
}

/// Latin letters that fold to ASCII, as `(letter, accented form)`.
static ACCENTED_FORMS: LazyLock<Vec<(char, char)>> = LazyLock::new(|| {
    (0xc0..0x250)
        .chain(0x1e00..0x1f00)
        .filter_map(char::from_u32)
        .filter_map(|form| {
            let folded = palette::fold_search_query(&form.to_string());
            let mut letters = folded.chars();
            match (letters.next(), letters.next()) {
                (Some(letter @ 'a'..='z'), None) => Some((letter, form)),
                _ => None,
            }
        })
        .collect()
});

/// SQLite's lower() folds ASCII only, so a short word is checked as each spelling it can match.
fn spellings(token: &str) -> Vec<String> {
    let mut found = vec![String::new()];
    for character in token.chars() {
        let plain: String = character
            .to_string()
            .nfd()
            .filter(|&c| !palette::mark_class(c))
            .collect();
        let forms = [
            character.to_string(),
            character.to_uppercase().collect(),
            plain.clone(),
            plain.to_uppercase(),
        ];
        found = found
            .iter()
            .flat_map(|prefix| forms.iter().map(move |form| format!("{prefix}{form}")))
            .collect();
    }
    let mut seen = HashSet::new();
    found.retain(|spelling| seen.insert(spelling.clone()));
    found
}

/// A GLOB for `token` anywhere, in any case and with or without Latin accents.
fn accent_glob(token: &str) -> String {
    let pattern: String = token
        .chars()
        .map(|character| {
            let folded = palette::fold_search_query(&character.to_string());
            match folded.as_bytes() {
                &[letter @ b'a'..=b'z'] => {
                    let letter = char::from(letter);
                    let forms: String = ACCENTED_FORMS
                        .iter()
                        .filter(|(base, _)| *base == letter)
                        .map(|(_, form)| *form)
                        .collect();
                    format!("[{letter}{}{forms}]", letter.to_ascii_uppercase())
                }
                _ if matches!(character, '*' | '?' | '[') => format!("[{character}]"),
                _ => character.to_string(),
            }
        })
        .collect();
    format!("*{pattern}*")
}

/// The message text with straight apostrophes and without the accents the index drops.
fn unaccented_text() -> String {
    let text = "replace(replace(COALESCE(m.search_text,json_extract(m.payload_json,'$.text')),'’',''''),'‘','''')";
    let stripped = message::DROPPED_ACCENTS
        .chars()
        .fold(text.to_owned(), |inner, accent| {
            format!("replace({inner},'{accent}','')")
        });
    format!(
        "CASE WHEN {text} GLOB '*[{}]*' THEN {stripped} ELSE {text} END",
        message::DROPPED_ACCENTS
    )
}

struct Hit {
    thread: String,
    project: String,
    message_id: String,
    role: String,
    created_at: String,
    text: String,
    quality: f64,
    offset: usize,
    count: u32,
}

/// One message per thread: the best word match, then what the user wrote, then the newest.
fn message_matches(
    db: &Connection,
    query: &str,
    // A JSON list, or every project.
    projects: Option<&str>,
    shown: &[&str],
    now: f64,
    picks: bool,
) -> Result<Vec<Hit>> {
    let search = message::tokens(query);
    if search.long.is_empty() {
        return Ok(Vec::new());
    }
    let has_index = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='orchestration_v2_message_search')",
        [],
        |row| row.get::<_, bool>(0),
    )?;
    // Two-character CJK words are too short for trigrams.
    let indexed = has_index && search.long.iter().all(|token| token.chars().count() >= 3);
    let (short_ascii, short_other): (Vec<_>, Vec<_>) =
        search.short.iter().partition(|token| token.is_ascii());
    let phrases = search
        .long
        .iter()
        .map(|token| format!("\"{}\"", token.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" ");
    // An exact query's words sit together, so the index reads only hits that hold them that close.
    let matching = if search.exact && search.long.len() > 1 {
        let distance = search.words.join(" ").encode_utf16().count()
            + (search.words.len() - 1)
                * (message::EXACT_PHRASE_GAP + message::PHRASE_WORD_ACCENTS);
        format!("NEAR({phrases}, {distance})")
    } else {
        phrases
    };
    let hit_limit = if search.exact && search.words.len() > 1 {
        CANDIDATE_LIMIT
    } else {
        HIT_LIMIT
    };
    let accented = |token: &str| {
        token
            .chars()
            .any(|c| ACCENTED_FORMS.iter().any(|(_, form)| *form == c))
    };
    let substrings = search
        .long
        .iter()
        .filter(|_| !indexed)
        .chain(short_ascii)
        .map(|token| json!({"token":token,"glob":accent_glob(token),"accented":accented(token)}))
        .collect::<Vec<_>>();
    let short_spellings = short_other
        .iter()
        .map(|token| spellings(token))
        .collect::<Vec<_>>();
    // Only text that may hold an accented letter (by UTF-8 lead byte) needs the GLOB.
    let holds_accented = ACCENTED_FORMS
        .iter()
        .map(|(_, form)| form.to_string().as_bytes()[0])
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|lead| format!("instr(CAST(message.text AS BLOB),x'{lead:02x}')>0"))
        .collect::<Vec<_>>()
        .join(" OR ");
    // The index's own rowid, so FTS5 returns hits newest first and stops at the limit.
    let (from, filter, order) = if indexed {
        (
            "orchestration_v2_message_search f JOIN orchestration_v2_projection_messages m ON m.rowid=f.rowid",
            format!(
                "orchestration_v2_message_search MATCH ?1 AND f.rowid >= COALESCE((
                   SELECT rowid FROM orchestration_v2_message_search
                   WHERE orchestration_v2_message_search MATCH ?1
                   ORDER BY rowid DESC LIMIT 1 OFFSET {}),0)",
                CANDIDATE_LIMIT - 1
            ),
            "f.rowid",
        )
    } else {
        (
            "orchestration_v2_projection_messages m",
            format!(
                "?1 IS NOT NULL AND m.rowid > (
                   SELECT COALESCE(max(rowid),0) FROM orchestration_v2_projection_messages)-{SCAN_LIMIT}"
            ),
            "m.rowid",
        )
    };
    let condition = crate::migrations::message_search_condition("m");
    let text = unaccented_text();
    let mut select = db.prepare(&format!(
        "WITH eligible AS MATERIALIZED (
           SELECT t.thread_id,t.project_id FROM orchestration_v2_projection_threads AS t
           INNER JOIN projection_projects AS p ON p.project_id=t.project_id
           WHERE t.deleted_at IS NULL AND t.archived_at IS NULL AND p.deleted_at IS NULL
             AND (?2 IS NULL OR t.project_id IN (SELECT value FROM json_each(?2)))
             AND t.thread_id NOT IN (SELECT value FROM json_each(?3))
             AND json_extract(t.payload_json,'$.lineage.relationshipToParent') IS NOT 'subagent'
             AND json_extract(t.payload_json,'$.lineage.sideChat') IS NOT 1
         )
         SELECT m.thread_id,m.role,m.created_at,COALESCE(m.search_text,json_extract(m.payload_json,'$.text')),
           m.message_id,eligible.project_id
         FROM {from} INNER JOIN eligible ON eligible.thread_id=m.thread_id
         WHERE {filter} AND {condition}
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
           AND NOT EXISTS (
             SELECT 1 FROM (SELECT {text} AS text) AS message, json_each(?4) AS s
             WHERE instr(lower(message.text),json_extract(s.value,'$.token'))=0
               AND NOT ((json_extract(s.value,'$.accented') OR {holds_accented})
                 AND message.text GLOB json_extract(s.value,'$.glob'))
           )
           AND NOT EXISTS (
             SELECT 1 FROM (SELECT {text} AS text) AS message, json_each(?5) AS token
             WHERE NOT EXISTS (SELECT 1 FROM json_each(token.value) AS spelling
               WHERE instr(message.text,spelling.value)>0)
           )
         ORDER BY {order} DESC LIMIT {hit_limit}"
    ))?;
    let mut rows = select.query(params![
        matching,
        projects,
        serde_json::to_string(shown)?,
        serde_json::to_string(&substrings)?,
        serde_json::to_string(&short_spellings)?,
    ])?;
    let matcher = message::Matcher::new(query);
    let mut best: Vec<Hit> = Vec::new();
    let mut positions: HashMap<String, usize> = HashMap::new();
    while let Some(row) = rows.next()? {
        let raw: String = row.get(3)?;
        // Webhook tokens are withheld before matching, so a snippet cut inside the URL has none.
        let readable = message::link_text(&raw);
        let text = threads::WEBHOOK.replace_all(&readable, "${1}[withheld]");
        let Some(found) = matcher.grade(&text) else {
            continue;
        };
        let hit = Hit {
            thread: row.get(0)?,
            project: row.get(5)?,
            message_id: row.get(4)?,
            role: row.get(1)?,
            created_at: row.get(2)?,
            text: text.into_owned(),
            quality: found.quality,
            offset: found.offset,
            count: 1,
        };
        let Some(&position) = positions.get(&hit.thread) else {
            positions.insert(hit.thread.clone(), best.len());
            best.push(hit);
            continue;
        };
        let current = &mut best[position];
        // A thread that keeps using the word ranks above a passing mention.
        let count = if hit.quality > current.quality {
            1
        } else {
            current.count + u32::from(hit.quality == current.quality)
        };
        let better = hit
            .quality
            .total_cmp(&current.quality)
            .then((hit.role == "user").cmp(&(current.role == "user")))
            .then(hit.created_at.cmp(&current.created_at))
            .is_gt();
        if better {
            *current = hit;
        }
        current.count = count;
    }
    let mut activity = db.prepare(&format!(
        "SELECT json_extract(t.payload_json,'$.opens'),{LATEST_USER_MESSAGE}
         FROM orchestration_v2_projection_threads AS t WHERE t.thread_id=?"
    ))?;
    let mut ranked = Vec::new();
    for hit in best {
        let (stored, latest): (Option<String>, Option<String>) =
            activity.query_row([&hit.thread], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let subject = palette::Subject {
            activity_at: latest.as_deref().and_then(millis),
            opens: stored
                .and_then(|value| serde_json::from_str(&value).ok())
                .and_then(|value| opens(&value)),
            ..Default::default()
        };
        let score =
            (1.0 + (1.0 + f64::from(hit.count)).log2()) * palette::usage_boost(&subject, now);
        let picked = picks
            .then(|| palette::active_pick(&subject, &palette::fold_search_query(query), now))
            .flatten()
            .map_or(0.0, |(at, _)| at);
        ranked.push((picked, score, hit));
    }
    // Word matches first, then a pick, the closer match, and how much the thread says and is used.
    ranked.sort_by(
        |(left_pick, left_score, left), (right_pick, right_score, right)| {
            (right.quality >= 0.8)
                .cmp(&(left.quality >= 0.8))
                .then(right_pick.total_cmp(left_pick))
                .then(right.quality.total_cmp(&left.quality))
                .then(right_score.total_cmp(left_score))
                .then(right.created_at.cmp(&left.created_at))
        },
    );
    Ok(ranked.into_iter().take(50).map(|(_, _, hit)| hit).collect())
}
