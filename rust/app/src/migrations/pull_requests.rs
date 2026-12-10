use rusqlite::{Transaction, named_params};
use serde::Serialize;
use serde_json::Value;
use url::{Position, Url};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn trim(value: &str) -> &str {
    value.trim_matches(|c: char| c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}'))
}

pub(crate) fn canonical_repository_key(key: &str) -> String {
    let parts: Vec<_> = key.split('/').collect();
    match parts.as_slice() {
        [
            "ssh.dev.azure.com" | "vs-ssh.visualstudio.com",
            "v3",
            org,
            project,
            repo,
        ] if ![org, project, repo].contains(&&"") => {
            format!("dev.azure.com/{org}/{project}/_git/{repo}")
        }
        [host, project, "_git", repo] | [host, "defaultcollection", project, "_git", repo]
            if host
                .strip_suffix(".visualstudio.com")
                .is_some_and(|org| !org.is_empty() && !org.contains('.'))
                && !project.is_empty()
                && !repo.is_empty() =>
        {
            format!(
                "dev.azure.com/{}/{project}/_git/{repo}",
                host.split('.').next().unwrap()
            )
        }
        _ => key.to_owned(),
    }
}

fn route<'a>(
    parts: &'a [&str],
    marker: &str,
    min: usize,
    max: usize,
) -> Option<(&'a [&'a str], f64)> {
    for i in (min..parts.len().saturating_sub(1).min(max.saturating_add(1))).rev() {
        if parts[i] != marker || parts[..i].contains(&"") {
            continue;
        }
        let s = parts[i + 1];
        if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
            let number = s.parse::<f64>().ok()?;
            if number >= 1. && number < (1u64 << 53) as f64 {
                return Some((&parts[..i], number));
            }
        }
    }
    None
}

// Only Forgejo (including its port) and canonical Azure keys override the stored repository.
fn key(link: &str, repository: &str, number: f64) -> (String, String) {
    let url = Url::parse(link).ok();
    let host = url
        .as_ref()
        .and_then(Url::host_str)
        .unwrap_or("unknown")
        .to_lowercase();
    let fallback = || (host.clone(), trim(repository).to_lowercase());
    let Some(url) = url
        .as_ref()
        .filter(|u| matches!(u.scheme(), "http" | "https"))
    else {
        return fallback();
    };
    let parts: Vec<_> = url
        .path()
        .strip_prefix('/')
        .unwrap_or(url.path())
        .split('/')
        .collect();
    let cafe = matches!(host.as_str(), "git.cafe" | "staging.git.cafe");
    let host_of = |apex: &str, label: &str| {
        host == apex
            || host.ends_with(&format!(".{apex}"))
            || host.split('.').any(|part| part == label)
    };
    let mut authority = false;
    let mut matched = None;
    if cafe {
        matched = route(&parts, "pull", 2, 2).or_else(|| route(&parts, "pulls", 2, 2));
    } else {
        if host_of("github.com", "github") {
            matched = route(&parts, "pull", 2, 2);
        }
        if matched.is_none() {
            matched = route(&parts, "pulls", 2, usize::MAX);
            authority = matched.is_some();
        }
        if matched.is_none() {
            matched = route(&parts, "merge_requests", 3, usize::MAX)
                .and_then(|(p, n)| p.strip_suffix(&["-"]).map(|r| (r, n)));
        }
        if matched.is_none() && host_of("bitbucket.org", "bitbucket") {
            matched = route(&parts, "pull-requests", 2, 2);
        }
    }
    if matched.is_none() {
        matched =
            route(&parts, "pullrequest", 2, usize::MAX).filter(|(p, _)| p[p.len() - 2] == "_git");
        authority = matched.is_some() && url.port().is_some();
    }
    let Some((repo, _)) = matched.filter(|(_, n)| *n == number) else {
        return fallback();
    };
    let repository = repo.join("/").to_lowercase();
    let normalized = canonical_repository_key(&format!("{host}/{repository}"));
    if !authority && !normalized.starts_with("dev.azure.com/") {
        return fallback();
    }
    let key = if authority {
        canonical_repository_key(&format!(
            "{}/{repository}",
            &url[Position::BeforeHost..Position::AfterPort].to_lowercase()
        ))
    } else {
        normalized
    };
    let (host, repository) = key.split_once('/').unwrap();
    (host.to_owned(), repository.to_owned())
}

