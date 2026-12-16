//! TanStack Source issues over its REST API, as `packages/source-control-tanstack-source`'s
//! `TanStackSourceIssueTracker`, `TanStackSourceApi` and `TanStackSourceCredentials` do it.
use super::gitcafe::{BODY_LIMIT, cli, exchange, exchange_get, problem_text};
use super::gitlab::{encode, spawn_read_with_cancel};
use super::linear::{Api as Call, Failure};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod listing;

pub(crate) const TRACKER: &str = "tanstack-source";
const HOST: &str = "source.tanstack.com";
const API_PREFIX: &str = "/api/v1";
const MAX_LIST_PAGES: u32 = 5;
const TOKEN_TTL: Duration = Duration::from_secs(300);

/// One call: the path below `/api/v1`, and `{method, body}`. Answers with the body.
pub(crate) type Api<'a> = dyn Fn(&str, Value) -> Result<Value, Failure> + Sync + 'a;

pub(crate) fn capabilities() -> Value {
    // Source documents no REST route for reactions.
    json!({"create":true,"edit":true,"comment":true,"labels":true,"assignees":true,
        "reactions":false,"templates":false,"linkedPullRequests":true,"events":true,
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
    refused("TanStack Source returned an unreadable response.")
}

/// `owner/name` from the API spelling or either web spelling of the owner, `.git` dropped.
pub(super) fn repository_path(path: &str) -> Option<String> {
    let path = path.trim().trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let path = path
        .strip_prefix('@')
        .or_else(|| path.strip_prefix("%40"))
        .unwrap_or(path);
    let segment = |s: &str| {
        !matches!(s, "" | "." | "..")
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    };
    path.split_once('/')
        .filter(|(owner, name)| segment(owner) && segment(name))
        .map(|_| path.to_owned())
}

/// An issue's web URL, as host, repository and number.
pub(super) fn parse_url(value: &str) -> Option<(String, String, u64)> {
    let url = url::Url::parse(value.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str()? != HOST {
        return None;
    }
    let segments: Vec<&str> = url.path_segments()?.collect();
    let (owner, name, number) = match segments[..] {
        [owner, name, "issues", number, ..] => (owner, name, number),
        _ => return None,
    };
    Some((
        HOST.to_owned(),
        repository_path(&format!("{owner}/{name}"))?.to_lowercase(),
        number.parse().ok().filter(|n| *n > 0)?,
    ))
}

/// Tokens by account: from the CLI, kept briefly so a detail does not ask `src` for each read.
static TOKENS: LazyLock<Mutex<HashMap<String, (String, Instant)>>> = LazyLock::new(Mutex::default);

fn tokens() -> std::sync::MutexGuard<'static, HashMap<String, (String, Instant)>> {
    TOKENS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn cli_token(
    program: &str,
    account: Option<&str>,
    cancelled: &dyn Fn() -> bool,
) -> Result<String, Failure> {
    let mut command = cli(program);
    command
        .args(["auth", "token", "--hostname", HOST])
        // An inherited SRC_TOKEN would answer in place of the login asked for; it is read apart.
        .env("SRC_TOKEN", "")
        .env("SRC_NO_TELEMETRY", "1");
    if let Some(account) = account {
        command.args(["--user", account]);
    }
    let output = spawn_read_with_cancel(command, Duration::from_secs(10), cancelled);
    if cancelled() {
        return Err(refused("git command canceled"));
    }
    let output = output.map_err(|missing| {
        if missing {
            failure(
                "missing-tool",
                format!(
                    "No TanStack Source credential for {HOST}: save a token in Settings, set SRC_TOKEN, or install the src CLI and run `src auth login --web`."
                ),
            )
        } else {
            refused(format!(
                "The src CLI could not hand over a credential for {HOST}. Check `src auth status` on the server."
            ))
        }
    })?;
    let token = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (output.status.success() && !token.is_empty())
        .then_some(token)
        .ok_or_else(|| {
            failure(
                "unauthenticated",
                format!(
                    "No TanStack Source credential for {HOST}: run `src auth login --web --hostname {HOST}`."
                ),
            )
        })
}

/// The saved token, else `SRC_TOKEN` for `SRC_HOST`, else the `src` login chosen in Settings.
fn token(dir: &Path, cancelled: &dyn Fn() -> bool) -> Result<String, Failure> {
    let env = |name: &str| std::env::var(name).ok();
    token_from(dir, &env, &|account| cli_token("src", account, cancelled))
}

fn token_from(
    dir: &Path,
    env: &dyn Fn(&str) -> Option<String>,
    ask: &dyn Fn(Option<&str>) -> Result<String, Failure>,
) -> Result<String, Failure> {
    let hosts = crate::serve::desktop_providers::host_settings(dir);
    let settings = &hosts[TRACKER];
    let choice = &settings["hosts"][HOST];
    if choice["enabled"] == false {
        return Err(failure(
            "unauthenticated",
            format!(
                "TanStack Source host {HOST} is turned off in Settings → Source control & issues."
            ),
        ));
    }
    match &settings["tokens"][HOST] {
        Value::Object(_) => {
            return Err(failure(
                "unauthenticated",
                "The TanStack Source token in Settings names a secret this server cannot read.",
            ));
        }
        saved => {
            if let Some(saved) = saved.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                return Ok(saved.to_owned());
            }
        }
    }
    let env = |name: &str| {
        env(name)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    let env_host = env("SRC_HOST").map_or_else(|| HOST.to_owned(), |h| h.to_lowercase());
    if env_host == HOST
        && let Some(found) = env("SRC_TOKEN")
    {
        return Ok(found);
    }
    let account = choice["account"]
        .as_str()
        .map(str::trim)
        .filter(|account| !account.is_empty());
    let key = account.unwrap_or_default().to_owned();
    if let Some((found, at)) = tokens().get(&key)
        && at.elapsed() < TOKEN_TTL
    {
        return Ok(found.clone());
    }
    let found = match ask(account) {
        // The chosen account may be gone; the CLI's own choice still answers.
        Err(error) if account.is_some() && error.reason == "unauthenticated" => ask(None),
        found => found,
    }?;
    tokens().insert(key, (found.clone(), Instant::now()));
    Ok(found)
}

fn send(origin: &str, token: &str, path: &str, options: &Value) -> Result<String, Failure> {
    let method = options["method"].as_str().unwrap_or("GET");
    let body = (!options["body"].is_null()).then(|| options["body"].to_string());
    let response = exchange(
        origin,
        API_PREFIX,
        &format!("Bearer {token}"),
        method,
        path,
        body.as_deref(),
    )
    .ok_or_else(|| refused("Could not reach TanStack Source."))?;
    let status = response.status();
    let retry_after = response
        .header("retry-after")
        .and_then(|value| value.trim().parse::<u64>().ok());
    let mut text = String::new();
    response
        .into_reader()
        .take(BODY_LIMIT)
        .read_to_string(&mut text)
        .map_err(|_| unreadable())?;
    answer(status, retry_after, text)
}

fn answer(status: u16, retry_after: Option<u64>, text: String) -> Result<String, Failure> {
    if (200..300).contains(&status) {
        return Ok(text);
    }
    let problem: Value = serde_json::from_str(&text).unwrap_or_default();
    let said = problem["error"].as_str().or(problem["message"].as_str());
    let mut error = failure(
        // A refused write is the request's, not a reason to switch the tracker off.
        match status {
            401 => "unauthenticated",
            429 => "rate-limited",
            404 => "not-found",
            _ => "failed",
        },
        problem_text(said).unwrap_or_else(|| format!("TanStack Source answered HTTP {status}.")),
    );
    if status == 429
        && let Some(seconds) = retry_after
    {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_millis() as u64);
        error.retry_at = Some(now.saturating_add(seconds.saturating_mul(1000)));
    }
    Err(error)
}

pub(crate) fn api(
    dir: &Path,
    host: &str,
) -> impl Fn(&str, Value) -> Result<Value, Failure> + Sync + use<> {
    let (dir, host) = (dir.to_path_buf(), host.to_owned());
    move |path, options| {
        authorized(&dir, &host, &|| false, |origin, token| {
            send(origin, token, path, &options)
        })
        .map(Value::String)
    }
}

pub(in crate::serve) fn get_with_cancel(
    dir: &Path,
    host: &str,
    path: &str,
    cancelled: &dyn Fn() -> bool,
) -> Result<String, Failure> {
    authorized(dir, host, cancelled, |origin, token| {
        let response = exchange_get(
            origin,
            API_PREFIX,
            token,
            path,
            "TanStack Source",
            cancelled,
        )?;
        answer(response.status, response.retry_after, response.text)
    })
}

fn authorized(
    dir: &Path,
    host: &str,
    cancelled: &dyn Fn() -> bool,
    send: impl FnOnce(&str, &str) -> Result<String, Failure>,
) -> Result<String, Failure> {
    // A remote or link may name any host; the token only goes to Source's own.
    if !host.eq_ignore_ascii_case(HOST) {
        return Err(refused(
            "TanStack Source issues live in owner/name repositories.",
        ));
    }
    let answer = send(&format!("https://{HOST}"), &token(dir, cancelled)?);
    if answer
        .as_ref()
        .is_err_and(|e| e.reason == "unauthenticated")
    {
        tokens().clear();
    }
    answer
}

fn repo(scope: &str) -> Result<String, Failure> {
    repository_path(scope)
        .map(|repository| format!("/repos/{repository}"))
        .ok_or_else(|| refused("TanStack Source issues live in owner/name repositories."))
}

/// The key is checked here because it becomes a path segment of the request.
fn issue_path(scope: &str, key: &str) -> Result<String, Failure> {
    let numbered =
        !key.is_empty() && !key.starts_with('0') && key.bytes().all(|b| b.is_ascii_digit());
    if !numbered {
        return Err(refused("TanStack Source issue keys are numbers."));
    }
    Ok(format!("{}/issues/{key}", repo(scope)?))
}

fn read(api: &Call, path: &str, options: Value) -> Result<Value, Failure> {
    serde_json::from_str(api(path, options)?.as_str().unwrap_or_default()).map_err(|_| unreadable())
}

fn get(api: &Call, path: &str) -> Result<Value, Failure> {
    read(api, path, json!({}))
}

fn write(api: &Call, path: &str, method: &str, body: Value) -> Result<(), Failure> {
    api(path, json!({"method":method,"body":body})).map(|_| ())
}

fn iso(millis: i64) -> Value {
    chrono::DateTime::from_timestamp_millis(millis).map_or(Value::Null, |at| {
        at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
            .into()
    })
}

fn millis(value: &Value) -> i64 {
    value.as_f64().unwrap_or(0.0) as i64
}

fn actor(login: &Value) -> Value {
    login
        .as_str()
        .filter(|login| !login.trim().is_empty())
        .map_or(Value::Null, |login| {
            let mut found = json!({"login":login,"name":null,
                "avatarUrl":format!("https://{HOST}/avatars/{}", encode(login))});
            if login.ends_with("[bot]") {
                found["isBot"] = true.into();
            }
            found
        })
}

fn rows(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn assignee_login(assignee: &Value) -> &Value {
    if assignee.is_string() {
        assignee
    } else {
        &assignee["username"]
    }
}

fn visible(row: &Value) -> bool {
    row["moderation"].is_null() || row["moderation"] == "visible"
}

fn states() -> [Value; 2] {
    [
        json!({"category":"open","name":"Open"}),
        json!({"category":"closed","name":"Closed"}),
    ]
}

/// Source keeps no update time; the newest timeline entry stands in where one was read.
fn summary(issue: &Value, scope: &str, updated: i64) -> Result<Value, Failure> {
    let number = issue["number"].as_u64().ok_or_else(unreadable)?;
    let title = issue["title"].as_str().ok_or_else(unreadable)?.trim();
    let created = millis(&issue["createdAt"]);
    let [open, closed] = states();
    Ok(json!({
        "key":number.to_string(),"displayKey":format!("#{number}"),
        "title":if title.is_empty() { format!("#{number}") } else { title.to_owned() },
        "url":format!("https://{HOST}/@{scope}/issues/{number}"),
        "author":actor(&issue["author"]),
        "state":if issue["state"] == "closed" { closed } else { open },
        "createdAt":iso(created),"updatedAt":iso(updated.max(created)),
        // Source reports no close time.
        "closedAt":null,
        "assignees":rows(&issue["assignees"]).map(|a| actor(assignee_login(a)))
            .filter(|a| !a.is_null()).collect::<Vec<_>>(),
        "labels":rows(&issue["labels"]).map(|name| json!({"name":name,"color":null}))
            .collect::<Vec<_>>(),
        "commentCount":issue["comments"].as_u64().unwrap_or(0),
    }))
}

pub(crate) fn viewer(api: &Call) -> Result<String, Failure> {
    get(api, "/user")?["username"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(unreadable)
}

pub(crate) fn list(
    api: &Api,
    scope: &str,
    input: &Value,
    viewer: Option<&str>,
    cursor: Option<&Value>,
    limit: u64,
) -> Result<(Vec<Value>, Value), Failure> {
    let repo = repo(scope)?;
    let involvement = input["involvement"].as_str().unwrap_or("all");
    let assignee = input["assignee"].as_str();
    let labels: Vec<&str> = rows(&input["labels"]).filter_map(Value::as_str).collect();
    let mut query: Vec<(&str, &str)> = Vec::new();
    let text = input["query"].as_str().unwrap_or_default().trim();
    if !text.is_empty() {
        query.push(("query", text));
    }
    // Source narrows by one label; the rest are matched below.
    if let Some(label) = labels.first() {
        query.push(("label", label));
    }
    // An explicit assignee narrows on Source; being assigned too is checked on the rows.
    match assignee {
        Some(assignee) => query.push(("assignee", assignee)),
        None if involvement == "assigned" => query.push(("assignee", "@me")),
        None => {}
    }
    match involvement {
        "authored" => query.push(("author", "@me")),
        "mentioned" => query.push(("mention", "@me")),
        _ => {}
    }
    let states: &[&'static str] = match input["state"].as_str() {
        Some("open") => &["open"],
        Some("closed") => &["closed"],
        _ => &["open", "closed"],
    };
    let read_page = |state: &str, page: &str| {
        let mut params = url::form_urlencoded::Serializer::new(String::new());
        params.extend_pairs(&query).append_pair("state", state);
        if !page.is_empty() {
            params.append_pair("cursor", page);
        }
        let mut found = get(api, &format!("{repo}/issues?{}", params.finish()))?;
        let next = found["next"].as_str().map(str::to_owned);
        match found["items"].take() {
            Value::Array(items) => Ok((items, next)),
            _ => Err(unreadable()),
        }
    };
    let keep = |issue: &Value| {
        let carries = |name: &&str| rows(&issue["labels"]).any(|label| label == *name);
        let mine = || {
            viewer.is_some_and(|viewer| {
                rows(&issue["assignees"]).any(|a| {
                    assignee_login(a)
                        .as_str()
                        .is_some_and(|login| login.to_lowercase() == viewer.to_lowercase())
                })
            })
        };
        visible(issue)
            && labels.iter().skip(1).all(carries)
            && (involvement != "assigned" || assignee.is_none() || mine())
    };
    let (found, next) = listing::read_merged(
        states,
        cursor.and_then(Value::as_str),
        limit.max(1) as usize,
        MAX_LIST_PAGES,
        &read_page,
        &keep,
    )?;
    let entries = found
        .iter()
        .map(|issue| summary(issue, scope, 0))
        .collect::<Result<_, _>>()?;
    Ok((entries, next.map_or(Value::Null, Value::from)))
}

/// The timeline's comments and events.
fn conversation(detail: &Value, scope: &str, key: &str) -> (Vec<Value>, Vec<Value>) {
    let (mut comments, mut events) = (Vec::new(), Vec::new());
    for (index, entry) in rows(&detail["timeline"]).enumerate() {
        if !visible(entry) {
            continue;
        }
        let at = millis(&entry["at"]);
        if let Some(event) = entry["event"].as_str() {
            let kind = match event {
                "closed" | "reopened" | "labeled" | "unlabeled" | "assigned" | "unassigned"
                | "renamed" => event,
                "linked_from" | "referenced" => "referenced",
                _ => continue,
            };
            events.push(json!({"id":format!("{key}:{at}:{index}"),"kind":kind,
                "actor":actor(&entry["actor"]),"createdAt":iso(at),"detail":null}));
        } else if let Some(id) = entry["id"].as_u64() {
            comments.push(json!({"id":id.to_string(),"author":actor(&entry["author"]),
                "body":entry["comment"].as_str().unwrap_or_default(),"createdAt":iso(at),
                "url":format!("https://{HOST}/@{scope}/issues/{key}#comment-{id}")}));
        }
    }
    (comments, events)
}

pub(crate) fn detail(api: &Api, scope: &str, key: &str) -> Result<Value, Failure> {
    let path = issue_path(scope, key)?;
    let (found, viewer) = std::thread::scope(|threads| {
        let login = threads.spawn(|| viewer(api).ok());
        (get(api, &path), login.join().ok().flatten())
    });
    let found = found?;
    if found["kind"] == "pull" {
        return Err(refused(format!("#{key} is a pull request, not an issue.")));
    }
    let (comments, events) = conversation(&found, scope, key);
    let latest = rows(&found["timeline"])
        .map(|entry| millis(&entry["at"]))
        .max()
        .unwrap_or(0);
    let mut issue = summary(&found, scope, latest)?;
    let signed_in = viewer.is_some();
    let links: Vec<Value> = rows(&found["fixedBy"])
        .filter_map(|pull| {
            let number = pull["number"].as_u64()?;
            let title = pull["title"].as_str().unwrap_or_default().trim();
            let state = match pull["state"].as_str() {
                Some("merged") => "merged",
                Some("closed") => "closed",
                _ => "open",
            };
            Some(json!({"repository":scope,"number":number,
                "title":if title.is_empty() { format!("#{number}") } else { title.to_owned() },
                "url":format!("https://{HOST}/@{scope}/pull/{number}"),
                "state":state,"isDraft":false,"closesIssue":true}))
        })
        .collect();
    for (key, value) in [
        (
            "commentCount",
            found["comments"]
                .as_u64()
                .unwrap_or(comments.len() as u64)
                .into(),
        ),
        ("body", found["body"].as_str().unwrap_or_default().into()),
        ("viewer", viewer.map_or(Value::Null, Value::from)),
        (
            "viewerPermissions",
            json!({"setState":signed_in,"comment":signed_in && found["locked"] != true,
                "edit":signed_in,"labels":signed_in,"assignees":signed_in}),
        ),
        ("states", states().to_vec().into()),
        ("comments", comments.into()),
        ("commentsCursor", found["next"].clone()),
        ("events", events.into()),
        ("linkedPullRequests", links.into()),
    ] {
        issue[key] = value;
    }
    Ok(issue)
}

/// One `issues.*` operation on a repository, by the name after `issues.`.
pub(crate) fn run(name: &str, scope: &str, input: &Value, api: &Api) -> Result<Value, Failure> {
    let field = |key: &str| input[key].as_str().unwrap_or_default();
    let unsupported = |what: &str| Err(refused(format!("This tracker does not support {what}.")));
    match name {
        "detail" => detail(api, scope, field("key")),
        "comments" => {
            let path = issue_path(scope, field("key"))?;
            let query = url::form_urlencoded::Serializer::new(String::new())
                .append_pair("cursor", field("cursor"))
                .finish();
            let found = get(api, &format!("{path}?{query}"))?;
            let (comments, _) = conversation(&found, scope, field("key"));
            Ok(json!({"comments":comments,"nextCursor":found["next"]}))
        }
        "create" => {
            let repo = repo(scope)?;
            let mut body = Map::new();
            body.insert("title".into(), field("title").into());
            if !field("body").trim().is_empty() {
                body.insert("body".into(), field("body").into());
            }
            let options = json!({"method":"POST","body":body});
            let number = read(api, &format!("{repo}/issues"), options)?["number"]
                .as_u64()
                .ok_or_else(unreadable)?;
            // Source takes labels and assignees on their own routes.
            for part in ["labels", "assignees"] {
                if rows(&input[part]).next().is_some() {
                    let path = format!("{repo}/issues/{number}/{part}");
                    write(api, &path, "PUT", json!({part:input[part]}))?;
                }
            }
            Ok(
                json!({"key":number.to_string(),"displayKey":format!("#{number}"),
                "url":format!("https://{HOST}/@{scope}/issues/{number}")}),
            )
        }
        "comment" => {
            let path = issue_path(scope, field("key"))?;
            let body = json!({"body":field("body")});
            write(api, &format!("{path}/comments"), "POST", body)?;
            Ok(Value::Null)
        }
        "update" => {
            let path = issue_path(scope, field("key"))?;
            let mut body = Map::new();
            for key in ["title", "body"] {
                if !input[key].is_null() {
                    body.insert(key.into(), input[key].clone());
                }
            }
            if !body.is_empty() {
                write(api, &path, "PATCH", body.into())?;
            }
            for part in ["labels", "assignees"] {
                if !input[part].is_null() {
                    write(
                        api,
                        &format!("{path}/{part}"),
                        "PUT",
                        json!({part:input[part]}),
                    )?;
                }
            }
            Ok(Value::Null)
        }
        "setState" => {
            let wanted = field("state");
            let state = states()
                .into_iter()
                .find(|state| state["name"] == wanted)
                .ok_or_else(|| {
                    refused(format!(
                        "TanStack Source issues have no \"{wanted}\" state."
                    ))
                })?;
            let path = issue_path(scope, field("key"))?;
            write(api, &path, "PATCH", json!({"state":state["category"]}))?;
            Ok(Value::Null)
        }
        "candidates" => {
            let labels = get(api, &format!("{}/labels", repo(scope)?))?;
            let labels: Vec<Value> = labels
                .as_array()
                .ok_or_else(unreadable)?
                .iter()
                .map(|label| {
                    json!({"name":label["name"],"color":label["color"],
                        "description":label["description"]})
                })
                .collect();
            // Source lists no collaborators, so only the viewer is offered.
            let login = viewer(api).map_or(Value::Null, Value::from);
            let mut own = actor(&login);
            let assignees = if own.is_null() {
                Vec::new()
            } else {
                own["id"] = login;
                vec![own]
            };
            Ok(json!({"labels":labels,"assignees":assignees,"truncated":true}))
        }
        "react" => unsupported("reactions"),
        "templates" => unsupported("issue templates"),
        _ => Err(refused("TanStack Source has no such issue operation.")),
    }
}

#[cfg(test)]
mod tests;
