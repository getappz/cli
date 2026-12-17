//! GitLab issues over `glab api`, as `packages/source-control-gitlab`'s `GitLabIssueTracker`
//! reads and writes them. GitLab pages by offset, so every cursor is a page number.
use super::linear::{Api as Call, Failure};
use crate::provider_run::Tree;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::io::{Read, Seek, Write};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

pub(crate) const TRACKER: &str = "gitlab";
/// GitLab's ceiling on `per_page`, which is what every bounded read asks for.
const PAGE_SIZE: u64 = 100;
const MAX_ACTIVITY_PAGES: u32 = 20;
/// How many of a scope's templates are read in full; each one is a request of its own.
const TEMPLATE_LIMIT: usize = 20;
const TIMEOUT: Duration = Duration::from_secs(30);
const OUTPUT_LIMIT: u64 = 8_000_000;
const TOKEN_VARIABLES: [&str; 3] = ["GITLAB_TOKEN", "GITLAB_ACCESS_TOKEN", "OAUTH_TOKEN"];

/// One `glab api` call: the path, and `{method, body, include}`. Answers with glab's stdout.
pub(crate) type Api<'a> = dyn Fn(&str, Value) -> Result<Value, Failure> + Sync + 'a;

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

fn unreadable(operation: &str) -> Failure {
    refused(format!(
        "GitLab returned an unreadable {operation} response."
    ))
}

fn not_found() -> Failure {
    failure("not-found", "GitLab could not find the requested issue.")
}

/// What glab's stderr says went wrong, as `classifyGlabFailure` and `VcsProcess` read it.
fn classify(stderr: &str) -> Failure {
    let said = stderr.to_lowercase();
    let any = |all: &[&str]| all.iter().any(|one| said.contains(one));
    if any(&[
        "glab auth login",
        "invalid_grant",
        "authentication failed",
        "not logged in",
        "no oauth token",
        "unauthorized",
    ]) {
        failure(
            "unauthenticated",
            "GitLab CLI is not authenticated. Run `glab auth login` and retry.",
        )
    } else if any(&[
        "rate limit exceeded",
        "api rate limit",
        "too many requests",
        "http 429",
    ]) {
        failure("rate-limited", "GitLab API rate limit exceeded.")
    } else {
        refused("GitLab CLI command failed.")
    }
}

fn host_of(value: &str) -> String {
    let value = value.trim().to_lowercase();
    let value = value
        .split_once("://")
        .map_or(value.as_str(), |(_, rest)| rest);
    value.split('/').next().unwrap_or_default().to_owned()
}

/// The environment's tokens are the login for glab's default host, so a command for any other
/// host runs without them and uses that host's own `glab auth login`.
fn command(host: &str, cwd: &Path, path: &str, options: &Value, default_host: &str) -> Command {
    let mut command = Command::new("glab");
    command.args(["api", path]).current_dir(cwd);
    if options["include"] == true {
        command.arg("--include");
    }
    if let Some(method) = options["method"].as_str() {
        command.args(["--method", method]);
    }
    // A JSON body from stdin: argv is visible in process listings, and `glab api --input` sends
    // no Content-Type of its own, which GitLab answers with HTTP 415.
    if !options["body"].is_null() {
        command.args(["--input", "-", "--header", "Content-Type: application/json"]);
    }
    command.env("GITLAB_HOST", host);
    if host_of(host) != host_of(default_host) {
        for name in TOKEN_VARIABLES {
            command.env(name, "");
        }
    }
    command
}

fn command_input(input: Option<&str>) -> std::io::Result<Stdio> {
    // A file, so that a large input cannot deadlock against the output pipes.
    match input {
        None => Ok(Stdio::null()),
        Some(input) => {
            let mut file = tempfile::tempfile()?;
            file.write_all(input.as_bytes())?;
            file.rewind()?;
            Ok(file.into())
        }
    }
}

/// Runs a CLI with `input` on stdin, bounded in time and output. `Err(true)` means the program
/// is not there to run.
pub(in crate::serve) fn spawn_with_cancel(
    mut command: Command,
    input: Option<&str>,
    timeout: Duration,
    cancelled: &dyn Fn() -> bool,
) -> Result<Output, bool> {
    if cancelled() {
        return Err(false);
    }
    let mut child = command
        .stdin(command_input(input).map_err(|_| false)?)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| true)?;
    let (out, err) = (
        drain(child.stdout.take(), OUTPUT_LIMIT),
        drain(child.stderr.take(), OUTPUT_LIMIT),
    );
    let deadline = Instant::now() + timeout;
    let status = loop {
        if cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            let _ = out.join();
            let _ = err.join();
            return Err(false);
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(false);
            }
        }
    };
    Ok(Output {
        status,
        stdout: out.join().unwrap_or_default(),
        stderr: err.join().unwrap_or_default(),
    })
}

fn drain(pipe: Option<impl Read + Send + 'static>, limit: u64) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut all = Vec::new();
        if let Some(pipe) = pipe {
            let _ = pipe.take(limit).read_to_end(&mut all);
        }
        all
    })
}

pub(in crate::serve) fn spawn_read_with_cancel(
    command: Command,
    timeout: Duration,
    cancelled: &dyn Fn() -> bool,
) -> Result<Output, bool> {
    spawn_read_with_input(command, None, timeout, cancelled)
}

