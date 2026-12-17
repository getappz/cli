//! GitCafe's issues over its REST API, read-only, as `packages/source-control-gitcafe`'s
//! `GitCafeIssueTracker`, `GitCafeApi` and `GitCafeCredentials` read them.
use super::gitlab::spawn_read_with_input;
use super::linear::{Api as Call, Failure};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};
use url::Url;

pub(crate) const TRACKER: &str = "gitcafe";
const HOSTS: [&str; 2] = ["git.cafe", "staging.git.cafe"];
const PAGE_SIZE: u64 = 100;
const MAX_COMMENT_PAGES: u32 = 30;
const MAX_LABEL_PAGES: u32 = 10;
pub(super) const BODY_LIMIT: u64 = 8_000_000;
const TIMEOUT: Duration = Duration::from_secs(30);
const TOKEN_TTL: Duration = Duration::from_secs(300);

// Only the isolated lookup test installs an agent; production has no routing or trust override.
#[cfg(test)]
pub(in crate::serve) static FIXTURE_AGENT: std::sync::OnceLock<ureq::Agent> =
    std::sync::OnceLock::new();

#[cfg(test)]
pub(in crate::serve) static FIXTURE_CLIENT: std::sync::OnceLock<reqwest::Client> =
    std::sync::OnceLock::new();

pub(crate) fn capabilities() -> Value {
    json!({"create":false,"edit":false,"comment":false,"labels":false,"assignees":false,
        "reactions":false,"templates":false,"linkedPullRequests":false,"events":false,
        "search":true})
}

fn failure(reason: &'static str, detail: impl Into<String>) -> Failure {
    Failure {
        reason,
        detail: detail.into(),
        retry_at: None,
    }
}

fn refused(detail: impl Into<String>) -> Failure {
    failure("failed", detail)
}

fn unreadable() -> Failure {
    refused("GitCafe returned an unreadable response.")
}

/// Tokens by host: from the CLI, kept briefly so a detail does not ask `cafe` for each read.
static TOKENS: LazyLock<Mutex<HashMap<String, (String, Instant)>>> = LazyLock::new(Mutex::default);

fn tokens() -> std::sync::MutexGuard<'static, HashMap<String, (String, Instant)>> {
    TOKENS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `CAFE_TOKEN` belongs to `CAFE_HOST` (default git.cafe), whatever the remote says.
fn environment_token(host: &str, configured: Option<&str>, token: Option<&str>) -> Option<String> {
    let configured = configured.map(str::trim).filter(|s| !s.is_empty());
    let named = match configured {
        Some(value) if value.contains("://") => Url::parse(value).ok()?,
        value => Url::parse(&format!("https://{}", value.unwrap_or("git.cafe"))).ok()?,
    };
    // A port names another server, as Node's `URL.host` compares it.
    (named.port().is_none() && named.host_str() == Some(host))
        .then(|| token.map(str::trim).filter(|s| !s.is_empty()))
        .flatten()
        .map(str::to_owned)
}

/// The token saved in settings, which is git.cafe's alone.
fn settings_token(dir: &Path, host: &str) -> Result<Option<String>, Failure> {
    if host != "git.cafe" {
        return Ok(None);
    }
    let hosts = crate::serve::desktop_providers::host_settings(dir);
    match &hosts["gitcafe"]["token"] {
        Value::Object(_) => Err(failure(
            "unauthenticated",
            "The GitCafe token in Settings names a secret this server cannot read.",
        )),
        token => Ok(token.as_str().filter(|s| !s.is_empty()).map(str::to_owned)),
    }
}

/// Finds a `.cmd` shim as Node does; `Command` alone only finds `.exe` on Windows.
pub(in crate::serve) fn cli(program: &str) -> Command {
    let found = crate::provider_status::antigravity_command_candidates(program);
    found
        .first()
        .map_or_else(|| Command::new(program), Command::new)
}

