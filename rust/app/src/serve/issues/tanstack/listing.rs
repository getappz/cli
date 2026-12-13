//! Node's `tanStackSourceListing.ts`: Source lists open and closed issues apart, newest first by
//! creation, and this merges the two behind one cursor.
use super::super::linear::Failure;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};

/// Creation time, then number. A larger one is newer.
type Position = (i64, u64);

fn position(row: &Value) -> Position {
    (
        row["createdAt"].as_f64().unwrap_or(0.0) as i64,
        row["number"].as_u64().unwrap_or(0),
    )
}

/// The last row handed over, and per state the Source page to read from next: `""` is the first
/// and `None` means the state has nothing more.
#[derive(Debug, Default, PartialEq)]
struct Cursor {
    after: Option<Position>,
    pages: BTreeMap<String, Option<String>>,
}

fn encode(cursor: &Cursor) -> String {
    let mut out = cursor
        .after
        .map_or_else(|| "_".to_owned(), |(at, number)| format!("{at}.{number}"));
    for (state, page) in &cursor.pages {
        let page = match page.as_deref() {
            None => "-".to_owned(),
            Some("") => "0".to_owned(),
            Some(page) => format!("p{}", URL_SAFE_NO_PAD.encode(page)),
        };
        out.push_str(&format!("~{state}:{page}"));
    }
    out
}

fn decode(raw: &str) -> Option<Cursor> {
    let mut parts = raw.split('~');
    let head = parts.next()?;
    let after = if head == "_" {
        None
    } else {
        let (at, number) = head.split_once('.')?;
        Some((at.parse().ok()?, number.parse().ok()?))
    };
    let mut pages = BTreeMap::new();
    for part in parts {
        let (state, page) = part.split_once(':')?;
        let page = match page {
            "-" => None,
            "0" => Some(String::new()),
            _ => {
                let bytes = URL_SAFE_NO_PAD.decode(page.strip_prefix('p')?).ok()?;
                Some(String::from_utf8(bytes).ok()?)
            }
        };
        pages.insert(state.to_owned(), page);
    }
    Some(Cursor { after, pages })
}

struct Read {
    state: &'static str,
    rows: Vec<(Value, String)>,
    next: Option<String>,
    oldest: Option<Position>,
}

/// One state's rows after the cursor, each with the page it was on.
fn read_state(
    state: &'static str,
    from: String,
    after: Option<Position>,
    limit: usize,
    max_pages: u32,
    read_page: &(dyn Fn(&str, &str) -> Result<(Vec<Value>, Option<String>), Failure> + Sync),
) -> Result<Read, Failure> {
    let mut page = from;
    let mut read = Read {
        state,
        rows: Vec::new(),
        next: None,
        oldest: None,
    };
    for _ in 0..max_pages {
        let (items, next) = read_page(state, &page)?;
        read.next = next.filter(|_| !items.is_empty());
        read.oldest = items.last().map(position).or(read.oldest);
        for row in items {
            if after.is_none_or(|after| after > position(&row)) {
                read.rows.push((row, page.clone()));
            }
        }
        match &read.next {
            Some(next) if read.rows.len() <= limit => page = next.clone(),
            _ => break,
        }
    }
    Ok(read)
}

/// A row is handed over only once every state with more pages has been read past it, so a later
/// page can never hold one that belonged earlier. `keep` drops rows Source could not exclude.
pub(super) fn read_merged(
    states: &[&'static str],
    cursor: Option<&str>,
    limit: usize,
    max_pages: u32,
    read_page: &(dyn Fn(&str, &str) -> Result<(Vec<Value>, Option<String>), Failure> + Sync),
    keep: &dyn Fn(&Value) -> bool,
) -> Result<(Vec<Value>, Option<String>), Failure> {
    let resumed = cursor.and_then(decode);
    let after = resumed.as_ref().and_then(|c| c.after);
    let mut pages = resumed.map(|c| c.pages).unwrap_or_default();
    let reads: Vec<Result<Read, Failure>> = std::thread::scope(|threads| {
        let spawned: Vec<_> = states
            .iter()
            .filter_map(|state| {
                let from = match pages.get(*state) {
                    Some(None) => return None,
                    Some(Some(page)) => page.clone(),
                    None => String::new(),
                };
                Some(
                    threads
                        .spawn(move || read_state(state, from, after, limit, max_pages, read_page)),
                )
            })
            .collect();
        spawned
            .into_iter()
            .map(|thread| {
                thread.join().unwrap_or_else(|_| {
                    Err(Failure {
                        reason: "failed",
                        detail: "The TanStack Source listing failed.".into(),
                        retry_at: None,
                    })
                })
            })
            .collect()
    });
    let reads = reads.into_iter().collect::<Result<Vec<_>, _>>()?;
    let cutoff = reads
        .iter()
        .filter(|read| read.next.is_some())
        .filter_map(|read| read.oldest)
        .max();
    let mut merged: Vec<&Value> = reads
        .iter()
        .flat_map(|read| read.rows.iter().map(|(row, _)| row))
        .filter(|row| cutoff.is_none_or(|cutoff| position(row) >= cutoff))
        .collect();
    merged.sort_by_key(|row| std::cmp::Reverse(position(row)));
    // A row that changed state between the two reads is in both; it is one row.
    let mut seen = HashSet::new();
    merged.retain(|row| seen.insert(position(row).1));
    let mut delivered = Vec::new();
    let mut consumed: usize = 0;
    for row in &merged {
        if delivered.len() >= limit {
            break;
        }
        consumed += 1;
        if keep(row) {
            delivered.push((*row).clone());
        }
    }
    let last = consumed.checked_sub(1).map(|i| position(merged[i]));
    for read in &reads {
        let pending = read
            .rows
            .iter()
            .find(|(row, _)| last.is_none_or(|last| last > position(row)));
        pages.insert(
            read.state.to_owned(),
            pending.map_or_else(|| read.next.clone(), |(_, page)| Some(page.clone())),
        );
    }
    let more = pages.values().any(Option::is_some) || consumed < merged.len();
    let next = more.then(|| {
        encode(&Cursor {
            after: last.or(after),
            pages,
        })
    });
    Ok((delivered, next))
}