pub(in crate::serve) fn spawn_read_with_input(
    command: Command,
    input: Option<&str>,
    timeout: Duration,
    cancelled: &dyn Fn() -> bool,
) -> Result<Output, bool> {
    spawn_read(command, input, timeout, cancelled)
        .map_err(|error| matches!(error, ReadCommandError::Spawn(_)))
}

pub(in crate::serve) enum ReadCommandError {
    Input(std::io::Error),
    Spawn(std::io::Error),
    Wait(std::io::Error),
    Cancelled,
    Timeout,
}

pub(in crate::serve) fn spawn_read(
    command: Command,
    input: Option<&str>,
    timeout: Duration,
    cancelled: &dyn Fn() -> bool,
) -> Result<Output, ReadCommandError> {
    spawn_read_with_limit(command, input, timeout, OUTPUT_LIMIT, cancelled)
}

pub(in crate::serve) fn spawn_read_with_limit(
    mut command: Command,
    input: Option<&str>,
    timeout: Duration,
    limit: u64,
    cancelled: &dyn Fn() -> bool,
) -> Result<Output, ReadCommandError> {
    if cancelled() {
        return Err(ReadCommandError::Cancelled);
    }
    command
        .stdin(command_input(input).map_err(ReadCommandError::Input)?)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut tree = Tree::new(&mut command).map_err(ReadCommandError::Spawn)?;
    let child = tree.child_mut();
    let (out, err) = (
        drain(child.stdout.take(), limit),
        drain(child.stderr.take(), limit),
    );
    let deadline = Instant::now() + timeout;
    let status = loop {
        if cancelled() {
            drop(tree);
            let _ = out.join();
            let _ = err.join();
            return Err(ReadCommandError::Cancelled);
        }
        // A helper can still hold the pipes after the CLI exits.
        if let Some(status) = tree.try_wait().map_err(ReadCommandError::Wait)?
            && out.is_finished()
            && err.is_finished()
        {
            break status;
        }
        if Instant::now() >= deadline {
            return Err(ReadCommandError::Timeout);
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    Ok(Output {
        status,
        stdout: out.join().unwrap_or_default(),
        stderr: err.join().unwrap_or_default(),
    })
}

fn execute(command: Command, body: &Value) -> Result<String, Failure> {
    let body = (!body.is_null()).then(|| body.to_string());
    read_output(spawn_with_cancel(
        command,
        body.as_deref(),
        TIMEOUT,
        &|| false,
    ))
}

fn read_output(output: Result<Output, bool>) -> Result<String, Failure> {
    let output = output.map_err(|missing| {
        if missing {
            failure(
                "missing-tool",
                "GitLab CLI (`glab`) is required but not available on PATH.",
            )
        } else {
            refused("GitLab CLI command failed.")
        }
    })?;
    if !output.status.success() {
        return Err(classify(&String::from_utf8_lossy(&output.stderr)));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// One `glab` subcommand in a checkout, answered with its stdout. `without_tokens` blanks the
/// environment's tokens.
pub(crate) fn cli(
    cwd: &Path,
    args: &[String],
    without_tokens: bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<String, String> {
    let mut command = Command::new("glab");
    command.args(args).current_dir(cwd);
    if without_tokens {
        for name in TOKEN_VARIABLES {
            command.env(name, "");
        }
    }
    let result = read_output(spawn_read_with_cancel(command, TIMEOUT, cancelled))
        .map_err(|failure| failure.detail);
    if cancelled() {
        Err("git command canceled".into())
    } else {
        result
    }
}

pub(crate) fn api(
    host: &str,
    cwd: &Path,
) -> impl Fn(&str, Value) -> Result<Value, Failure> + Sync + use<> {
    let (host, cwd) = (host.to_owned(), cwd.to_path_buf());
    move |path, options| {
        let default_host = std::env::var("GITLAB_HOST")
            .ok()
            .filter(|host| !host.trim().is_empty())
            .unwrap_or_else(|| "gitlab.com".into());
        let command = command(&host, &cwd, path, &options, &default_host);
        execute(command, &options["body"]).map(Value::String)
    }
}

/// An issue's web URL, as host, project path and number.
pub(crate) fn parse_url(value: &str) -> Option<(String, String, u64)> {
    static ROUTE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^/([^/]+(?:/[^/]+)+)/-/(?:issues(?:/incident)?|work_items)/([0-9]+)(?:/|$)")
            .expect("a valid route")
    });
    let url = url::Url::parse(value.trim()).ok()?;
    // No project is below `/groups/`: a work item there is the group's own, such as an epic.
    if !matches!(url.scheme(), "http" | "https") || url.path().starts_with("/groups/") {
        return None;
    }
    let found = ROUTE.captures(url.path())?;
    Some((
        url.host_str()?.to_ascii_lowercase(),
        found[1].to_lowercase(),
        found[2].parse().ok().filter(|number| *number > 0)?,
    ))
}

/// `encodeURIComponent`.
pub(super) fn encode(value: &str) -> String {
    const ESCAPED: &AsciiSet = &NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'_')
        .remove(b'.')
        .remove(b'!')
        .remove(b'~')
        .remove(b'*')
        .remove(b'\'')
        .remove(b'(')
        .remove(b')');
    utf8_percent_encode(value, ESCAPED).to_string()
}

fn query(params: &[(&str, &str)]) -> String {
    let all: Vec<String> = params
        .iter()
        .map(|(key, value)| format!("{key}={}", encode(value)))
        .collect();
    all.join("&")
}

fn paged(path: &str, page: u64) -> String {
    let (size, page) = (PAGE_SIZE.to_string(), page.to_string());
    format!("{path}?{}", query(&[("per_page", &size), ("page", &page)]))
}

/// The REST API addresses a project by its URL-encoded full path. A project always has a
/// namespace, and without the `/` a `..` scope would climb out of `projects/`.
fn project(scope: &str) -> Result<String, Failure> {
    let scope = scope.trim();
    if !scope.contains('/') {
        return Err(refused("A project was named that GitLab cannot address."));
    }
    Ok(format!("projects/{}", encode(scope)))
}

/// A positive decimal with no leading zero, as GitLab's ids and pages are written.
fn positive(value: &str) -> Option<u64> {
    (!value.starts_with('0') && value.bytes().all(|b| b.is_ascii_digit()))
        .then(|| value.parse().ok())?
        .filter(|n| *n > 0)
}

fn page_number(value: &str) -> Option<u64> {
    positive(value).filter(|_| value.len() <= 7)
}

fn raw(api: &Call, path: &str, options: Value) -> Result<String, Failure> {
    Ok(api(path, options)?.as_str().unwrap_or_default().to_owned())
}

fn parse(text: &str, operation: &str) -> Result<Value, Failure> {
    serde_json::from_str(text).map_err(|_| unreadable(operation))
}

fn read(api: &Call, path: &str, operation: &str) -> Result<Value, Failure> {
    parse(&raw(api, path, json!({}))?, operation)
}

fn rows(api: &Call, path: &str, operation: &str) -> Result<Vec<Value>, Failure> {
    match read(api, path, operation)? {
        Value::Array(rows) => Ok(rows),
        _ => Err(unreadable(operation)),
    }
}

fn write(api: &Call, path: &str, method: &str, body: Option<Value>) -> Result<(), Failure> {
    let mut options = json!({"method":method});
    if let Some(body) = body {
        options["body"] = body;
    }
    raw(api, path, options).map(|_| ())
}

fn trimmed(value: &Value) -> Option<&str> {
    value.as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn actor(user: &Value) -> Value {
    trimmed(&user["username"]).map_or(Value::Null, |login| {
        json!({"login":login,"name":trimmed(&user["name"]),
            "avatarUrl":trimmed(&user["avatar_url"])})
    })
}

fn actors(users: &Value) -> Vec<Value> {
    let users = users.as_array().into_iter().flatten();
    users.map(actor).filter(|a| !a.is_null()).collect()
}

/// `with_labels_details=true` returns label objects; hosts that ignore it still send names.
fn labels(raw: &Value) -> Vec<Value> {
    raw.as_array()
        .into_iter()
        .flatten()
        .filter_map(|label| {
            if label.is_string() {
                return Some(json!({"name":trimmed(label)?,"color":null}));
            }
            Some(
                json!({"name":trimmed(&label["name"])?,"color":trimmed(&label["color"]),
                "description":trimmed(&label["description"])}),
            )
        })
        .collect()
}

fn states() -> [Value; 2] {
    [
        json!({"category":"open","name":"Open"}),
        json!({"category":"closed","name":"Closed"}),
    ]
}

/// An issue as a list entry, or nothing for a row that cannot be read.
fn summary(issue: &Value) -> Option<Value> {
    let number = issue["iid"].as_u64()?;
    let text = |key: &str| issue[key].as_str();
    let [open, closed] = states();
    // GitLab calls the open one `opened`.
    let state = match trimmed(&issue["state"]) {
        Some(state) if state.eq_ignore_ascii_case("closed") => closed,
        _ => open,
    };
    Some(json!({
        "key":number.to_string(),"displayKey":format!("#{number}"),
        "title":text("title")?,"url":text("web_url")?,"author":actor(&issue["author"]),
        "state":state,"createdAt":text("created_at")?,"updatedAt":text("updated_at")?,
        "closedAt":trimmed(&issue["closed_at"]),"assignees":actors(&issue["assignees"]),
        "labels":labels(&issue["labels"]),
        "commentCount":issue["user_notes_count"].as_u64().unwrap_or(0),
    }))
}

pub(crate) fn viewer(api: &Call) -> Result<String, Failure> {
    let user = read(api, "user", "getViewer")?;
    trimmed(&user["username"])
        .map(str::to_owned)
        .ok_or_else(|| refused("GitLab returned no username for the signed-in account."))
}

pub(crate) fn list(
    api: &Call,
    scope: &str,
    input: &Value,
    viewer: Option<&str>,
    cursor: Option<&Value>,
    limit: u64,
) -> Result<(Vec<Value>, Value), Failure> {
    let page = match cursor.filter(|c| !c.is_null()) {
        None => Some(1),
        Some(cursor) => cursor.as_str().and_then(page_number),
    }
    .ok_or_else(|| refused("The cursor was not one GitLab handed out."))?;
    let per_page = limit.clamp(1, PAGE_SIZE);
    let state = match input["state"].as_str() {
        Some("open") => "opened",
        Some("closed") => "closed",
        _ => "all",
    };
    let assignee = input["assignee"].as_str();
    let involvement = input["involvement"].as_str();
    let text = input["query"].as_str().unwrap_or_default().trim();
    let wanted: Vec<&str> = input["labels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let wanted = wanted.join(",");
    let sort = if input["sort"] == "created" {
        "created_at"
    } else {
        "updated_at"
    };
    let (per, at) = (per_page.to_string(), page.to_string());
    let mut params = vec![("state", state)];
    // A named assignee takes the one assignee parameter GitLab reads, so "assigned" then keeps
    // the viewer by dropping rows. Nothing narrows to mentions.
    match (involvement, viewer) {
        (Some("authored"), Some(viewer)) => params.push(("author_username", viewer)),
        (Some("assigned"), Some(viewer)) if assignee.is_none() => {
            params.push(("assignee_username", viewer));
        }
        _ => {}
    }
    if !text.is_empty() {
        params.push(("search", text));
    }
    if !wanted.is_empty() {
        params.push(("labels", &wanted));
    }
    if let Some(assignee) = assignee {
        params.push(("assignee_username", assignee));
    }
    params.extend([
        ("order_by", sort),
        ("sort", "desc"),
        ("with_labels_details", "true"),
        ("per_page", &per),
        ("page", &at),
    ]);
    let path = format!("{}/issues?{}", project(scope)?, query(&params));
    let found = rows(api, &path, "listIssues")?;
    // Counted before decoding, so a skipped row cannot hide a next page.
    let next = if (found.len() as u64) < per_page {
        Value::Null
    } else {
        (page + 1).to_string().into()
    };
    let also = viewer.filter(|_| involvement == Some("assigned") && assignee.is_some());
    let entries = found
        .iter()
        .filter_map(summary)
        .filter(|issue| {
            also.is_none_or(|viewer| {
                issue["assignees"].as_array().is_some_and(|all| {
                    all.iter().any(|a| {
                        a["login"]
                            .as_str()
                            .is_some_and(|login| login.eq_ignore_ascii_case(viewer))
                    })
                })
            })
        })
        .collect();
    Ok((entries, next))
}

const AWARDS: [(&str, &str); 8] = [
    ("thumbs-up", "thumbsup"),
    ("thumbs-down", "thumbsdown"),
    ("laugh", "laughing"),
    ("hooray", "tada"),
    ("confused", "confused"),
    ("heart", "heart"),
    ("rocket", "rocket"),
    ("eyes", "eyes"),
];

fn reactions<'a>(awards: impl Iterator<Item = &'a Value>, viewer: Option<&str>) -> Vec<Value> {
    let mut groups: Vec<(&str, u64, Vec<&str>, bool)> = Vec::new();
    for award in awards {
        let name = trimmed(&award["name"]).unwrap_or_default().to_lowercase();
        let Some((content, _)) = AWARDS.iter().find(|(_, award)| *award == name) else {
            continue;
        };
        let Some(user) = trimmed(&award["user"]["username"]) else {
            continue;
        };
        let at = groups
            .iter()
            .position(|g| g.0 == *content)
            .unwrap_or_else(|| {
                groups.push((content, 0, Vec::new(), false));
                groups.len() - 1
            });
        let group = &mut groups[at];
        group.1 += 1;
        if viewer.is_some_and(|viewer| viewer.eq_ignore_ascii_case(user)) {
            group.3 = true;
        } else {
            group.2.push(user);
        }
    }
    groups
        .into_iter()
        .map(|(content, count, actors, mine)| {
            json!({"content":content,"count":count,"actors":actors,"viewerHasReacted":mine})
        })
        .collect()
}

#[derive(Default)]
struct Notes {
    comments: Vec<Value>,
    events: Vec<Value>,
    next: Option<u64>,
}

/// The new side of "changed title from **old** to **new**". Deleted `{-…-}` runs in the old
/// title are skipped, so a removed "** to **" is not taken as the boundary.
fn legacy_title(text: &str) -> Option<&str> {
    const BOUNDARY: &str = "** to **";
    let mut rest = text.strip_prefix("changed title from **")?;
    text.strip_suffix("**")?;
    loop {
        if let Some(found) = rest.strip_prefix(BOUNDARY) {
            return found.strip_suffix("**");
        }
        if let Some(run) = rest.strip_prefix("{-")
            && let Some(end) = run.find("-}")
        {
            rest = &run[end + 2..];
            continue;
        }
        let mut chars = rest.chars();
        chars.next()?;
        rest = chars.as_str();
    }
}

/// The events GitLab records as notes of its own. A label note names its labels by id, so
/// labellings come from `/resource_label_events` instead.
fn system_event(body: &str) -> Option<(&'static str, Option<String>)> {
    static HTML_TITLE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?s) to <code class="idiff">(.*?)</code></(?:p|div)>$"#).expect("a pattern")
    });
    static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new("<[^<>]*>").expect("a pattern"));
    static ENTITY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new("&(amp|lt|gt|quot|#39);").expect("a pattern"));
    static ADDED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\{\+(.*?)\+\}").expect("a pattern"));
    let text = body.trim();
    let some = |detail: &str| Some(detail.trim().to_owned()).filter(|d| !d.is_empty());
    let who = |rest: &str| some(rest.strip_prefix('@').unwrap_or(rest));
    if text == "closed" {
        Some(("closed", None))
    } else if text == "reopened" {
        Some(("reopened", None))
    } else if let Some(rest) = text.strip_prefix("assigned to ") {
        Some(("assigned", who(rest)))
    } else if let Some(rest) = text.strip_prefix("unassigned ") {
        Some(("unassigned", who(rest)))
    } else if let Some(rest) = text.strip_prefix("mentioned in ") {
        Some(("referenced", some(rest)))
    } else if text.starts_with("<p>changed title ") || text.starts_with("<div>changed title ") {
        let detail = HTML_TITLE.captures(text).and_then(|found| {
            let plain = TAG.replace_all(&found[1], "");
            let plain = ENTITY.replace_all(&plain, |found: &regex::Captures| match &found[1] {
                "amp" => "&",
                "lt" => "<",
                "gt" => ">",
                "quot" => "\"",
                _ => "'",
            });
            some(&plain)
        });
        Some(("renamed", detail))
    } else if text.starts_with("changed title") {
        let detail = legacy_title(text).and_then(|new| some(&ADDED.replace_all(new, "$1")));
        Some(("renamed", detail))
    } else {
        None
    }
}

