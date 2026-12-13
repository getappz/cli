//! A branch's pull requests on Bitbucket, Forgejo, GitCafe, TanStack Source and Cursor Origin,
//! read over each forge's API as Node's providers read them, in the GitHub query's shape.

use crate::forge_urls::{Forge, change_request_url};
use crate::serve::issues::{forgejo, gitcafe, gitlab, tanstack};
use chrono::{DateTime, SecondsFormat};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::{Value, json};
use std::{
    io::Read,
    path::{Path, PathBuf},
    sync::OnceLock,
    time::Duration,
};
use url::Url;

/// Node asks every one of these for twenty.
pub(super) const PAGE: usize = 20;
/// The most pages read where a forge's list has to be walked.
const PAGES: usize = 10;
const BODY_LIMIT: u64 = 8 * 1024 * 1024;

/// One GET below the forge's API root, answered with its JSON.
type Get<'a> = dyn Fn(&str) -> Result<Value, String> + 'a;

static SETTINGS: OnceLock<PathBuf> = OnceLock::new();

/// The state directory whose saved host tokens the lookups use.
pub(super) fn configure(dir: &Path) {
    let _ = SETTINGS.set(dir.to_path_buf());
}

fn encode(value: &str) -> String {
    utf8_percent_encode(value, NON_ALPHANUMERIC).to_string()
}

fn path_of(repository: &str) -> String {
    repository
        .split('/')
        .map(encode)
        .collect::<Vec<_>>()
        .join("/")
}

fn rows(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn owner_of(repository: &Value) -> Option<&str> {
    repository.as_str()?.split('/').next()
}

fn state(merged: bool, closed: bool) -> &'static str {
    match (merged, closed) {
        (true, _) => "MERGED",
        (_, true) => "CLOSED",
        _ => "OPEN",
    }
}

fn bitbucket(get: &Get, repository: &str, branch: &str, open: bool) -> Result<Vec<Value>, String> {
    let states: &[&str] = if open {
        &["OPEN"]
    } else {
        &["OPEN", "MERGED", "DECLINED", "SUPERSEDED"]
    };
    let any = states
        .iter()
        .map(|state| format!("state = \"{state}\""))
        .collect::<Vec<_>>()
        .join(" OR ");
    let any = if states.len() > 1 {
        format!("({any})")
    } else {
        any
    };
    let branch = branch.replace('"', "\\\"");
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.append_pair("pagelen", &PAGE.to_string());
    query.append_pair("sort", "-updated_on");
    query.append_pair("q", &format!("source.branch.name = \"{branch}\" AND {any}"));
    for state in states {
        query.append_pair("state", state);
    }
    let path = format!(
        "/repositories/{}/pullrequests?{}",
        path_of(repository),
        query.finish()
    );
    let listed = get(&path)?;
    if !listed["values"].is_array() {
        return Err("Bitbucket returned an invalid list.".into());
    }
    Ok(rows(&listed["values"])
        .map(|pr| {
            let named = pr["state"]
                .as_str()
                .unwrap_or("")
                .trim()
                .to_ascii_uppercase();
            let source = &pr["source"]["repository"];
            let full = &source["full_name"];
            let base = &pr["destination"]["repository"]["full_name"];
            let cross = (full.is_string() && base.is_string() && full != base).then_some(true);
            json!({
                "number": pr["id"],
                "title": pr["title"],
                "url": pr["links"]["html"]["href"],
                "baseRefName": pr["destination"]["branch"]["name"],
                "headRefName": pr["source"]["branch"]["name"],
                "headRefOid": pr["source"]["commit"]["hash"],
                "state": state(
                    named == "MERGED",
                    matches!(named.as_str(), "DECLINED" | "SUPERSEDED"),
                ),
                "isDraft": pr["draft"],
                "updatedAt": pr["updated_on"],
                "isCrossRepository": cross,
                "headRepository": { "nameWithOwner": full },
                "headRepositoryOwner": {
                    "login": source["workspace"]["slug"].as_str().or_else(|| owner_of(full)),
                },
            })
        })
        .collect())
}