/// cafe has no auth-token command; its credential helper keeps tokens out of argv and logs.
fn cli_token(program: &str, host: &str, cancelled: &dyn Fn() -> bool) -> Result<String, Failure> {
    let mut command = cli(program);
    let api = format!("https://{host}/api");
    command
        .args(["auth", "http", "credential", "--host", &api, "get"])
        .env("CAFE_NO_UPDATE_CHECK", "1");
    let input = format!("protocol=https\nhost={host}\n\n");
    let output = spawn_read_with_input(command, Some(&input), Duration::from_secs(10), cancelled).map_err(|missing| {
        if missing {
            failure(
                "missing-tool",
                format!(
                    "No GitCafe credential for {host}: set CAFE_TOKEN, or install the GitCafe CLI and run `cafe auth login`."
                ),
            )
        } else {
            refused(format!(
                "The GitCafe CLI could not hand over a credential for {host}. Check `cafe auth status` on the server."
            ))
        }
    })?;
    output
        .status
        .success()
        .then(|| password(&String::from_utf8_lossy(&output.stdout)))
        .flatten()
        .ok_or_else(|| {
            failure(
                "unauthenticated",
                format!("No GitCafe credential for {host}: run `cafe auth login --host {api}`."),
            )
        })
}

fn password(output: &str) -> Option<String> {
    output
        .lines()
        .find_map(|line| line.strip_prefix("password="))
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
}

fn token(dir: &Path, host: &str, cancelled: &dyn Fn() -> bool) -> Result<String, Failure> {
    let env = |name: &str| std::env::var(name).ok();
    token_from(dir, host, &env, &|| cli_token("cafe", host, cancelled))
}

fn token_from(
    dir: &Path,
    host: &str,
    env: &dyn Fn(&str) -> Option<String>,
    ask: &dyn Fn() -> Result<String, Failure>,
) -> Result<String, Failure> {
    if let Some(saved) = settings_token(dir, host)? {
        return Ok(saved);
    }
    if let Some(found) = environment_token(
        host,
        env("CAFE_HOST").as_deref(),
        env("CAFE_TOKEN").as_deref(),
    ) {
        return Ok(found);
    }
    if let Some((found, at)) = tokens().get(host)
        && at.elapsed() < TOKEN_TTL
    {
        return Ok(found.clone());
    }
    let found = ask()?;
    tokens().insert(host.to_owned(), (found.clone(), Instant::now()));
    Ok(found)
}