/// One page of notes, split into what people wrote and what GitLab wrote about the issue.
fn notes(
    api: &Call,
    issue: &str,
    page: u64,
    only_activity: bool,
    operation: &str,
) -> Result<Notes, Failure> {
    let (size, at) = (PAGE_SIZE.to_string(), page.to_string());
    let mut params = vec![
        ("per_page", size.as_str()),
        ("page", &at),
        ("order_by", "created_at"),
        ("sort", "asc"),
    ];
    if only_activity {
        params.push(("activity_filter", "only_activity"));
    }
    let path = format!("{issue}/notes?{}", query(&params));
    let answer = raw(api, &path, json!({"include":true}))?;
    // GitLab can return a short page when it hides notes, so only `X-Next-Page` says whether
    // more exist; without headers a full page is taken as the sign.
    let (mut body, mut header) = (answer.as_str(), None);
    if answer.starts_with("HTTP/") {
        static END: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"\r?\n\r?\n").expect("a pattern"));
        static NEXT: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?im)^x-next-page:[ \t]*([1-9][0-9]{0,6})?[ \t]*\r?$").expect("a pattern")
        });
        let end = END.find(&answer);
        let headers = end.map_or(answer.as_str(), |end| &answer[..end.start()]);
        body = end.map_or("", |end| &answer[end.end()..]);
        header = NEXT
            .captures(headers)
            .map(|found| found.get(1).and_then(|n| n.as_str().parse().ok()));
    }
    let Value::Array(rows) = parse(body, operation)? else {
        return Err(unreadable(operation));
    };
    let mut notes = Notes {
        next: header.unwrap_or_else(|| (rows.len() as u64 >= PAGE_SIZE).then_some(page + 1)),
        ..Notes::default()
    };
    for note in rows {
        let (Some(id), Some(at)) = (note["id"].as_u64(), note["created_at"].as_str()) else {
            continue;
        };
        let body = note["body"].as_str().unwrap_or_default();
        if note["system"] == true {
            if let Some((kind, detail)) = system_event(body) {
                notes
                    .events
                    .push(json!({"id":format!("note-{id}"),"kind":kind,
                    "actor":actor(&note["author"]),"createdAt":at,"detail":detail}));
            }
        } else {
            notes
                .comments
                .push(json!({"id":id.to_string(),"author":actor(&note["author"]),
                "body":body,"createdAt":at,"url":null}));
        }
    }
    Ok(notes)
}

