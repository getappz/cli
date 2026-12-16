//! Forgejo and Gitea. A server that ignores `head=` (Gitea, Forgejo before 16) has its whole
//! list read once and remembered, then only what changed, as Node's provider does.

use super::{PAGE, encode, path_of, state};
use chrono::DateTime;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError, TryLockError},
    time::{Duration, Instant},
};

/// One GET; `None` when the server has nothing there.
type Get<'a> = dyn Fn(&str) -> Result<Option<Value>, String> + 'a;

/// Renaming a fork or deleting a pull request moves nothing in the list, so it is re-read in full.
const MAX_AGE: Duration = Duration::from_secs(60 * 60);

/// Node has no cap; this one only stops a server that never runs out, at 50,000 pull requests.
const MAX_PAGES: usize = 1000;

#[derive(Default)]
struct Remembered {
    pulls: HashMap<u64, Value>,
    /// The newest `updated_at` on the list's first page when it was last read.
    newest: Option<i64>,
    scanned: Option<Instant>,
}

/// The repositories whose server ignored `head=`.
#[derive(Default)]
pub(super) struct Cache(Mutex<HashMap<String, Arc<Mutex<Remembered>>>>);

pub(super) static CACHE: LazyLock<Cache> = LazyLock::new(Cache::default);

#[cfg(test)]
thread_local! {
    pub(in crate::serve::git_pr) static HISTORY_LOCK_STARTED: std::cell::Cell<Option<std::sync::mpsc::Sender<()>>> =
        const { std::cell::Cell::new(None) };
}