fn fields(v: &Value) -> Option<(&str, f64, &str)> {
    let repo = v.get("repository")?.as_str()?;
    let number = v.get("number")?.as_f64()?;
    let url = v.get("url")?.as_str()?;
    (!trim(repo).is_empty() && !trim(url).is_empty() && number >= 1. && number.fract() == 0.)
        .then_some((repo, number, url))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Link<'a> {
    host: String,
    repository: String,
    number: i64,
    url: &'a str,
    source: &'static str,
    linked_at: &'a str,
    snapshot: Option<()>,
    stack: Option<()>,
}

pub(crate) fn links(json: &str, at: &str) -> Result<String> {
    let v: Value = serde_json::from_str(json)?;
    let (repo, number, url) = fields(&v).ok_or("Invalid legacy pull request")?;
    if v.get("projectId")
        .and_then(Value::as_str)
        .is_none_or(|s| trim(s).is_empty())
        || number >= (1u64 << 53) as f64
    {
        return Err("Invalid legacy project ID or pull request number".into());
    }
    let url = trim(url);
    let (host, repository) = key(url, repo, number);
    Ok(serde_json::to_string(&[Link {
        host,
        repository,
        number: number as i64,
        url,
        source: "manual",
        linked_at: at,
        snapshot: None,
        stack: None,
    }])?)
}

pub(super) fn apply(tx: &Transaction<'_>, id: i64) -> Result<()> {
    if id == 50 {
        let [table, index, select, insert] = include!("../../data/schema/queries_50.rs");
        tx.execute_batch(table)?;
        tx.execute_batch(index)?;
        let mut read = tx.prepare(select)?;
        let mut rows = read.query([])?;
        let mut insert = tx.prepare(insert)?;
        while let Some(row) = rows.next()? {
            let raw: String = row.get(2)?;
            let Ok(v) = serde_json::from_str(&raw) else {
                continue;
            };
            let Some((repo, number, url)) = fields(&v) else {
                continue;
            };
            let (host, repository) = key(url, repo, number);
            insert.execute(named_params! {
                ":row_threadId": row.get::<_,String>(0)?, ":row_updatedAt":row.get::<_,String>(1)?,
                ":key_host":host, ":key_repository": repository, ":linked_number":number, ":linked_url":url
            })?;
        }
        return Ok(());
    }
    let [threads, update_thread, events, update_event] =
        include!("../../data/schema/queries_64.rs");
    for (select, update, cursor_field, id_field, cursor) in [
        (
            threads,
            update_thread,
            ":afterThreadId",
            ":row_thread_id",
            rusqlite::types::Value::Text(String::new()),
        ),
        (
            events,
            update_event,
            ":afterSequence",
            ":row_sequence",
            0i64.into(),
        ),
    ] {
        let mut read = tx.prepare(select)?;
        let mut write = tx.prepare(update)?;
        let mut cursor = cursor;
        loop {
            let page = read
                .query_map(
                    &[
                        (cursor_field, &cursor as &dyn rusqlite::ToSql),
                        (":pageSize", &500),
                    ],
                    |r| {
                        Ok((
                            r.get::<_, rusqlite::types::Value>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    },
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let count = page.len();
            for (id, raw, at) in page {
                let links = links(&raw, &at)?;
                write.execute(&[
                    (id_field, &id as &dyn rusqlite::ToSql),
                    (":pullRequests", &links),
                ])?;
                cursor = id;
            }
            if count < 500 {
                break;
            }
        }
    }
    Ok(())
}