/// A bearer request for `{origin}{prefix}{path}`, following redirects only within that API, so
/// the token never leaves it. `None` when the server could not be reached.
pub(in crate::serve) fn exchange(
    origin: &str,
    prefix: &str,
    authorization: &str,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> Option<ureq::Response> {
    let agent = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(TIMEOUT)
        .build();
    #[cfg(test)]
    let agent = FIXTURE_AGENT.get().cloned().unwrap_or(agent);
    let mut url = Url::parse(&format!("{origin}{prefix}{path}")).ok()?;
    let send = |url: &Url| {
        let request = agent
            .request_url(method, url)
            .set("Authorization", authorization)
            .set("Accept", "application/json")
            .set("User-Agent", "t3code");
        match body {
            Some(body) => request
                .set("Content-Type", "application/json")
                .send_string(body),
            None => request.call(),
        }
        .map_or_else(
            |error| match error {
                ureq::Error::Status(_, response) => Some(response),
                ureq::Error::Transport(_) => None,
            },
            Some,
        )
    };
    let mut response = send(&url)?;
    let below = format!("{prefix}/");
    for _ in 0..3 {
        // Only 307 and 308 keep the method and body; the others safely repeat only a read.
        let follows = match response.status() {
            307 | 308 => true,
            301..=303 => method == "GET",
            _ => false,
        };
        let next = follows
            .then(|| url.join(response.header("location")?).ok())
            .flatten()
            .filter(|next| {
                next.origin() == url.origin()
                    && next.username().is_empty()
                    && next.password().is_none()
                    && next.path().starts_with(&below)
            });
        let Some(next) = next else {
            break;
        };
        url = next;
        response = send(&url)?;
    }
    Some(response)
}

/// A problem response's own words on one line, bounded.
pub(super) fn problem_text(said: Option<&str>) -> Option<String> {
    let line = said?.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(300) {
        Some((end, _)) => Some(format!("{}…", &line[..end])),
        None => (!line.is_empty()).then_some(line),
    }
}

#[cfg(test)]
fn get(origin: &str, token: &str, path: &str) -> Result<String, Failure> {
    get_with_cancel(origin, token, path, &|| false)
}

fn get_with_cancel(
    origin: &str,
    token: &str,
    path: &str,
    cancelled: &dyn Fn() -> bool,
) -> Result<String, Failure> {
    let response = exchange_get(origin, "/api", token, path, "GitCafe", cancelled)?;
    answer(response.status, response.text)
}

pub(super) struct ReadResponse {
    pub status: u16,
    pub retry_after: Option<u64>,
    pub text: String,
}

pub(super) fn exchange_get(
    origin: &str,
    prefix: &str,
    token: &str,
    path: &str,
    forge: &str,
    cancelled: &dyn Fn() -> bool,
) -> Result<ReadResponse, Failure> {
    let unreachable = || refused(format!("Could not reach {forge}."));
    let unreadable = || refused(format!("{forge} returned an unreadable response."));
    let mut url = Url::parse(&format!("{origin}{prefix}{path}")).map_err(|_| unreachable())?;
    let below = format!("{prefix}/");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| unreachable())?;
    let result = runtime.block_on(async {
        let read = async {
            let client = reqwest::Client::builder()
                .no_proxy()
                .tls_backend_preconfigured(
                    rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
                        rustls::crypto::ring::default_provider(),
                    ))
                    .with_safe_default_protocol_versions()
                    .map_err(|_| unreachable())?
                    .with_root_certificates(rustls::RootCertStore::from_iter(
                        webpki_roots::TLS_SERVER_ROOTS.iter().cloned(),
                    ))
                    .with_no_client_auth(),
                )
                .timeout(TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|_| unreachable())?;
            #[cfg(test)]
            let client = FIXTURE_CLIENT.get().cloned().unwrap_or(client);
            for hop in 0..=3 {
                let mut response = client
                    .get(url.clone())
                    .bearer_auth(token)
                    .header("Accept", "application/json")
                    .header("User-Agent", "t3code")
                    .send()
                    .await
                    .map_err(|_| unreachable())?;
                let status = response.status().as_u16();
                if hop < 3 && matches!(status, 301 | 302 | 303 | 307 | 308) {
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
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.trim().parse().ok());
                let mut bytes = Vec::new();
                while (bytes.len() as u64) < BODY_LIMIT {
                    let Some(chunk) = response.chunk().await.map_err(|_| unreadable())? else {
                        break;
                    };
                    let count = chunk.len().min(BODY_LIMIT as usize - bytes.len());
                    bytes.extend_from_slice(&chunk[..count]);
                }
                let text = String::from_utf8(bytes).map_err(|_| unreadable())?;
                return Ok(ReadResponse {
                    status,
                    retry_after,
                    text,
                });
            }
            unreachable!()
        };
        tokio::pin!(read);
        loop {
            if cancelled() {
                return Err(refused("git command canceled"));
            }
            tokio::select! {
                result = &mut read => return result,
                _ = tokio::time::sleep(Duration::from_millis(10)) => {}
            }
        }
    });
    // shortcut: OS DNS work can outlive cancellation; use async DNS if resolver teardown must be awaited.
    runtime.shutdown_timeout(Duration::from_millis(100));
    result
}