/// Every system note, wherever it falls among the comments, for the issue's timeline.
fn activity(api: &Call, issue: &str) -> Result<Vec<Value>, Failure> {
    let (mut events, mut page) = (Vec::new(), 1);
    for _ in 0..MAX_ACTIVITY_PAGES {
        let found = notes(api, issue, page, true, "getIssue")?;
        events.extend(found.events);
        let Some(next) = found.next else { break };
        page = next;
    }
    Ok(events)
}

/// Awards on every note of the issue. GitLab's `Issue` type has no `awardEmoji`, so the issue's
/// own awards are read from REST instead.
const AWARD_QUERY: &str = "query($fullPath: ID!, $iid: String!, $cursor: String) {
  currentUser { username }
  project(fullPath: $fullPath) {
    mergeRequest: issue(iid: $iid) {
      notes(first: 100, after: $cursor) {
        pageInfo { hasNextPage endCursor }
        nodes { id awardEmoji { nodes { name user { username } } } }
      }
    }
  }
}";

#[derive(Default)]
struct NoteAwards {
    by_note: Map<String, Value>,
    next: Option<String>,
}

fn note_awards(
    api: &Call,
    scope: &str,
    number: u64,
    cursor: Option<&str>,
) -> Result<NoteAwards, Failure> {
    let body = json!({"query":AWARD_QUERY,"variables":{"fullPath":scope.trim(),
        "iid":number.to_string(),"cursor":cursor}});
    let answer = raw(api, "graphql", json!({"method":"POST","body":body}))
        .and_then(|text| parse(&text, "getComments"))
        .and_then(|answer| {
            answer["data"]["project"]
                .is_object()
                .then_some(())
                .ok_or_else(|| unreadable("getComments"))?;
            Ok(answer)
        });
    let answer = match answer {
        Ok(answer) => answer,
        // GitLab before 16.1 has no `Note.awardEmoji`; comments then load without reactions.
        Err(error) if error.reason == "failed" => return Ok(NoteAwards::default()),
        Err(error) => return Err(error),
    };
    let data = &answer["data"];
    let viewer = trimmed(&data["currentUser"]["username"]);
    let notes = &data["project"]["mergeRequest"]["notes"];
    let by_note = notes["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|node| {
            let id = trimmed(&node["id"])?.rsplit('/').next()?;
            positive(id)?;
            let awards = node["awardEmoji"]["nodes"].as_array().into_iter().flatten();
            Some((id.to_owned(), reactions(awards, viewer).into()))
        })
        .collect();
    let next = (notes["pageInfo"]["hasNextPage"] == true)
        .then(|| trimmed(&notes["pageInfo"]["endCursor"]).map(str::to_owned))
        .flatten();
    Ok(NoteAwards { by_note, next })
}