/// Forgejo and Gitea. A server that ignores `head` is read page by page, newest first.
fn forgejo_pulls(
    get: &Get,
    repository: &str,
    branch: &str,
    open: bool,
) -> Result<Vec<Value>, String> {
    let wanted = if open { "open" } else { "all" };
    let mut found = Vec::new();
    for page in 1..=PAGES {
        let listed = get(&format!(
            "repos/{}/pulls?state={wanted}&head={}&sort=recentupdate&limit=50&page={page}",
            path_of(repository),
            encode(branch),
        ))?;
        let Some(items) = listed.as_array() else {
            return Err("Forgejo returned an invalid list.".into());
        };
        for pr in items {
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
            if name != branch {
                continue;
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
            found.push(json!({
                "number": pr["number"],
                "title": title,
                "url": pr["html_url"],
                "baseRefName": pr["base"]["ref"],
                "headRefName": name,
                "headRefOid": head["sha"],
                "state": state(pr["merged"] == true, pr["state"] == "closed"),
                "isDraft": pr["draft"].as_bool().unwrap_or_else(|| wip("[WIP]") || wip("WIP:")),
                "updatedAt": pr["updated_at"],
                "isCrossRepository": cross,
                "headRepository": { "nameWithOwner": full },
                "headRepositoryOwner": { "login": head["repo"]["owner"]["login"] },
            }));
        }
        if items.is_empty() || found.len() >= PAGE {
            break;
        }
    }
    found.truncate(PAGE);
    Ok(found)
}

/// A list row names no fork repository, so each match is read in full.
fn gitcafe_pulls(
    get: &Get,
    host: &str,
    repository: &str,
    branch: &str,
    open: bool,
) -> Result<Vec<Value>, String> {
    let mut found = Vec::new();
    let mut after: Option<String> = None;
    for _ in 0..PAGES {
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        query.append_pair("sourceBranches", &json!([branch]).to_string());
        query.append_pair("limit", &PAGE.to_string());
        query.append_pair("sort", "newest");
        if open {
            query.append_pair("state", "open");
        }
        if let Some(after) = &after {
            query.append_pair("after", after);
        }
        let page = get(&format!("/repos/{repository}/pulls?{}", query.finish()))?;
        let Some(items) = page["items"].as_array() else {
            return Err("GitCafe returned an invalid list.".into());
        };
        for listed in items {
            if listed["sourceBranch"] != branch || found.len() >= PAGE {
                continue;
            }
            let Some(number) = listed["number"].as_u64() else {
                continue;
            };
            let pr = get(&format!("/repos/{repository}/pulls/{number}"))?;
            let source = &pr["sourceRepo"];
            let head = match (source["owner"].as_str(), source["name"].as_str()) {
                (Some(owner), Some(name)) => format!("{owner}/{name}"),
                _ => repository.to_owned(),
            };
            found.push(json!({
                "number": pr["number"],
                "title": pr["title"],
                "url": change_request_url(Forge::GitCafe, host, repository, number, None),
                "baseRefName": pr["targetBranch"],
                "headRefName": pr["sourceBranch"],
                "headRefOid": pr["headOid"],
                "state": state(pr["state"] == "merged", pr["state"] == "closed"),
                "isDraft": pr["draft"],
                "updatedAt": pr["updatedAt"],
                "isCrossRepository": !source.is_null(),
                "headRepository": { "nameWithOwner": head },
                "headRepositoryOwner": { "login": head.split('/').next() },
            }));
        }
        let next = page["next"].as_str().map(str::to_owned);
        if items.is_empty() || found.len() >= PAGE || next.is_none() || next == after {
            break;
        }
        after = next;
    }
    Ok(found)
}

/// `refs/heads/x` and `owner:x` both name the branch `x`.
fn head_branch_name(head: &str) -> &str {
    let head = head.strip_prefix("refs/heads/").unwrap_or(head);
    match head.split_once(':') {
        Some((owner, branch)) if !owner.is_empty() && !owner.contains('/') => branch,
        _ => head,
    }
}

fn tanstack_pulls(
    get: &Get,
    host: &str,
    repository: &str,
    branch: &str,
    open: bool,
) -> Result<Vec<Value>, String> {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.append_pair("head", branch);
    if open {
        query.append_pair("state", "open");
    }
    let page = get(&format!("/repos/{repository}/pulls?{}", query.finish()))?;
    if !page["items"].is_array() {
        return Err("TanStack Source returned an invalid list.".into());
    }
    rows(&page["items"])
        .filter(|pr| pr["head"].as_str().map(head_branch_name) == Some(branch))
        .filter_map(|pr| pr["number"].as_u64())
        .take(PAGE)
        .map(|number| {
            let pr = get(&format!("/repos/{repository}/pulls/{number}"))?;
            let head = head_branch_name(pr["head"].as_str().unwrap_or(""));
            let source = pr["headRepo"].as_str().unwrap_or(repository);
            // A pull request synced from a GitHub fork names its head only by its pull ref.
            let cross = !source.eq_ignore_ascii_case(repository) || head.starts_with("refs/");
            let updated = pr["mergedAt"]
                .as_i64()
                .or_else(|| pr["createdAt"].as_i64())
                .and_then(DateTime::from_timestamp_millis)
                .map(|at| at.to_rfc3339_opts(SecondsFormat::Millis, true));
            Ok(json!({
                "number": pr["number"],
                "title": pr["title"],
                "url": change_request_url(Forge::TanStack, host, repository, number, None),
                "baseRefName": pr["base"],
                "headRefName": head,
                "headRefOid": pr["headSha"],
                "state": state(pr["state"] == "merged", pr["state"] == "closed"),
                "isDraft": pr["draft"],
                "updatedAt": updated,
                "isCrossRepository": cross,
                "headRepository": { "nameWithOwner": source },
                "headRepositoryOwner": { "login": source.split('/').next() },
            }))
        })
        .collect()
}

fn origin_pulls(
    get: &Get,
    repository: &str,
    branch: &str,
    open: bool,
) -> Result<Vec<Value>, String> {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.append_pair("head", branch);
    query.append_pair("state", if open { "open" } else { "all" });
    query.append_pair("pageSize", &PAGE.to_string());
    query.append_pair("sortBy", "updated");
    let page = get(&format!(
        "/v1/origin/repos/{}/pulls?{}",
        path_of(repository),
        query.finish()
    ))?;
    Ok(rows(&page["pullRequests"])
        .map(|pr| {
            let merged = pr["merged"] == true
                || pr["mergedAt"].as_str().is_some_and(|at| !at.is_empty())
                || pr["state"] == "merged";
            json!({
                "number": pr["number"],
                "title": pr["title"],
                "url": pr["webUrl"],
                "baseRefName": pr["base"]["ref"],
                "headRefName": pr["head"]["ref"],
                "headRefOid": pr["head"]["sha"],
                "state": state(merged, pr["state"] == "closed"),
                "isDraft": pr["draft"],
                "updatedAt": pr["updatedAt"],
            })
        })
        .collect())
}

fn json_of(text: &str) -> Result<Value, String> {
    serde_json::from_str(text).map_err(|_| "The forge returned an unreadable reply.".into())
}

/// A GET with `authorization`, following redirects only within the API it was sent to.
fn fetch(base: &str, authorization: &str, path: &str) -> Result<Value, String> {
    let url = Url::parse(base).map_err(|_| "Invalid API address.")?;
    let origin = url.origin().ascii_serialization();
    let prefix = url.path().trim_end_matches('/');
    let response = gitcafe::exchange(&origin, prefix, authorization, "GET", path, None)
        .ok_or("Could not reach the forge.")?;
    let status = response.status();
    if !(200..300).contains(&status) {
        return Err(format!("The forge answered HTTP {status}."));
    }
    let mut text = String::new();
    response
        .into_reader()
        .take(BODY_LIMIT)
        .read_to_string(&mut text)
        .map_err(|_| "Could not read the forge's reply.")?;
    json_of(&text)
}

/// The `origin` CLI's session, as a header.
fn origin_session(cwd: &Path) -> Result<String, String> {
    let mut command = gitcafe::cli("origin");
    command
        .args(["auth", "token"])
        .current_dir(cwd)
        .env("NO_COLOR", "1");
    let output = gitlab::spawn(command, None, Duration::from_secs(30))
        .map_err(|_| "The Cursor Origin CLI (`origin`) could not be run.")?;
    let said = String::from_utf8_lossy(&output.stdout);
    let said = said.trim();
    if !output.status.success() || said.is_empty() {
        return Err("Not signed in to Cursor Origin. Run `origin auth login`.".into());
    }
    Ok(format!("Bearer {said}"))
}

/// Whether Node has a provider for this forge's remote here.
pub(super) fn serves(forge: &str, host: &str) -> bool {
    match forge {
        "forgejo" | "gitcafe" | "cursor-origin" => true,
        "tanstack-source" => crate::serve::desktop_providers::tanstack_source_enabled(),
        // Server and Data Center use another API; a custom Cloud endpoint must be explicit.
        "bitbucket" => {
            std::env::var_os("T3CODE_BITBUCKET_API_BASE_URL").is_some()
                || host == "bitbucket.org"
                || host.ends_with(".bitbucket.org")
        }
        _ => false,
    }
}

/// The pull requests on `branch` in the repository `host/repository`, open ones only if `open`.
pub(super) fn list(
    cwd: &Path,
    forge: &str,
    host: &str,
    repository: &str,
    branch: &str,
    open: bool,
) -> Result<Vec<Value>, String> {
    let saved = SETTINGS.get();
    let dir = saved.map_or(cwd, PathBuf::as_path);
    match forge {
        "bitbucket" => {
            let settings = saved.map_or(Value::Null, |dir| {
                crate::serve::desktop_providers::host_settings(dir)["bitbucket"].take()
            });
            let base = std::env::var("T3CODE_BITBUCKET_API_BASE_URL")
                .unwrap_or_else(|_| "https://api.bitbucket.org/2.0".into());
            let header = crate::serve::desktop_providers::bitbucket_authorization(&settings);
            let get = |path: &str| fetch(&base, header.as_deref().unwrap_or(""), path);
            bitbucket(&get, repository, branch, open)
        }
        "forgejo" => {
            let api = forgejo::api(host, repository, cwd);
            let get = |path: &str| {
                let answer = api(path, json!({})).map_err(|failure| failure.detail)?;
                json_of(answer["body"].as_str().unwrap_or_default())
            };
            forgejo_pulls(&get, repository, branch, open)
        }
        "gitcafe" => {
            let api = gitcafe::api(dir, host);
            let get = |path: &str| {
                let answer = api(path, json!({})).map_err(|failure| failure.detail)?;
                json_of(answer.as_str().unwrap_or_default())
            };
            gitcafe_pulls(&get, host, repository, branch, open)
        }
        "tanstack-source" => {
            let api = tanstack::api(dir, host);
            let get = |path: &str| {
                let answer = api(path, json!({})).map_err(|failure| failure.detail)?;
                json_of(answer.as_str().unwrap_or_default())
            };
            tanstack_pulls(&get, host, repository, branch, open)
        }
        _ => {
            let header = origin_session(cwd)?;
            let get = |path: &str| fetch("https://api.cursor.com", &header, path);
            origin_pulls(&get, repository, branch, open)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn fake<'a>(
        asked: &'a RefCell<Vec<String>>,
        answer: impl Fn(&str) -> Value + 'a,
    ) -> impl Fn(&str) -> Result<Value, String> + 'a {
        move |path| {
            asked.borrow_mut().push(path.to_owned());
            Ok(answer(path))
        }
    }

    #[test]
    fn bitbucket_names_a_fork_head() {
        let asked = RefCell::new(Vec::new());
        let get = fake(&asked, |_| {
            json!({"values":[{"id":3,"title":"t","state":"SUPERSEDED",
                "links":{"html":{"href":"u"}},
                "source":{"branch":{"name":"a/b"},"commit":{"hash":"abc"},
                    "repository":{"full_name":"me/app"}},
                "destination":{"branch":{"name":"main"},"repository":{"full_name":"ws/app"}}}]})
        });
        let found = bitbucket(&get, "ws/app", "a/b", true).unwrap();
        assert_eq!(found[0]["state"], "CLOSED");
        assert_eq!(found[0]["isCrossRepository"], true);
        assert_eq!(found[0]["headRepositoryOwner"]["login"], "me");
        assert_eq!(
            asked.borrow()[0],
            "/repositories/ws/app/pullrequests?pagelen=20&sort=-updated_on\
             &q=source.branch.name+%3D+%22a%2Fb%22+AND+state+%3D+%22OPEN%22&state=OPEN"
        );
    }

    #[test]
    fn forgejo_reads_on_past_heads_the_server_did_not_filter() {
        let asked = RefCell::new(Vec::new());
        let get = fake(&asked, |path| {
            let pull = |number: u64, reference: &str| {
                json!({"number":number,"title":"WIP: t","state":"closed","merged":true,
                    "head":{"ref":reference,"label":"topic","repo":{"full_name":"o/r"}},
                    "base":{"ref":"main","repo":{"full_name":"O/r"}}})
            };
            match path.rsplit('=').next() {
                Some("1") => json!([pull(1, "other")]),
                Some("2") => json!([pull(2, "refs/pull/2/head")]),
                _ => json!([]),
            }
        });
        let found = forgejo_pulls(&get, "o/r", "topic", false).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0]["headRefName"], "topic");
        assert_eq!(found[0]["state"], "MERGED");
        assert_eq!(found[0]["isDraft"], true);
        assert_eq!(found[0]["isCrossRepository"], false);
        assert_eq!(asked.borrow().len(), 3);
    }

    #[test]
    fn gitcafe_reads_each_match_in_full() {
        let asked = RefCell::new(Vec::new());
        let get = fake(&asked, |path| {
            if path.contains('?') {
                json!({"items":[{"number":4,"sourceBranch":"topic"},
                    {"number":5,"sourceBranch":"other"}],"next":null})
            } else {
                json!({"number":4,"title":"t","state":"open","sourceBranch":"topic",
                    "targetBranch":"main","sourceRepo":{"owner":"me","name":"r"}})
            }
        });
        let found = gitcafe_pulls(&get, "git.cafe", "o/r", "topic", false).unwrap();
        assert_eq!(found[0]["url"], "https://git.cafe/o/r/pulls/4");
        assert_eq!(found[0]["headRepository"]["nameWithOwner"], "me/r");
        assert_eq!(found[0]["isCrossRepository"], true);
        assert_eq!(asked.borrow().len(), 2);
    }

    #[test]
    fn tanstack_reads_the_head_out_of_each_spelling() {
        let asked = RefCell::new(Vec::new());
        let get = fake(&asked, |path| {
            if path.contains('?') {
                json!({"items":[{"number":6,"head":"me:topic"}],"next":null})
            } else {
                json!({"number":6,"title":"t","state":"merged","head":"refs/heads/topic",
                    "base":"main","headRepo":null,"mergedAt":1000,"createdAt":0})
            }
        });
        let found = tanstack_pulls(&get, "source.tanstack.com", "o/r", "topic", true).unwrap();
        assert_eq!(found[0]["headRefName"], "topic");
        assert_eq!(found[0]["updatedAt"], "1970-01-01T00:00:01.000Z");
        assert_eq!(found[0]["isCrossRepository"], false);
        assert_eq!(asked.borrow()[0], "/repos/o/r/pulls?head=topic&state=open");
    }

    #[test]
    fn origin_reads_a_merge_from_its_time() {
        let asked = RefCell::new(Vec::new());
        let get = fake(&asked, |_| {
            json!({"pullRequests":[{"number":7,"title":"t","webUrl":"u","state":"closed",
                "mergedAt":"2026-01-01T00:00:00Z","head":{"ref":"topic"},"base":{"ref":"main"}}]})
        });
        let found = origin_pulls(&get, "o/r", "topic", false).unwrap();
        assert_eq!(found[0]["state"], "MERGED");
        assert_eq!(
            asked.borrow()[0],
            "/v1/origin/repos/o/r/pulls?head=topic&state=all&pageSize=20&sortBy=updated"
        );
    }
}