fn answer(status: u16, text: String) -> Result<String, Failure> {
    if (200..300).contains(&status) {
        return Ok(text);
    }
    let problem: Value = serde_json::from_str(&text).unwrap_or_default();
    let said = problem["detail"].as_str().or(problem["title"].as_str());
    Err(failure(
        match status {
            401 => "unauthenticated",
            429 => "rate-limited",
            404 => "not-found",
            _ => "failed",
        },
        problem_text(said).unwrap_or_else(|| format!("GitCafe answered HTTP {status}.")),
    ))
}

pub(crate) fn api(
    dir: &Path,
    host: &str,
) -> impl Fn(&str, Value) -> Result<Value, Failure> + Sync + use<> {
    api_with_cancel(dir, host, &|| false)
}

pub(crate) fn api_with_cancel<'a>(
    dir: &Path,
    host: &str,
    cancelled: &'a (dyn Fn() -> bool + Sync),
) -> impl Fn(&str, Value) -> Result<Value, Failure> + Sync + use<'a> {
    let (dir, host) = (dir.to_path_buf(), host.to_owned());
    move |path, _| {
        // Remote URLs must not send tokens outside GitCafe's hosts.
        let host = host.to_ascii_lowercase();
        if !HOSTS.contains(&host.as_str()) {
            return Err(refused("This is not a GitCafe repository."));
        }
        let answer = get_with_cancel(
            &format!("https://{host}"),
            &token(&dir, &host, cancelled)?,
            path,
            cancelled,
        );
        // The source may hold a newer token than the one that was refused.
        if answer
            .as_ref()
            .is_err_and(|e| e.reason == "unauthenticated")
        {
            tokens().remove(&host);
        }
        answer.map(Value::String)
    }
}

/// The scope goes into a REST path on a host that holds the token.
fn repo(scope: &str) -> Result<String, Failure> {
    let word = |s: &str| {
        !matches!(s, "" | "." | "..")
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    };
    scope
        .split_once('/')
        .filter(|(owner, name)| word(owner) && word(name))
        .map(|_| format!("/repos/{scope}"))
        .ok_or_else(|| refused("This is not a GitCafe repository."))
}

fn read(api: &Call, path: &str) -> Result<Value, Failure> {
    serde_json::from_str(api(path, json!({}))?.as_str().unwrap_or_default())
        .map_err(|_| unreadable())
}

/// A page's rows and the cursor after it.
fn page(api: &Call, path: &str) -> Result<(Vec<Value>, Option<String>), Failure> {
    let mut found = read(api, path)?;
    let next = found["next"].as_str().map(str::to_owned);
    match found["items"].take() {
        Value::Array(items) => Ok((items, next)),
        _ => Err(unreadable()),
    }
}

fn actor(actor: &Value, host: &str) -> Value {
    let local = actor["kind"] == "local";
    let login = match actor["kind"].as_str() {
        Some("local") => actor["handle"].as_str(),
        Some("github") => actor["login"].as_str(),
        _ => None,
    };
    let Some(login) = login else {
        return Value::Null;
    };
    // GitCafe serves its own avatars by path, so a relative one is read against the host.
    let avatar = actor["avatarUrl"].as_str().and_then(|value| {
        let base = Url::parse(&format!("https://{host}")).ok()?;
        Some(base.join(value).ok()?.to_string())
    });
    let mut found = json!({"login":login,"avatarUrl":avatar,
        "name":if local { actor["displayName"].clone() } else { Value::Null }});
    if (local && actor["bot"] == true) || (!local && actor["accountType"] == "bot") {
        found["isBot"] = true.into();
    }
    found
}