fn with_reactions(comments: Vec<Value>, awards: &NoteAwards) -> Vec<Value> {
    comments
        .into_iter()
        .map(|mut comment| {
            comment["reactions"] = comment["id"]
                .as_str()
                .and_then(|id| awards.by_note.get(id))
                .cloned()
                .unwrap_or_else(|| json!([]));
            comment
        })
        .collect()
}

/// The next REST page of notes and, after a colon, where GraphQL's awards for it start.
fn comments_cursor(notes: Option<u64>, awards: Option<&str>) -> Value {
    match (notes, awards) {
        (None, _) => Value::Null,
        (Some(page), None) => page.to_string().into(),
        (Some(page), Some(awards)) => format!("{page}:{awards}").into(),
    }
}

fn label_event(event: &Value) -> Option<Value> {
    let kind = match trimmed(&event["action"])?.to_lowercase().as_str() {
        "add" => "labeled",
        "remove" => "unlabeled",
        _ => return None,
    };
    Some(
        json!({"id":format!("label-{}", event["id"].as_u64()?),"kind":kind,
        "actor":actor(&event["user"]),"createdAt":event["created_at"].as_str()?,
        "detail":trimmed(&event["label"]["name"])}),
    )
}

fn linked(api: &Call, issue: &str, endpoint: &str, closes: bool) -> Result<Vec<Value>, Failure> {
    let found = rows(api, &paged(&format!("{issue}/{endpoint}"), 1), "getIssue")?;
    Ok(found
        .iter()
        .filter_map(|request| {
            // `group/project!12` is the only place a merge request names its project.
            let full = request["references"]["full"].as_str()?;
            let repository = full.split('!').next()?.trim();
            let number = request["iid"].as_u64().filter(|n| *n > 0)?;
            let state = match trimmed(&request["state"]).map(str::to_lowercase).as_deref() {
                Some("merged") => "merged",
                Some("closed") => "closed",
                _ => "open",
            };
            let draft = request["draft"]
                .as_bool()
                .or_else(|| request["work_in_progress"].as_bool());
            Some(
                json!({"repository":Some(repository).filter(|r| !r.is_empty())?,
                "number":number,"title":trimmed(&request["title"])?,
                "url":trimmed(&request["web_url"])?,"state":state,
                "isDraft":draft.unwrap_or(false),"closesIssue":closes}),
            )
        })
        .collect())
}

