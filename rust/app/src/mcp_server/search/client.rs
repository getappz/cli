//! `orchestration.searchThreads`, ported from `ThreadSearch.search` and `searchOlderSettled`.

use super::*;

/// Title rows a client gets for threads its shell omits: a common word can match every thread.
const OLDER_TITLE_ROWS: usize = 15;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Request {
    query: String,
    limit: Option<usize>,
    project_ids: Option<Vec<String>>,
    older_settled_before: Option<String>,
    environment_label: Option<String>,
    titles_only: Option<bool>,
}

/// Message matches, and with `olderSettledBefore` the ids of the older settled threads whose
/// rows a client that omits them needs.
pub(crate) fn client(dir: &Path, input: &Value) -> Result<(Vec<Value>, Option<Vec<String>>)> {
    let request = Request::deserialize(input)?;
    let query = request.query.trim();
    let limit = request.limit.unwrap_or(50);
    let projects = request.project_ids.map(|ids| {
        ids.iter()
            .map(|id| id.trim().to_owned())
            .collect::<Vec<_>>()
    });
    if !(2..=200).contains(&query.encode_utf16().count())
        || !(1..=50).contains(&limit)
        || projects.iter().flatten().any(String::is_empty)
    {
        return Err("Invalid thread search input.".into());
    }
    let projects = projects.map(|ids| json!(ids).to_string());
    let db =
        Connection::open_with_flags(dir.join("statev2.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::from_secs(5))?;
    let tx = db.unchecked_transaction()?;
    let now = chrono::Utc::now().timestamp_millis() as f64;
    let hits = if request.titles_only == Some(true) {
        Vec::new()
    } else {
        message_matches(&tx, query, projects.as_deref(), &[], now, true)?
    };
    let mut found = Vec::new();
    let matches = hits
        .into_iter()
        .take(limit)
        .map(|hit| {
            found.push(hit.thread.clone());
            json!({"hits":hit.count,"threadId":hit.thread,"messageId":hit.message_id,
                "projectId":hit.project,"source":hit.role,
                "snippet":message::snippet(&hit.text, hit.offset),
                "messageCreatedAt":hit.created_at,"quality":hit.quality})
        })
        .collect();
    let older = match request.older_settled_before {
        Some(before) => Some(older_settled(
            &tx,
            query,
            &before,
            projects.as_deref(),
            request.environment_label.as_deref().unwrap_or(""),
            found,
            now,
        )?),
        None => None,
    };
    Ok((matches, older))
}

/// The best title, branch, pull request and project matches among the threads settled before
/// `before`, ranked as the palette ranks them, then the older ones of `found`, in their order.
fn older_settled(
    db: &Connection,
    query: &str,
    before: &str,
    projects: Option<&str>,
    environment: &str,
    found: Vec<String>,
    now: f64,
) -> Result<Vec<String>> {
    // A thread's own conditions; `?1` is the settle cursor and `?2` the project list.
    const OLDER: &str = "t.deleted_at IS NULL AND t.archived_at IS NULL
        AND json_extract(t.payload_json,'$.lineage.relationshipToParent') IS NOT 'subagent'
        AND json_extract(t.payload_json,'$.lineage.sideChat') IS NOT 1
        AND json_type(t.payload_json,'$.delegatedFrom') IS NOT 'object'
        AND json_extract(t.payload_json,'$.settledOverride')='settled'
        AND json_extract(t.payload_json,'$.settledAt') < ?1
        AND (?2 IS NULL OR t.project_id IN (SELECT value FROM json_each(?2)))";
    let mut select = db.prepare(&format!(
        "SELECT t.thread_id,p.title,t.payload_json,{LATEST_USER_MESSAGE}
         FROM orchestration_v2_projection_threads AS t
         INNER JOIN projection_projects AS p ON p.project_id=t.project_id
         WHERE p.deleted_at IS NULL AND {OLDER}"
    ))?;
    let mut rows = select.query(params![before, projects])?;
    let mut subjects = Vec::new();
    while let Some(row) = rows.next()? {
        let thread: Value = serde_json::from_str(&row.get::<_, String>(2)?)?;
        let latest: Option<String> = row.get(3)?;
        subjects.push(palette::Subject {
            id: row.get(0)?,
            title: thread["title"].as_str().unwrap_or("").to_owned(),
            branch: thread["branch"].as_str().map(str::to_owned),
            project_title: row.get(1)?,
            environment_label: environment.to_owned(),
            pull_requests: pull_requests(&thread),
            activity_at: latest
                .as_deref()
                .or_else(|| thread["createdAt"].as_str())
                .and_then(millis),
            opens: opens(&thread["opens"]),
        });
    }
    // Picks on, as in the command palette: a thread picked for this query must make the cut.
    let mut ids: Vec<String> =
        palette::rank(&palette::fold_search_query(query), &subjects, now, true)
            .into_iter()
            .take(OLDER_TITLE_ROWS)
            .map(|index| subjects[index].id.clone())
            .collect();
    let mut older = db.prepare(&format!(
        "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_threads AS t
         WHERE t.thread_id=?3 AND {OLDER})"
    ))?;
    for id in found {
        if !ids.contains(&id)
            && older.query_row(params![before, projects, id], |row| row.get::<_, bool>(0))?
        {
            ids.push(id);
        }
    }
    Ok(ids)
}