fn summary(issue: &Value, host: &str, scope: &str) -> Result<Value, Failure> {
    let number = issue["number"].as_u64().ok_or_else(unreadable)?;
    let required = |key: &str| issue[key].as_str().ok_or_else(unreadable);
    let kind = required("stateType")?;
    let mut letters = kind.chars();
    let name: String = letters
        .next()
        .into_iter()
        .flat_map(char::to_uppercase)
        .chain(letters)
        .collect();
    let state = if issue["closedAt"].is_null() {
        json!({"category":"open","name":name})
    } else {
        json!({"category":"closed","name":name,
            "closeReason":if kind == "canceled" { "canceled" } else { "completed" }})
    };
    let rows = |key: &str| issue[key].as_array().into_iter().flatten();
    Ok(json!({
        "key":number.to_string(),"displayKey":format!("#{number}"),"title":required("title")?,
        "url":format!("https://{host}/{scope}/issues/{number}"),
        "author":actor(&issue["author"], host),"state":state,
        "createdAt":required("createdAt")?,"updatedAt":required("updatedAt")?,
        "closedAt":issue["closedAt"],
        "assignees":rows("assignees").map(|a| actor(&a["actor"], host))
            .filter(|a| !a.is_null()).collect::<Vec<_>>(),
        "labels":rows("labels")
            .map(|label| json!({"name":label["name"],"color":label["color"]}))
            .collect::<Vec<_>>(),
        // Listings carry no comment count.
        "commentCount":0,
    }))
}

fn principal(api: &Call, field: &str) -> Result<String, Failure> {
    read(api, "/auth/principal")?[field]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(unreadable)
}

pub(crate) fn viewer(api: &Call) -> Result<String, Failure> {
    principal(api, "handle")
}

fn same(left: &Value, right: &str) -> bool {
    left.as_str()
        .is_some_and(|left| left.to_lowercase() == right.to_lowercase())
}

fn paging(after: Option<&str>) -> url::form_urlencoded::Serializer<'static, String> {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.append_pair("limit", &PAGE_SIZE.to_string());
    if let Some(after) = after {
        query.append_pair("after", after);
    }
    query
}

/// The id of the first wanted label, or `None` when the repository lacks one of them. GitCafe
/// matches any of several ids, so one narrows enough.
fn label_to_narrow_by(api: &Call, repo: &str, names: &[&str]) -> Result<Option<String>, Failure> {
    let mut ids: Vec<Option<String>> = vec![None; names.len()];
    let mut after: Option<String> = None;
    for _ in 0..MAX_LABEL_PAGES {
        let path = format!("{repo}/labels?{}", paging(after.as_deref()).finish());
        let (labels, next) = page(api, &path)?;
        for label in &labels {
            for (name, id) in names.iter().zip(&mut ids) {
                if same(&label["name"], name) {
                    *id = label["id"].as_str().map(str::to_owned);
                }
            }
        }
        if ids.iter().all(Option::is_some) {
            return Ok(ids.swap_remove(0));
        }
        if next.is_none() {
            return Ok(None);
        }
        after = next;
    }
    Err(refused("This repository has too many labels."))
}

pub(crate) fn list(
    api: &Call,
    host: &str,
    scope: &str,
    input: &Value,
    cursor: Option<&Value>,
    limit: u64,
) -> Result<(Vec<Value>, Value), Failure> {
    let repo = repo(scope)?;
    let involvement = input["involvement"].as_str().unwrap_or("all");
    // GitCafe cannot tell who an issue mentions.
    if involvement == "mentioned" {
        return Ok((Vec::new(), Value::Null));
    }
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query
        .append_pair("limit", &limit.clamp(1, PAGE_SIZE).to_string())
        .append_pair("sort", input["sort"].as_str().unwrap_or("updated"))
        .append_pair("direction", "desc");
    if let Some(state) = input["state"].as_str().filter(|s| *s != "all") {
        query.append_pair("statuses", state);
    }
    let text = input["query"].as_str().unwrap_or_default().trim();
    if !text.is_empty() {
        query.append_pair("q", text);
    }
    if involvement != "all" {
        let by = if involvement == "authored" {
            "author"
        } else {
            "assignee"
        };
        query.append_pair(by, &principal(api, "actorId")?);
    }
    let labels: Vec<&str> = input["labels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if !labels.is_empty() {
        // Without the label list, the rows below still apply every label.
        match label_to_narrow_by(api, &repo, &labels) {
            Ok(None) => return Ok((Vec::new(), Value::Null)),
            Ok(Some(id)) => {
                query.append_pair("labels", &id);
            }
            Err(_) => {}
        }
    }
    let after = cursor.and_then(Value::as_str);
    if let Some(after) = after {
        query.append_pair("after", after);
    }
    let (rows, next) = page(api, &format!("{repo}/issues/?{}", query.finish()))?;
    let assignee = input["assignee"].as_str();
    let mut entries = Vec::new();
    for row in &rows {
        let issue = summary(row, host, scope)?;
        let has = |key: &str, field: &str, wanted: &str| {
            let rows = issue[key].as_array().into_iter().flatten();
            rows.into_iter().any(|row| same(&row[field], wanted))
        };
        // GitCafe filters by id, so label and assignee names are matched on the rows.
        if labels.iter().all(|name| has("labels", "name", name))
            && assignee.is_none_or(|login| has("assignees", "login", login))
        {
            entries.push(issue);
        }
    }
    let next = next.filter(|next| Some(next.as_str()) != after);
    Ok((entries, next.map_or(Value::Null, Value::from)))
}