/// Where a "mentioned in merge request !12" note came from, addressed from the issue's own web
/// URL so a self-managed host under a subpath resolves.
fn with_reference(mut event: Value, issue_url: &str, scope: &str) -> Value {
    static MENTION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:merge request ([\w.\-/]*)!|issue ([\w.\-/]*)#)([1-9][0-9]*)$")
            .expect("a pattern")
    });
    if event["kind"] != "referenced" {
        return event;
    }
    let project = issue_url.split("/-/").next().unwrap_or_default();
    let Some(found) = MENTION.captures(event["detail"].as_str().unwrap_or_default()) else {
        return event;
    };
    if !project
        .to_lowercase()
        .ends_with(&format!("/{}", scope.to_lowercase()))
    {
        return event;
    }
    let (kind, route, path) = match found.get(1) {
        Some(path) => ("pull-request", "merge_requests", path.as_str()),
        None => ("issue", "issues", found.get(2).map_or("", |p| p.as_str())),
    };
    // A project in the same namespace is named by its path alone.
    let repository = match path {
        "" => scope.to_owned(),
        path if path.contains('/') => path.to_owned(),
        path => {
            let namespace = scope.rfind('/').map_or("", |at| &scope[..=at]);
            format!("{namespace}{path}")
        }
    };
    let Some(number) = found[3].parse::<u64>().ok() else {
        return event;
    };
    let base = project
        .get(..project.len().saturating_sub(scope.len()))
        .unwrap_or_default();
    event["reference"] = json!({"repository":repository,"number":number,"kind":kind,
        "url":format!("{base}{repository}/-/{route}/{number}")});
    event
}

fn joined<T>(thread: std::thread::ScopedJoinHandle<'_, Result<T, Failure>>) -> Result<T, Failure> {
    thread
        .join()
        .unwrap_or_else(|_| Err(refused("GitLab CLI command failed.")))
}

