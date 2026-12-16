//! A branch's pull requests on Bitbucket, Forgejo, GitCafe, TanStack Source and Cursor Origin,
//! read over each forge's API as Node's providers read them, in the GitHub query's shape.

mod forgejo;
mod limits;

#[cfg(test)]
pub(super) use forgejo::HISTORY_LOCK_STARTED;

use crate::forge_urls::{Forge, change_request_url};
use crate::serve::issues::{forgejo as forgejo_issues, gitcafe, gitlab, tanstack};
use chrono::{DateTime, SecondsFormat};
use limits::{Refused, Session, Throttle};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::OnceLock,
    time::Duration,
};
use url::Url;

/// Node asks every one of these for twenty.
pub(super) const PAGE: usize = 20;
/// The most pages of GitCafe's list walked.
const PAGES: usize = 10;
const BODY_LIMIT: u64 = 8 * 1024 * 1024;

/// One GET below the forge's API root, answered with its JSON.
type Get<'a> = dyn Fn(&str) -> Result<Value, String> + 'a;

static SETTINGS: OnceLock<PathBuf> = OnceLock::new();
static BITBUCKET: Throttle = Throttle::new();
static ORIGIN: Session = Session::new();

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
    // Node asks for one open row, which can be a fork's branch of the same name.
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
    get: &(dyn Fn(&str, &dyn Fn() -> bool) -> Result<Value, String> + Sync),
    host: &str,
    repository: &str,
    branch: &str,
    open: bool,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Vec<Value>, String> {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.append_pair("head", branch);
    if open {
        query.append_pair("state", "open");
    }
    let page = get(
        &format!("/repos/{repository}/pulls?{}", query.finish()),
        cancelled,
    )?;
    if !page["items"].is_array() {
        return Err("TanStack Source returned an invalid list.".into());
    }
    let numbers: Vec<u64> = rows(&page["items"])
        .filter(|pr| pr["head"].as_str().map(head_branch_name) == Some(branch))
        .filter_map(|pr| pr["number"].as_u64())
        .take(PAGE)
        .collect();
    let mut found = Vec::new();
    for four in numbers.chunks(4) {
        let failure = OnceLock::new();
        let interrupted = || cancelled() || failure.get().is_some();
        let read: Vec<_> = std::thread::scope(|scope| {
            let (failure, interrupted) = (&failure, &interrupted);
            let reading: Vec<_> = four
                .iter()
                .map(|number| {
                    scope.spawn(move || {
                        let result =
                            get(&format!("/repos/{repository}/pulls/{number}"), interrupted);
                        if let Err(error) = &result {
                            let _ = failure.set(error.clone());
                        }
                        result
                    })
                })
                .collect();
            reading
                .into_iter()
                .map(|one| {
                    one.join()
                        .unwrap_or_else(|_| Err("Could not read the pull request.".into()))
                })
                .collect()
        });
        if let Some(error) = failure.into_inner() {
            return Err(error);
        }
        for (&number, pr) in four.iter().zip(read) {
            let pr = pr?;
            let head = head_branch_name(pr["head"].as_str().unwrap_or(""));
            let source = pr["headRepo"].as_str().unwrap_or(repository);
            // A pull request synced from a GitHub fork names its head only by its pull ref.
            let cross = !source.eq_ignore_ascii_case(repository) || head.starts_with("refs/");
            let updated = pr["mergedAt"]
                .as_i64()
                .or_else(|| pr["createdAt"].as_i64())
                .and_then(DateTime::from_timestamp_millis)
                .map(|at| at.to_rfc3339_opts(SecondsFormat::Millis, true));
            found.push(json!({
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
            }));
        }
    }
    Ok(found)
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
fn fetch(
    base: &str,
    authorization: &str,
    path: &str,
    cancelled: &dyn Fn() -> bool,
) -> Result<Value, Refused> {
    let unsent = |detail: &str| Refused {
        detail: detail.to_owned(),
        ..Refused::default()
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| unsent(&e.to_string()))?;
    let result = runtime.block_on(async {
        let client = reqwest::Client::builder()
            .tls_backend_preconfigured(
                rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
                    rustls::crypto::ring::default_provider(),
                ))
                .with_safe_default_protocol_versions()
                .map_err(|e| e.to_string())?
                .with_root_certificates(rustls::RootCertStore::from_iter(
                    webpki_roots::TLS_SERVER_ROOTS.iter().cloned(),
                ))
                .with_no_client_auth(),
            )
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| e.to_string())?;
        let read = async {
            let base = Url::parse(base).map_err(|_| "Invalid API address.".to_owned())?;
            let prefix = base.path().trim_end_matches('/');
            let below = format!("{prefix}/");
            let mut url = Url::parse(&format!(
                "{}{prefix}{path}",
                base.origin().ascii_serialization()
            ))
            .map_err(|_| "Invalid API address.".to_owned())?;
            for hop in 0..=3 {
                let mut response = client
                    .get(url.clone())
                    .header("Authorization", authorization)
                    .header("Accept", "application/json")
                    .header("User-Agent", "t3code")
                    .send()
                    .await
                    .map_err(|e| e.to_string())?;
                let status = response.status().as_u16();
                if hop < 3 && matches!(status, 301..=303 | 307 | 308) {
                    let next = response
                        .headers()
                        .get("location")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| url.join(v).ok())
                        .filter(|next| {
                            next.origin() == url.origin()
                                && next.username().is_empty()
                                && next.password().is_none()
                                && next.path().starts_with(&below)
                        });
                    if let Some(next) = next {
                        url = next;
                        continue;
                    }
                }
                let retry_after = response
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                if !(200..300).contains(&status) {
                    return Ok(Err(Refused {
                        status,
                        retry_after,
                        detail: format!("The forge answered HTTP {status}."),
                    }));
                }
                if response
                    .content_length()
                    .is_some_and(|size| size > BODY_LIMIT)
                {
                    return Err("The forge's reply exceeded 8 MiB.".into());
                }
                let mut bytes = Vec::new();
                while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
                    if chunk.len() > BODY_LIMIT as usize - bytes.len() {
                        return Err("The forge's reply exceeded 8 MiB.".into());
                    }
                    bytes.extend_from_slice(&chunk);
                }
                let text = String::from_utf8(bytes)
                    .map_err(|_| "Could not read the forge's reply.".to_owned())?;
                return Ok(json_of(&text).map_err(|detail| Refused {
                    status,
                    retry_after: None,
                    detail,
                }));
            }
            unreachable!()
        };
        tokio::pin!(read);
        loop {
            if cancelled() {
                return Err("git command canceled".to_owned());
            }
            tokio::select! {
                result = &mut read => return result,
                _ = tokio::time::sleep(Duration::from_millis(10)) => {}
            }
        }
    });
    // shortcut: OS DNS work can outlive cancellation; use async DNS if resolver teardown must be awaited.
    runtime.shutdown_timeout(Duration::from_millis(100));
    result.map_err(|e| unsent(&e))?
}