fn comments(api: &Call, host: &str, issue: &str) -> Result<Vec<Value>, Failure> {
    let mut all = Vec::new();
    let mut after: Option<String> = None;
    for _ in 0..MAX_COMMENT_PAGES {
        let path = format!("{issue}/comments/?{}", paging(after.as_deref()).finish());
        let (rows, next) = page(api, &path)?;
        all.extend(rows.iter().map(|comment| {
            json!({"id":comment["id"],"author":actor(&comment["author"], host),
                "body":comment["body"],"createdAt":comment["createdAt"],"url":null})
        }));
        if next.is_none() {
            return Ok(all);
        }
        after = next;
    }
    Err(refused("This issue has too many comments to show here."))
}

pub(crate) fn detail(api: &Call, host: &str, scope: &str, key: &str) -> Result<Value, Failure> {
    let numbered = !key.starts_with('0')
        && (1..=10).contains(&key.len())
        && key.bytes().all(|b| b.is_ascii_digit());
    if !numbered {
        return Err(failure("not-found", "GitCafe could not find the issue."));
    }
    let path = format!("{}/issues/{key}", repo(scope)?);
    let found = read(api, &path)?;
    let mut issue = summary(&found, host, scope)?;
    // A token that may read issues but not comments still shows the issue.
    let comments = comments(api, host, &path).ok();
    if comments.is_none() {
        issue["commentsUnavailable"] = true.into();
    }
    let comments = comments.unwrap_or_default();
    for (key, value) in [
        ("commentCount", comments.len().into()),
        (
            "body",
            found["description"].as_str().unwrap_or_default().into(),
        ),
        ("viewer", Value::Null),
        (
            "viewerPermissions",
            json!({"setState":false,"comment":false,"edit":false,"labels":false,
                "assignees":false}),
        ),
        ("states", json!([])),
        ("comments", comments.into()),
        ("commentsCursor", Value::Null),
        ("events", json!([])),
        ("linkedPullRequests", json!([])),
    ] {
        issue[key] = value;
    }
    Ok(issue)
}

/// One `issues.*` operation on a repository, by the name after `issues.`.
pub(crate) fn run(
    name: &str,
    host: &str,
    scope: &str,
    input: &Value,
    api: &Call,
) -> Result<Value, Failure> {
    let unsupported = |what: &str| Err(refused(format!("This tracker does not support {what}.")));
    match name {
        "detail" => detail(api, host, scope, input["key"].as_str().unwrap_or_default()),
        "comments" => Err(refused("GitCafe issues show every comment at once.")),
        "create" => unsupported("filing issues"),
        "comment" => unsupported("comments"),
        "update" => unsupported("edits"),
        "setState" => unsupported("changing an issue's state"),
        "react" => unsupported("reactions"),
        "templates" => unsupported("issue templates"),
        _ => unsupported("labels or assignees"),
    }
}

#[cfg(test)]
pub(super) mod tests;