pub(crate) fn detail(api: &Api, scope: &str, key: &str) -> Result<Value, Failure> {
    let number = positive(key).ok_or_else(not_found)?;
    let project = project(scope)?;
    let path = format!("{project}/issues/{number}");
    let path = path.as_str();
    // GitLab's `GET /issues/:iid` ignores `with_labels_details`, so the issue is read as a list.
    let listed = format!(
        "{project}/issues?{}",
        query(&[
            ("iids[]", key),
            ("with_labels_details", "true"),
            ("per_page", "1")
        ])
    );
    // Four requests at a time, as Node runs them.
    let (issue, login, first, system) = std::thread::scope(|threads| {
        let issue = threads.spawn(|| rows(api, &listed, "getIssue"));
        let login = threads.spawn(|| viewer(api));
        let first = threads.spawn(|| notes(api, path, 1, false, "getIssue"));
        let system = activity(api, path);
        (joined(issue), joined(login), joined(first), system)
    });
    let found = issue?;
    let found = found.first().ok_or_else(not_found)?;
    let mut issue = summary(found).ok_or_else(|| unreadable("getIssue"))?;
    let (login, first, system) = (login?, first?, system?);
    let events_path = paged(&format!("{path}/resource_label_events"), 1);
    let (labelled, closing, related, awards) = std::thread::scope(|threads| {
        let labelled = threads.spawn(|| rows(api, &events_path, "getIssue"));
        let closing = threads.spawn(|| linked(api, path, "closed_by", true));
        let related = threads.spawn(|| linked(api, path, "related_merge_requests", false));
        let awards = note_awards(api, scope, number, None);
        (joined(labelled), joined(closing), joined(related), awards)
    });
    let (labelled, mut links, related, awards) = (labelled?, closing?, related?, awards?);
    let own = rows(api, &paged(&format!("{path}/award_emoji"), 1), "getIssue")?;
    // A merge request that closes the issue outranks its sighting as a mere mention.
    let seen: std::collections::HashSet<(String, u64)> = links
        .iter()
        .map(|link| {
            let repository = link["repository"].as_str().unwrap_or_default();
            (repository.to_owned(), link["number"].as_u64().unwrap_or(0))
        })
        .collect();
    links.extend(related.into_iter().filter(|link| {
        let repository = link["repository"].as_str().unwrap_or_default();
        !seen.contains(&(repository.to_owned(), link["number"].as_u64().unwrap_or(0)))
    }));
    let url = issue["url"].as_str().unwrap_or_default().to_owned();
    let mut events: Vec<Value> = system
        .into_iter()
        .map(|event| with_reference(event, &url, scope))
        .chain(labelled.iter().filter_map(label_event))
        .collect();
    events.sort_by(|left, right| left["createdAt"].as_str().cmp(&right["createdAt"].as_str()));
    for (key, value) in [
        (
            "body",
            found["description"].as_str().unwrap_or_default().into(),
        ),
        ("viewer", login.as_str().into()),
        // GitLab never says whether the viewer opened the issue, and an author may close and
        // edit it whatever their role, so every control is offered and GitLab explains refusals.
        (
            "viewerPermissions",
            json!({"setState":true,"comment":true,"edit":true,"labels":true,"assignees":true}),
        ),
        ("states", states().to_vec().into()),
        ("reactions", reactions(own.iter(), Some(&login)).into()),
        ("comments", with_reactions(first.comments, &awards).into()),
        (
            "commentsCursor",
            comments_cursor(first.next, awards.next.as_deref()),
        ),
        ("events", events.into()),
        ("linkedPullRequests", links.into()),
    ] {
        issue[key] = value;
    }
    Ok(issue)
}

/// GitLab writes assignees by numeric id; an issue names those it has by username.
fn assignee_ids(api: &Call, assignees: &Value) -> Result<Vec<u64>, Failure> {
    assignees
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|assignee| match positive(assignee) {
            Some(id) => Ok(id),
            None => {
                let path = format!("users?{}", query(&[("username", assignee)]));
                rows(api, &path, "create")?
                    .iter()
                    .find_map(|user| user["id"].as_u64())
                    .ok_or_else(|| refused(format!("GitLab has no user named {assignee}.")))
            }
        })
        .collect()
}

fn joined_names(names: &Value) -> String {
    let names = names.as_array().into_iter().flatten();
    names
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(",")
}

fn react(api: &Call, issue: &str, input: &Value) -> Result<(), Failure> {
    let subject = match input["subjectId"].as_str() {
        None => format!("{issue}/award_emoji"),
        Some(id) => {
            positive(id).ok_or_else(|| refused("The comment id names no GitLab note."))?;
            format!("{issue}/notes/{id}/award_emoji")
        }
    };
    let (_, name) = AWARDS
        .iter()
        .find(|(content, _)| input["content"] == *content)
        .ok_or_else(|| refused("GitLab has no such reaction."))?;
    if input["reacted"] != false {
        let path = format!("{subject}?{}", query(&[("name", name)]));
        return write(api, &path, "POST", None);
    }
    // GitLab deletes an award by its id, so the reader's own is looked up first. Nothing to
    // delete is success.
    let login = viewer(api)?;
    for page in 1.. {
        let found = rows(api, &paged(&subject, page), "setReaction")?;
        let own = found.iter().find(|award| {
            trimmed(&award["name"]).is_some_and(|n| n.eq_ignore_ascii_case(name))
                && trimmed(&award["user"]["username"]) == Some(login.as_str())
        });
        if let Some(id) = own.and_then(|award| award["id"].as_u64()) {
            return write(api, &format!("{subject}/{id}"), "DELETE", None);
        }
        // An empty page shows exhaustion even when the host caps the page size.
        if found.is_empty() {
            break;
        }
    }
    Ok(())
}

fn list_templates(api: &Api, project: &str) -> Result<Value, Failure> {
    let path = format!("{project}/templates/issues");
    let entries: Vec<(String, String)> = rows(api, &path, "listTemplates")?
        .iter()
        .filter_map(|entry| {
            let key = trimmed(&entry["key"])?.to_owned();
            let name = trimmed(&entry["name"]).map_or_else(|| key.clone(), str::to_owned);
            Some((key, name))
        })
        .take(TEMPLATE_LIMIT)
        .collect();
    let mut all = Vec::new();
    for chunk in entries.chunks(4) {
        let found: Vec<Result<Value, Failure>> = std::thread::scope(|threads| {
            let spawned: Vec<_> = chunk
                .iter()
                .map(|(key, name)| {
                    let path = format!("{path}/{}", encode(key));
                    threads.spawn(move || {
                        let found = read(api, &path, "listTemplates")?;
                        Ok(json!({"key":key,"name":name,"about":"","title":"",
                            "body":found["content"].as_str().unwrap_or_default(),
                            "labels":[],"assignees":[]}))
                    })
                })
                .collect();
            spawned.into_iter().map(joined).collect()
        });
        for template in found {
            all.push(template?);
        }
    }
    // GitLab has no switch that forbids an issue filed from nothing.
    Ok(json!({"templates":all,"blankIssuesEnabled":true}))
}