/// The `origin` CLI's session token.
fn origin_token(cwd: &Path, cancelled: &dyn Fn() -> bool) -> Result<String, String> {
    let mut command = gitcafe::cli("origin");
    command
        .args(["auth", "token"])
        .current_dir(cwd)
        .env("NO_COLOR", "1");
    let output = gitlab::spawn_with_cancel(command, None, Duration::from_secs(30), cancelled)
        .map_err(|_| {
            if cancelled() {
                "git command canceled"
            } else {
                "The Cursor Origin CLI (`origin`) could not be run."
            }
        })?;
    let said = String::from_utf8_lossy(&output.stdout);
    let said = said.trim();
    if !output.status.success() || said.is_empty() {
        return Err("Not signed in to Cursor Origin. Run `origin auth login`.".into());
    }
    Ok(said.to_owned())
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
    cancelled: &(dyn Fn() -> bool + Sync),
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
            let header = header.as_deref().unwrap_or("");
            let get =
                |path: &str| BITBUCKET.run(cancelled, || fetch(&base, header, path, cancelled));
            bitbucket(&get, repository, branch, open)
        }
        "forgejo" => {
            let api = forgejo_issues::api_with_cancel(host, repository, cwd, cancelled);
            let get = |path: &str| match api(path, json!({})) {
                Ok(answer) => json_of(answer["body"].as_str().unwrap_or_default()).map(Some),
                Err(failure) if failure.reason == "not-found" => Ok(None),
                Err(failure) => Err(failure.detail),
            };
            forgejo::pulls(
                &get,
                &forgejo::CACHE,
                host,
                repository,
                branch,
                open,
                cancelled,
            )
        }
        "gitcafe" => {
            let api = gitcafe::api_with_cancel(dir, host, cancelled);
            let get = |path: &str| {
                let answer = api(path, json!({})).map_err(|failure| {
                    if cancelled() {
                        "git command canceled".into()
                    } else {
                        failure.detail
                    }
                })?;
                json_of(answer.as_str().unwrap_or_default())
            };
            gitcafe_pulls(&get, host, repository, branch, open)
        }
        "tanstack-source" => {
            let get = |path: &str, cancelled: &dyn Fn() -> bool| {
                let answer = tanstack::get_with_cancel(dir, host, path, cancelled)
                    .map_err(|failure| failure.detail)?;
                json_of(&answer)
            };
            tanstack_pulls(&get, host, repository, branch, open, cancelled)
        }
        _ => {
            let get = |path: &str| {
                ORIGIN.get(&|| origin_token(cwd, cancelled), cancelled, |token| {
                    fetch(
                        "https://api.cursor.com",
                        &format!("Bearer {token}"),
                        path,
                        cancelled,
                    )
                })
            };
            origin_pulls(&get, repository, branch, open)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn http_preserves_auth_redirect_boundary_retry_and_body_limit() {
        use std::io::{Read, Write};
        for outside in [false, true] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let base = format!("http://{}/api", listener.local_addr().unwrap());
            let server = std::thread::spawn(move || {
                for hop in 0..if outside { 1 } else { 2 } {
                    let (mut socket, _) = listener.accept().unwrap();
                    socket
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    let mut request = Vec::new();
                    while !request.ends_with(b"\r\n\r\n") {
                        let mut byte = [0];
                        socket.read_exact(&mut byte).unwrap();
                        request.push(byte[0]);
                    }
                    let request = String::from_utf8(request).unwrap().to_ascii_lowercase();
                    assert!(request.contains("authorization: bearer fixture\r\n"));
                    if hop == 0 {
                        write!(socket, "HTTP/1.1 307 Temporary Redirect\r\nLocation: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", if outside { "/other" } else { "/api/next" }).unwrap();
                    } else {
                        socket.write_all(b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 37\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                    }
                }
            });
            let error = fetch(&base, "Bearer fixture", "/read", &|| false).unwrap_err();
            server.join().unwrap();
            assert_eq!(error.status, if outside { 307 } else { 429 });
            assert_eq!(
                error.retry_after.as_deref(),
                if outside { None } else { Some("37") }
            );
        }
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                socket.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                BODY_LIMIT + 1
            )
            .unwrap();
        });
        assert_eq!(
            fetch(&base, "", "/read", &|| false).unwrap_err().detail,
            "The forge's reply exceeded 8 MiB."
        );
        server.join().unwrap();
    }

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
    fn bitbucket_finds_its_open_pull_request_behind_a_forks() {
        let get = |path: &str| {
            let length = path.split("pagelen=").nth(1).unwrap();
            let length: usize = length.split('&').next().unwrap().parse().unwrap();
            // A fork's branch of the same name, updated last.
            let values: Vec<_> = [2, 1]
                .iter()
                .take(length)
                .map(|id| json!({"id":id}))
                .collect();
            Ok(json!({ "values": values }))
        };
        let found = bitbucket(&get, "ws/app", "topic", true).unwrap();
        assert_eq!(found.len(), 2);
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
        let asked = std::sync::Mutex::new(Vec::new());
        let get = |path: &str, _: &dyn Fn() -> bool| {
            asked.lock().unwrap().push(path.to_owned());
            Ok(if path.contains('?') {
                json!({"items":[{"number":6,"head":"me:topic"}],"next":null})
            } else {
                json!({"number":6,"title":"t","state":"merged","head":"refs/heads/topic",
                    "base":"main","headRepo":null,"mergedAt":1000,"createdAt":0})
            })
        };
        let found =
            tanstack_pulls(&get, "source.tanstack.com", "o/r", "topic", true, &|| false).unwrap();
        assert_eq!(found[0]["headRefName"], "topic");
        assert_eq!(found[0]["updatedAt"], "1970-01-01T00:00:01.000Z");
        assert_eq!(found[0]["isCrossRepository"], false);
        assert_eq!(
            asked.lock().unwrap()[0],
            "/repos/o/r/pulls?head=topic&state=open"
        );
    }

    #[test]
    fn tanstack_reads_matches_four_at_once() {
        let reading = std::sync::Mutex::new((0, 0));
        let joined = std::sync::Condvar::new();
        let get = |path: &str, _: &dyn Fn() -> bool| {
            if path.contains('?') {
                let items: Vec<Value> = (1..=8)
                    .map(|n| json!({"number":n,"head":"topic"}))
                    .collect();
                return Ok(json!({ "items": items }));
            }
            // Holds each read until four have been out together, or gives up.
            let mut held = reading.lock().unwrap();
            held.0 += 1;
            held.1 = held.1.max(held.0);
            joined.notify_all();
            let (mut held, _) = joined
                .wait_timeout_while(held, Duration::from_secs(1), |held| held.1 < 4)
                .unwrap();
            held.0 -= 1;
            let number: u64 = path.rsplit('/').next().unwrap().parse().unwrap();
            Ok(json!({"number":number,"head":"topic","state":"open"}))
        };
        let found =
            tanstack_pulls(&get, "source.tanstack.com", "o/r", "topic", true, &|| false).unwrap();
        let numbers: Vec<_> = found
            .iter()
            .filter_map(|pr| pr["number"].as_u64())
            .collect();
        assert_eq!(numbers, [1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(reading.lock().unwrap().1, 4);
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