fn wait_for_history<'a>(
    history: &'a Mutex<Remembered>,
    cancelled: &dyn Fn() -> bool,
) -> Result<MutexGuard<'a, Remembered>, String> {
    loop {
        if cancelled() {
            return Err("git command canceled".into());
        }
        match history.try_lock() {
            Ok(held) => return Ok(held),
            Err(TryLockError::Poisoned(error)) => return Ok(error.into_inner()),
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

fn updated(pr: &Value) -> Option<i64> {
    let at = DateTime::parse_from_rfc3339(pr["updated_at"].as_str()?).ok()?;
    Some(at.timestamp_millis())
}

/// `pr` in the GitHub query's shape, if it is one of `branch`'s.
fn row(pr: &Value, branch: &str, open: bool) -> Option<Value> {
    let head = &pr["head"];
    let reference = head["ref"].as_str().unwrap_or("");
    // A deleted or forked head keeps its name only in `label`.
    let name = match head["label"].as_str() {
        Some(label)
            if reference.starts_with("refs/pull/")
                && !label.is_empty()
                && !head["repo"].is_null()
                && pr["flow"] != 1 =>
        {
            label
        }
        _ => reference,
    };
    let state = state(pr["merged"] == true, pr["state"] == "closed");
    if name != branch || (open && state != "OPEN") {
        return None;
    }
    let full = &head["repo"]["full_name"];
    let cross = pr["base"]["repo"]["full_name"]
        .as_str()
        .is_some_and(|base| {
            full.as_str()
                .is_none_or(|full| !full.eq_ignore_ascii_case(base))
        });
    let title = pr["title"].as_str().unwrap_or("");
    let wip = |prefix: &str| {
        title
            .get(..prefix.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
    };
    Some(json!({
        "number": pr["number"],
        "title": title,
        "url": pr["html_url"],
        "baseRefName": pr["base"]["ref"],
        "headRefName": name,
        "headRefOid": head["sha"],
        "state": state,
        "isDraft": pr["draft"].as_bool().unwrap_or_else(|| wip("[WIP]") || wip("WIP:")),
        "updatedAt": pr["updated_at"],
        "isCrossRepository": cross,
        "headRepository": { "nameWithOwner": full },
        "headRepositoryOwner": { "login": head["repo"]["owner"]["login"] },
    }))
}

fn listed(get: &Get, path: &str) -> Result<Vec<Value>, String> {
    match get(path)? {
        Some(Value::Array(items)) => Ok(items),
        _ => Err("Forgejo returned an invalid list.".into()),
    }
}

/// Whether `items` repeats the page before it: a server that ignores `page=` answers every page
/// alike, so this ends its list.
fn repeats(items: &[Value], last: &mut Vec<Option<u64>>) -> bool {
    let numbers = items.iter().map(|pr| pr["number"].as_u64()).collect();
    !items.is_empty() && std::mem::replace(last, numbers) == *last
}

/// The list is sorted newest update first, so after one full read everything that changed since
/// sits ahead of the first pull request older than `newest`.
fn read_all(
    get: &Get,
    repository: &str,
    remembered: &mut Remembered,
    mut first: Option<Vec<Value>>,
) -> Result<(), String> {
    let since = remembered
        .scanned
        .filter(|at| at.elapsed() < MAX_AGE)
        .and(remembered.newest);
    if remembered.scanned.is_some() {
        first = None;
    }
    let mut anew = HashMap::new();
    let pulls = if since.is_some() {
        &mut remembered.pulls
    } else {
        &mut anew
    };
    let mut newest = since;
    let mut last = Vec::new();
    for page in 1..=MAX_PAGES {
        let items = match first.take() {
            Some(items) => items,
            None => listed(
                get,
                &format!(
                    "repos/{}/pulls?state=all&sort=recentupdate&limit=50&page={page}",
                    path_of(repository),
                ),
            )?,
        };
        if repeats(&items, &mut last) {
            break;
        }
        let times: Vec<i64> = items.iter().filter_map(updated).collect();
        // Later pages can hold newer updates than a first page read before them, and a mark past
        // the first page's would skip the updates that pushed them down.
        if page == 1 {
            newest = times.iter().copied().max().or(newest);
        }
        let done =
            items.is_empty() || since.is_some_and(|since| times.iter().any(|at| *at < since));
        for item in items {
            if let Some(number) = item["number"].as_u64() {
                pulls.insert(number, item);
            }
        }
        if done {
            break;
        }
    }
    if since.is_none() {
        remembered.pulls = anew;
        remembered.scanned = Some(Instant::now());
    }
    remembered.newest = newest;
    Ok(())
}

pub(super) fn pulls(
    get: &Get,
    cache: &Cache,
    host: &str,
    repository: &str,
    branch: &str,
    open: bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<Value>, String> {
    let key = format!("{host}\n{repository}");
    let held = || cache.0.lock().unwrap_or_else(PoisonError::into_inner);
    let mut unfiltered = held().get(&key).cloned();
    let mut first = None;
    if unfiltered.is_none() {
        let wanted = if open { "open" } else { "all" };
        let mut found = Vec::new();
        let mut page = 1;
        let mut last = Vec::new();
        while found.len() < PAGE && page <= MAX_PAGES {
            let items = listed(
                get,
                &format!(
                    "repos/{}/pulls?state={wanted}&head={}&sort=recentupdate&limit=50&page={page}",
                    path_of(repository),
                    encode(branch),
                ),
            )?;
            if items
                .iter()
                .any(|pr| pr["head"]["ref"] != branch && pr["head"]["label"] != branch)
            {
                unfiltered = Some(held().entry(key).or_default().clone());
                if page == 1 && !open {
                    first = Some(items);
                }
                break;
            }
            if items.is_empty() || repeats(&items, &mut last) {
                break;
            }
            found.extend(items.iter().filter_map(|pr| row(pr, branch, open)));
            page += 1;
        }
        if unfiltered.is_none() {
            found.truncate(PAGE);
            return Ok(found);
        }
    }
    let Some(unfiltered) = unfiltered else {
        return Ok(Vec::new());
    };
    let candidates = {
        #[cfg(test)]
        HISTORY_LOCK_STARTED.with(|started| {
            if let Some(started) = started.take() {
                started.send(()).unwrap();
            }
        });
        let mut remembered = wait_for_history(&unfiltered, cancelled)?;
        read_all(get, repository, &mut remembered, first)?;
        let mut candidates: Vec<(Option<i64>, u64)> = remembered
            .pulls
            .iter()
            .filter(|(_, pr)| row(pr, branch, open).is_some())
            .map(|(number, pr)| (updated(pr), *number))
            .collect();
        candidates.sort_unstable_by(|a, b| b.cmp(a));
        candidates
    };
    // A deleted pull request leaves the list without moving anything in it, so a remembered
    // match is read again before it is returned.
    let mut found = Vec::new();
    for (_, number) in candidates {
        if found.len() >= PAGE {
            break;
        }
        let current = get(&format!("repos/{}/pulls/{number}", path_of(repository)))?;
        match current.filter(|pr| pr["number"] == number) {
            Some(pr) => found.extend(row(&pr, branch, open)),
            None => {
                let mut remembered = wait_for_history(&unfiltered, cancelled)?;
                remembered.pulls.remove(&number);
            }
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn pull(number: u64, reference: &str) -> Value {
        // A forked head keeps its branch name only in `label`.
        let label = if reference.starts_with("refs/") {
            "topic"
        } else {
            reference
        };
        json!({"number":number,"title":"WIP: t","state":"closed","merged":true,
            "updated_at":format!("2026-01-{:02}T00:00:00Z", number),
            "head":{"ref":reference,"label":label,"repo":{"full_name":"o/r"}},
            "base":{"ref":"main","repo":{"full_name":"O/r"}}})
    }

    #[test]
    fn a_server_that_filters_is_read_to_the_end_of_its_matches() {
        let asked = RefCell::new(Vec::new());
        let get = |path: &str| {
            asked.borrow_mut().push(path.to_owned());
            Ok(Some(match path.rsplit('=').next() {
                Some("1") => json!([pull(1, "topic")]),
                Some("2") => json!([pull(2, "refs/pull/2/head")]),
                _ => json!([]),
            }))
        };
        let found = pulls(&get, &Cache::default(), "h", "o/r", "topic", false, &|| {
            false
        })
        .unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(found[1]["headRefName"], "topic");
        assert_eq!(found[1]["state"], "MERGED");
        assert_eq!(found[1]["isDraft"], true);
        assert_eq!(found[1]["isCrossRepository"], false);
        assert_eq!(asked.borrow().len(), 3);
    }

    #[test]
    fn a_server_that_ignores_page_is_not_asked_forever() {
        // Filtering on `head=`, then not.
        for (other, requests, matches) in [("topic", 2, 2), ("other", 3, 1)] {
            let asked = RefCell::new(0);
            let get = |path: &str| {
                *asked.borrow_mut() += 1;
                assert!(*asked.borrow() < 10, "still paging at {path}");
                Ok(Some(if path.ends_with("/pulls/1") {
                    pull(1, "topic")
                } else {
                    json!([pull(1, "topic"), pull(2, other)])
                }))
            };
            let found = pulls(&get, &Cache::default(), "h", "o/r", "topic", false, &|| {
                false
            })
            .unwrap();
            assert_eq!((*asked.borrow(), found.len()), (requests, matches));
        }
    }

    #[test]
    fn a_server_that_never_runs_out_is_not_asked_forever() {
        // Filtering on `head=`, then not.
        for other in ["topic", "other"] {
            let asked = RefCell::new(0);
            let get = |path: &str| {
                if path.contains("/pulls/") {
                    return Ok(None);
                }
                *asked.borrow_mut() += 1;
                assert!(*asked.borrow() <= MAX_PAGES + 1, "still paging at {path}");
                // A new merged pull request on every page, none of them the open one asked for.
                Ok(Some(json!([{"number":*asked.borrow(),"state":"closed",
                    "head":{"ref":other,"label":other}}])))
            };
            let found = pulls(&get, &Cache::default(), "h", "o/r", "topic", true, &|| {
                false
            })
            .unwrap();
            assert!(found.is_empty());
        }
    }

    #[test]
    fn a_server_that_ignores_head_is_read_in_full_once_and_then_only_what_changed() {
        let asked = RefCell::new(Vec::new());
        let deleted = RefCell::new(false);
        // Newest first, one to a page, with the branch's own past Node's old ten-page cap.
        let listed: Vec<Value> = (1..=12)
            .rev()
            .map(|n| pull(n, if n == 1 { "topic" } else { "other" }))
            .collect();
        let get = |path: &str| {
            asked.borrow_mut().push(path.to_owned());
            if path.ends_with("/pulls/1") {
                return Ok((!*deleted.borrow()).then(|| pull(1, "topic")));
            }
            let page: usize = path.rsplit('=').next().unwrap().parse().unwrap();
            let items: Vec<&Value> = listed.iter().skip(page - 1).take(1).collect();
            Ok(Some(json!(items)))
        };
        let cache = Cache::default();
        let found = pulls(&get, &cache, "h", "o/r", "topic", false, &|| false).unwrap();
        assert_eq!(found[0]["number"], 1);
        // The first page is kept, then 2..=13 and the match again.
        assert_eq!(asked.borrow().len(), 14);

        asked.borrow_mut().clear();
        assert_eq!(
            pulls(&get, &cache, "h", "o/r", "topic", false, &|| false).unwrap(),
            found
        );
        // Two pages reach something older than the newest seen.
        assert_eq!(asked.borrow().len(), 3);
        assert!(!asked.borrow()[0].contains("head="));

        *deleted.borrow_mut() = true;
        assert!(
            pulls(&get, &cache, "h", "o/r", "topic", false, &|| false)
                .unwrap()
                .is_empty()
        );
        asked.borrow_mut().clear();
        pulls(&get, &cache, "h", "o/r", "topic", false, &|| false).unwrap();
        assert_eq!(asked.borrow().len(), 2);
    }
}