fn candidates(api: &Call, project: &str) -> Result<Value, Failure> {
    let labels = rows(
        api,
        &paged(&format!("{project}/labels"), 1),
        "listCandidates",
    )?;
    let members = rows(
        api,
        &paged(&format!("{project}/members/all"), 1),
        "listCandidates",
    )?;
    let labels: Vec<Value> = labels
        .iter()
        .filter_map(|label| {
            Some(
                json!({"name":trimmed(&label["name"])?,"color":trimmed(&label["color"]),
                "description":label["description"].as_str()}),
            )
        })
        .collect();
    // GitLab addresses an assignment by id alone, so a member without one is not offered.
    let assignees: Vec<Value> = members
        .iter()
        .filter_map(|user| {
            let mut found = actor(user);
            let id = user["id"].as_u64()?;
            (!found.is_null()).then(|| {
                found["id"] = id.to_string().into();
                found
            })
        })
        .collect();
    let truncated = labels.len() as u64 >= PAGE_SIZE || assignees.len() as u64 >= PAGE_SIZE;
    Ok(json!({"labels":labels,"assignees":assignees,"truncated":truncated}))
}

/// One `issues.*` operation on a project, by the name after `issues.`.
pub(crate) fn run(name: &str, scope: &str, input: &Value, api: &Api) -> Result<Value, Failure> {
    let text = |key: &str| input[key].as_str().unwrap_or_default();
    let project = project(scope)?;
    let issue = || -> Result<(u64, String), Failure> {
        let number = positive(text("key")).ok_or_else(not_found)?;
        Ok((number, format!("{project}/issues/{number}")))
    };
    match name {
        "detail" => detail(api, scope, text("key")),
        "comments" => {
            let cursor = text("cursor");
            let (page, awards) = match cursor.split_once(':') {
                Some((page, awards)) => (page, Some(awards)),
                None => (cursor, None),
            };
            let page = page_number(page)
                .filter(|_| awards.is_none_or(|a| !a.is_empty() && a.len() <= 512))
                .ok_or_else(|| refused("The cursor was not one GitLab handed out."))?;
            let (number, path) = issue()?;
            let found = notes(api, &path, page, false, "getComments")?;
            // Without its awards cursor a later page's awards cannot be found.
            let joined = if awards.is_none() && page > 1 {
                NoteAwards::default()
            } else {
                note_awards(api, scope, number, awards)?
            };
            Ok(json!({"comments":with_reactions(found.comments, &joined),
                "nextCursor":comments_cursor(found.next, joined.next.as_deref())}))
        }
        "create" => {
            let title = text("title").trim();
            if title.is_empty() {
                return Err(refused("An issue needs a title."));
            }
            let ids = assignee_ids(api, &input["assignees"])?;
            let body = json!({"title":title,"description":text("body"),
                "labels":joined_names(&input["labels"]),"assignee_ids":ids});
            let answer = raw(
                api,
                &format!("{project}/issues"),
                json!({"method":"POST","body":body}),
            )?;
            let created = parse(&answer, "create")?;
            match (created["iid"].as_u64(), created["web_url"].as_str()) {
                (Some(number), Some(url)) => Ok(json!({"key":number.to_string(),
                    "displayKey":format!("#{number}"),"url":url})),
                _ => Err(unreadable("create")),
            }
        }
        "comment" => {
            let (_, path) = issue()?;
            let body = json!({"body":text("body")});
            write(api, &format!("{path}/notes"), "POST", Some(body))?;
            Ok(Value::Null)
        }
        "update" => {
            let (_, path) = issue()?;
            let mut body = Map::new();
            for (from, to) in [("title", "title"), ("body", "description")] {
                if let Some(value) = input[from].as_str() {
                    body.insert(to.into(), value.into());
                }
            }
            if !input["labels"].is_null() {
                body.insert("labels".into(), joined_names(&input["labels"]).into());
            }
            if !input["assignees"].is_null() {
                let ids = assignee_ids(api, &input["assignees"])?;
                body.insert("assignee_ids".into(), ids.into());
            }
            write(api, &path, "PUT", Some(body.into()))?;
            Ok(Value::Null)
        }
        "setState" => {
            let wanted = text("state");
            let state = states()
                .into_iter()
                .find(|state| state["name"] == wanted)
                .ok_or_else(|| refused(format!("A GitLab issue has no \"{wanted}\" state.")))?;
            let (_, path) = issue()?;
            let event = if state["category"] == "closed" {
                "close"
            } else {
                "reopen"
            };
            write(api, &path, "PUT", Some(json!({"state_event":event})))?;
            Ok(Value::Null)
        }
        "react" => {
            let (_, path) = issue()?;
            react(api, &path, input)?;
            Ok(Value::Null)
        }
        "templates" => list_templates(api, &project),
        "candidates" => candidates(api, &project),
        _ => Err(refused("This server does not serve this issue operation.")),
    }
}

#[cfg(test)]
mod tests;
