//! Forgejo (and Gitea) issues, as `packages/source-control-forgejo`'s `ForgejoIssueTracker`
//! reads and writes them. Forgejo pages by number, so a listing's cursor is the next page; it
//! does not page comments, so their cursor names the oldest one already shown.
use super::Binding;
use super::gitlab::encode;
use super::linear::{Api as Call, Failure};
use serde_json::{Map, Value, json};
use std::path::Path;

mod cli;

pub(crate) use cli::server_of;

pub(crate) const TRACKER: &str = "forgejo";
/// Forgejo's own ceiling on a page, which a self-hosted server may lower.
const PAGE_SIZE: usize = 50;
/// How many pages of a listing with no cursor of its own are read before giving up on the rest.
const MAX_PAGES: u64 = 10;
const REACTIONS: [(&str, &str); 8] = [
    ("thumbs-up", "+1"),
    ("thumbs-down", "-1"),
    ("laugh", "laugh"),
    ("hooray", "hooray"),
    ("confused", "confused"),
    ("heart", "heart"),
    ("rocket", "rocket"),
    ("eyes", "eyes"),
];

/// One API call: the path, and `{method, body}`. Answers `{body, link, total}`.
pub(crate) type Api<'a> = dyn Fn(&str, Value) -> Result<Value, Failure> + Sync + 'a;

pub(crate) fn api(
    host: &str,
    scope: &str,
    cwd: &Path,
) -> impl Fn(&str, Value) -> Result<Value, Failure> + Sync + use<> {
    let (host, scope, cwd) = (host.to_owned(), scope.to_owned(), cwd.to_path_buf());
    move |path, options| cli::send(&cwd, &host, &scope, path, &options)
}

pub(crate) fn api_with_cancel<'a>(
    host: &str,
    scope: &str,
    cwd: &Path,
    cancelled: &'a (dyn Fn() -> bool + Sync),
) -> impl Fn(&str, Value) -> Result<Value, Failure> + Sync + use<'a> {
    let (host, scope, cwd) = (host.to_owned(), scope.to_owned(), cwd.to_path_buf());
    move |path, options| cli::send_with_cancel(&cwd, &host, &scope, path, &options, cancelled)
}

fn is_forgejo_host(host: &str) -> bool {
    host == "codeberg.org"
        || host
            .split('.')
            .any(|label| matches!(label, "forgejo" | "gitea"))
}

/// An issue URL on a Forgejo server, as host, repository path and number. `/issues/` is too
/// generic to believe from a host not named after Forgejo unless a project on it vouches.
pub(super) fn claim(
    value: &str,
    projects: &[(String, Vec<Binding>)],
) -> Option<(String, String, u64)> {
    let url = url::Url::parse(value.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let segments: Vec<&str> = url.path_segments()?.collect();
    let route = segments.iter().rposition(|s| *s == "issues")?;
    let number: u64 = segments.get(route + 1)?.parse().ok().filter(|n| *n > 0)?;
    let scope = &segments[..route];
    if scope.len() < 2 || scope.iter().any(|s| s.is_empty()) {
        return None;
    }
    let hostname = url.host_str()?.to_ascii_lowercase();
    // A link names its server's port; a binding does only when its remote did.
    let authority = url
        .port()
        .map_or_else(|| hostname.clone(), |port| format!("{hostname}:{port}"));
    let hosts = || {
        projects
            .iter()
            .flat_map(|(_, bindings)| bindings)
            .filter(|b| b.tracker == TRACKER)
            .map(|b| b.host.as_str())
    };
    let host = hosts()
        .find(|host| *host == authority)
        .or_else(|| hosts().find(|host| host.split(':').next() == Some(hostname.as_str())))
        .map(str::to_owned)
        .or_else(|| is_forgejo_host(&hostname).then_some(authority))?;
    Some((host, scope.join("/").to_lowercase(), number))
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

fn invalid() -> Failure {
    refused("Forgejo returned an invalid response.")
}

fn not_found() -> Failure {
    failure("not-found", "Forgejo could not find the requested issue.")
}

fn repo_path(scope: &str) -> String {
    let parts: Vec<String> = scope.split('/').map(encode).collect();
    format!("repos/{}", parts.join("/"))
}

fn number_of(key: &str) -> Result<u64, Failure> {
    (!key.starts_with('0') && key.bytes().all(|b| b.is_ascii_digit()))
        .then(|| key.parse().ok())
        .flatten()
        .filter(|n| *n > 0)
        .ok_or_else(not_found)
}

fn body_of(answer: &Value) -> Result<Value, Failure> {
    serde_json::from_str(answer["body"].as_str().unwrap_or_default()).map_err(|_| invalid())
}

fn read(api: &Call, path: &str) -> Result<Value, Failure> {
    body_of(&api(path, json!({}))?)
}

/// Forgejo answers some empty listings with `null`.
fn rows_of(value: Value) -> Result<Vec<Value>, Failure> {
    match value {
        Value::Array(rows) => Ok(rows),
        Value::Null => Ok(Vec::new()),
        _ => Err(invalid()),
    }
}

fn array(api: &Call, path: &str) -> Result<Vec<Value>, Failure> {
    rows_of(read(api, path)?)
}

fn write(api: &Call, path: &str, method: &str, body: Value) -> Result<Value, Failure> {
    api(path, json!({"method":method,"body":body}))
}

/// One page of a listing, and whether another follows. `seen` counts the rows before it, as a
/// server may cap a page below `PAGE_SIZE`.
fn page_of(
    api: &Call,
    path: &str,
    page: u64,
    seen: u64,
    assume_more_without_link: bool,
) -> Result<(Vec<Value>, Option<u64>), Failure> {
    let separator = if path.contains('?') { '&' } else { '?' };
    let answer = api(
        &format!("{path}{separator}limit={PAGE_SIZE}&page={page}"),
        json!({}),
    )?;
    let rows = rows_of(body_of(&answer)?)?;
    let more = !rows.is_empty()
        && match (answer["link"].as_str(), answer["total"].as_u64()) {
            (Some(link), _) => {
                let link = link.to_lowercase();
                link.contains("rel=\"next\"") || link.contains("rel=next")
            }
            _ if assume_more_without_link => true,
            (None, Some(total)) => seen + (rows.len() as u64) < total,
            (None, None) => rows.len() >= PAGE_SIZE,
        };
    Ok((rows, more.then_some(page + 1)))
}

/// A personal owner answers 404 and a token without the organization scope 403: no org labels.
fn org_labels(
    api: &Call,
    scope: &str,
    page: u64,
    seen: u64,
) -> Result<(Vec<Value>, Option<u64>), Failure> {
    let owner = scope.rsplit('/').nth(1).unwrap_or_default();
    let path = format!("orgs/{}/labels", encode(owner));
    match page_of(api, &path, page, seen, false) {
        Err(error) if matches!(error.reason, "not-found" | "forbidden") => Ok((Vec::new(), None)),
        found => found,
    }
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn or_null(value: &Value) -> Value {
    value
        .as_str()
        .filter(|s| !s.is_empty())
        .map_or(Value::Null, Value::from)
}

fn iso(value: &Value) -> Value {
    chrono::DateTime::parse_from_rfc3339(text(value)).map_or_else(
        |_| value.clone(),
        |at| {
            at.to_utc()
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
                .into()
        },
    )
}

fn actor(user: &Value) -> Value {
    user["login"]
        .as_str()
        .filter(|login| !login.is_empty())
        .map_or(Value::Null, |login| {
            json!({"login":login,"name":or_null(&user["full_name"]),
                "avatarUrl":or_null(&user["avatar_url"])})
        })
}

fn items(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn states() -> [Value; 2] {
    [
        json!({"category":"open","name":"Open"}),
        json!({"category":"closed","name":"Closed"}),
    ]
}

fn summary(issue: &Value) -> Result<Value, Failure> {
    let number = issue["number"].as_u64().ok_or_else(invalid)?;
    let required = |key: &str| issue[key].as_str().ok_or_else(invalid);
    let [open, closed] = states();
    Ok(json!({
        "key":number.to_string(),"displayKey":format!("#{number}"),
        "title":required("title")?,"url":required("html_url")?,"author":actor(&issue["user"]),
        "state":if issue["state"] == "closed" { closed } else { open },
        "createdAt":iso(&issue["created_at"]),"updatedAt":iso(&issue["updated_at"]),
        "closedAt":if or_null(&issue["closed_at"]).is_null() { Value::Null }
            else { iso(&issue["closed_at"]) },
        "assignees":items(&issue["assignees"]).map(actor)
            .filter(|a| !a.is_null()).collect::<Vec<_>>(),
        "labels":items(&issue["labels"])
            .map(|label| json!({"name":label["name"],"color":label["color"]}))
            .collect::<Vec<_>>(),
        "commentCount":issue["comments"].as_u64().unwrap_or(0),
    }))
}

pub(crate) fn viewer(api: &Call) -> Result<String, Failure> {
    read(api, "user")?["login"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(invalid)
}

/// An issue-list cursor is `page:rows-before-it`; a bare page is from before rows were counted.
fn issues_cursor(cursor: Option<&Value>) -> Option<(u64, u64)> {
    let Some(cursor) = cursor.filter(|c| !c.is_null()) else {
        return Some((1, 0));
    };
    let cursor = cursor.as_str()?;
    let (page, seen) = match cursor.split_once(':') {
        Some((page, seen)) => (page, Some(seen)),
        None => (cursor, None),
    };
    let digits = |s: &str, most: usize| {
        (!s.is_empty() && s.len() <= most && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse::<u64>().ok())
            .flatten()
    };
    let page = digits(page, 7).filter(|p| *p > 0)?;
    let seen = match seen {
        Some(seen) => digits(seen, 9)?,
        None => (page - 1) * PAGE_SIZE as u64,
    };
    Some((page, seen))
}

pub(crate) fn list(
    api: &Call,
    scope: &str,
    input: &Value,
    viewer: Option<&str>,
    cursor: Option<&Value>,
) -> Result<(Vec<Value>, Value), Failure> {
    let (page, seen) = issues_cursor(cursor)
        .ok_or_else(|| refused("The cursor was not one Forgejo handed out."))?;
    let wanted: Vec<&str> = items(&input["labels"]).filter_map(Value::as_str).collect();
    let involvement = input["involvement"].as_str().unwrap_or("all");
    let assignee = input["assignee"].as_str();
    let mut params = url::form_urlencoded::Serializer::new(String::new());
    params
        .append_pair("type", "issues")
        .append_pair("state", input["state"].as_str().unwrap_or("all"))
        .append_pair(
            "sort",
            if input["sort"] == "created" {
                "latest"
            } else {
                "recentupdate"
            },
        );
    if !wanted.is_empty() {
        params.append_pair("labels", &wanted.join(","));
    }
    let query = text(&input["query"]).trim();
    if !query.is_empty() {
        params.append_pair("q", query);
    }
    let involved = match involvement {
        "assigned" => Some("assigned_by"),
        "authored" => Some("created_by"),
        "mentioned" => Some("mentioned_by"),
        _ => None,
    };
    if let (Some(name), Some(viewer)) = (involved, viewer)
        && !(name == "assigned_by" && assignee.is_some())
    {
        params.append_pair(name, viewer);
    }
    if let Some(assignee) = assignee {
        params.append_pair("assigned_by", assignee);
    }
    // `assigned_by` names one person, so "assigned to me" is kept here beside a named assignee.
    let also = viewer.filter(|_| involvement == "assigned" && assignee.is_some());
    let path = format!("{}/issues?{}", repo_path(scope), params.finish());
    let (rows, next) = page_of(api, &path, page, seen, false)?;
    let next = next.map_or(Value::Null, |next| {
        format!("{next}:{}", seen + rows.len() as u64).into()
    });
    let mut entries = Vec::new();
    for row in rows.iter().filter(|row| row["pull_request"].is_null()) {
        let issue = summary(row)?;
        // Forgejo documents `labels` as matching any of them; every one is what was asked.
        let carries = |label: &&str| items(&issue["labels"]).any(|l| l["name"] == **label);
        let assigned = also.is_none_or(|viewer| {
            items(&issue["assignees"]).any(|a| text(&a["login"]).eq_ignore_ascii_case(viewer))
        });
        if wanted.iter().all(carries) && assigned {
            entries.push(issue);
        }
    }
    Ok((entries, next))
}

fn reactions(raw: &[Value], viewer: &str) -> Vec<Value> {
    REACTIONS
        .iter()
        .filter_map(|(content, emoji)| {
            let matching: Vec<&Value> = raw.iter().filter(|r| r["content"] == *emoji).collect();
            let logins = matching.iter().filter_map(|r| r["user"]["login"].as_str());
            (!matching.is_empty()).then(|| {
                json!({"content":content,"count":matching.len(),
                    "actors":logins.clone().filter(|l| *l != viewer).collect::<Vec<_>>(),
                    "viewerHasReacted":logins.clone().any(|l| l == viewer)})
            })
        })
        .collect()
}

/// A comment's place in the server's order: creation time, then id.
fn comment_key(comment: &Value) -> (i64, u64) {
    let at = chrono::DateTime::parse_from_rfc3339(text(&comment["created_at"]))
        .map_or(0, |at| at.timestamp_millis());
    (at, comment["id"].as_u64().unwrap_or(0))
}

fn comments_cursor(value: &str) -> Option<(i64, u64)> {
    let (at, id) = value.split_once('.')?;
    let canonical = |s: &str| !s.starts_with('+') && (s == "0" || !s.starts_with(['0']));
    (canonical(at) && !at.starts_with("-0") && canonical(id) && id != "0")
        .then(|| Some((at.parse().ok()?, id.parse().ok()?)))
        .flatten()
}

/// Four reads at a time, as Node runs them.
fn each<T: Sync, R: Send>(
    all: &[T],
    at_once: usize,
    run: impl Fn(&T) -> Result<R, Failure> + Sync,
) -> Result<Vec<R>, Failure> {
    let mut found = Vec::with_capacity(all.len());
    for chunk in all.chunks(at_once) {
        let done: Vec<Result<R, Failure>> = std::thread::scope(|threads| {
            let spawned: Vec<_> = chunk
                .iter()
                .map(|one| {
                    let run = &run;
                    threads.spawn(move || run(one))
                })
                .collect();
            spawned
                .into_iter()
                .map(|thread| {
                    thread
                        .join()
                        .unwrap_or_else(|_| Err(refused("The Forgejo read failed.")))
                })
                .collect()
        });
        for one in done {
            found.push(one?);
        }
    }
    Ok(found)
}

/// `/comments` takes no page and answers with every comment, oldest first, so pages are cut here.
fn comments_page(
    api: &Api,
    scope: &str,
    number: u64,
    before: Option<(i64, u64)>,
    viewer: &str,
) -> Result<(Vec<Value>, Value), Failure> {
    let repo = repo_path(scope);
    let mut all = array(api, &format!("{repo}/issues/{number}/comments"))?;
    if let Some(before) = before {
        // `created_at` carries a minute-precision offset that can misorder historical rows, so it
        // is compared only once the boundary comment has been deleted.
        match all
            .iter()
            .position(|row| row["id"].as_u64() == Some(before.1))
        {
            Some(boundary) => all.truncate(boundary),
            None => all.retain(|row| comment_key(row) < before),
        }
    }
    let selected = &all[all.len().saturating_sub(PAGE_SIZE)..];
    let next = selected
        .first()
        .filter(|_| all.len() > selected.len())
        .map_or(Value::Null, |oldest| {
            let (at, id) = comment_key(oldest);
            format!("{at}.{id}").into()
        });
    let comments = each(selected, 4, |comment| {
        let id = comment["id"].as_u64().ok_or_else(invalid)?;
        let found = array(api, &format!("{repo}/issues/comments/{id}/reactions"))?;
        Ok(json!({"id":id.to_string(),"author":actor(&comment["user"]),
            "body":text(&comment["body"]),"createdAt":iso(&comment["created_at"]),
            "url":or_null(&comment["html_url"]),"reactions":reactions(&found, viewer)}))
    })?;
    Ok((comments, next))
}

/// Null for a timeline entry with no kind in the shared vocabulary, which is dropped.
fn event(entry: &Value) -> Option<Value> {
    let detail = |value: &Value| or_null(value);
    let (kind, detail) = match entry["type"].as_str()? {
        "close" => ("closed", Value::Null),
        "reopen" => ("reopened", Value::Null),
        "assignees" => (
            if entry["removed_assignee"] == true {
                "unassigned"
            } else {
                "assigned"
            },
            detail(&entry["assignee"]["login"]),
        ),
        "change_title" => ("renamed", detail(&entry["new_title"])),
        // Forgejo writes `1` into the body of a labelling and nothing into a removal.
        "label" => (
            if entry["body"] == "1" {
                "labeled"
            } else {
                "unlabeled"
            },
            detail(&entry["label"]["name"]),
        ),
        "issue_ref" | "commit_ref" | "comment_ref" | "pull_ref" => (
            "referenced",
            entry["ref_issue"]["number"]
                .as_u64()
                .map_or(Value::Null, |n| format!("#{n}").into()),
        ),
        _ => return None,
    };
    Some(json!({"id":entry["id"].as_u64()?.to_string(),"kind":kind,
        "actor":actor(&entry["user"]),"createdAt":iso(&entry["created_at"]),"detail":detail}))
}

/// Pull requests the timeline shows citing this issue, each read once for its state.
fn linked(api: &Api, scope: &str, timeline: &[Value]) -> Result<Vec<Value>, Failure> {
    let mut cited: Vec<(String, u64)> = Vec::new();
    for entry in timeline {
        let reference = &entry["ref_issue"];
        if entry["type"] != "pull_ref" || reference["pull_request"].is_null() {
            continue;
        }
        let Some(number) = reference["number"].as_u64() else {
            continue;
        };
        // The scope may carry the server's mount path in front of the same repository.
        let repository = match reference["repository"]["full_name"].as_str() {
            Some(named) if !scope.ends_with(&format!("/{named}")) => named,
            _ => scope,
        };
        let found = (repository.to_owned(), number);
        if !cited.contains(&found) {
            cited.push(found);
        }
    }
    let links = each(&cited, 2, |(repository, number)| {
        let path = format!("{}/pulls/{number}", repo_path(repository));
        let pull = match read(api, &path) {
            Err(error) if error.reason == "not-found" => return Ok(None),
            found => found?,
        };
        let state = if pull["merged"] == true {
            "merged"
        } else if pull["state"] == "closed" {
            "closed"
        } else {
            "open"
        };
        // The timeline cites a pull request without saying whether it closes the issue.
        Ok(Some(json!({"repository":repository,"number":number,
            "title":pull["title"].as_str().ok_or_else(invalid)?,
            "url":pull["html_url"].as_str().ok_or_else(invalid)?,
            "state":state,"isDraft":pull["draft"] == true,"closesIssue":false})))
    })?;
    Ok(links.into_iter().flatten().collect())
}

/// The issues API answers for a pull request's number too; that is not an issue here.
fn issue_at(api: &Call, path: &str) -> Result<Value, Failure> {
    let issue = read(api, path)?;
    if !issue["pull_request"].is_null() {
        return Err(not_found());
    }
    Ok(issue)
}

pub(crate) fn detail(api: &Api, scope: &str, key: &str) -> Result<Value, Failure> {
    let number = number_of(key)?;
    let repo = repo_path(scope);
    let path = format!("{repo}/issues/{number}");
    let found = issue_at(api, &path)?;
    let repository = read(api, &repo)?;
    let login = viewer(api)?;
    let mut timeline = Vec::new();
    let mut page = Some(1);
    while let Some(at) = page.filter(|at| *at <= MAX_PAGES) {
        // `/timeline` omits Link and sets X-Total-Count to the page length, not the full list.
        let (rows, next) = page_of(api, &format!("{path}/timeline"), at, 0, true)?;
        timeline.extend(rows);
        page = next;
    }
    let own = array(api, &format!("{path}/reactions"))?;
    let (comments, cursor) = comments_page(api, scope, number, None, &login)?;
    let links = linked(api, scope, &timeline)?;
    // An author may edit and close their own; an archived repository takes everything away, and
    // a locked issue takes commenting away from anyone without push.
    let active = repository["archived"] != true;
    let push = repository["permissions"]["push"] == true;
    let edit = active && (push || found["user"]["login"].as_str() == Some(login.as_str()));
    let mut issue = summary(&found)?;
    for (key, value) in [
        ("body", text(&found["body"]).into()),
        ("viewer", login.as_str().into()),
        (
            "viewerPermissions",
            json!({"setState":edit,"comment":active && (found["is_locked"] != true || push),
                "edit":edit,"labels":active && push,"assignees":active && push}),
        ),
        ("states", states().to_vec().into()),
        ("reactions", reactions(&own, &login).into()),
        ("comments", comments.into()),
        ("commentsCursor", cursor),
        (
            "events",
            timeline.iter().filter_map(event).collect::<Vec<_>>().into(),
        ),
        ("linkedPullRequests", links.into()),
    ] {
        issue[key] = value;
    }
    Ok(issue)
}

/// Names resolve to repository labels first, then org labels; an unknown name refuses the write.
fn label_ids(api: &Call, scope: &str, names: &Value) -> Result<Vec<u64>, Failure> {
    let mut wanted: Vec<&str> = items(names).filter_map(Value::as_str).collect();
    wanted.sort_unstable();
    wanted.dedup();
    let mut ids: Vec<(&str, u64)> = Vec::new();
    for from_org in [false, true] {
        let mut seen = 0;
        let mut page = Some(1);
        while let Some(at) = page.filter(|at| *at <= MAX_PAGES && ids.len() < wanted.len()) {
            let (rows, next) = if from_org {
                org_labels(api, scope, at, seen)?
            } else {
                let path = format!("{}/labels", repo_path(scope));
                page_of(api, &path, at, seen, false)?
            };
            seen += rows.len() as u64;
            page = next;
            for label in &rows {
                if let Some(name) = wanted.iter().find(|name| label["name"] == **name)
                    && let Some(id) = label["id"].as_u64()
                    && !ids.iter().any(|(found, _)| found == name)
                {
                    ids.push((name, id));
                }
            }
        }
    }
    if ids.len() < wanted.len() {
        return Err(refused("Forgejo found no label by one of the names given."));
    }
    Ok(ids.into_iter().map(|(_, id)| id).collect())
}

fn template(raw: &Value) -> Option<Value> {
    // Only markdown templates carry a body; a YAML form is a questionnaire this cannot flatten.
    let key = raw["file_name"].as_str()?.trim();
    if !key.to_lowercase().ends_with(".md") {
        return None;
    }
    let name = raw["name"]
        .as_str()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .unwrap_or(key);
    let list = |value: &Value| value.as_array().cloned().unwrap_or_default();
    Some(
        json!({"key":key,"name":name,"about":text(&raw["about"]),"title":text(&raw["title"]),
        "body":text(&raw["content"]),"labels":list(&raw["labels"]),
        "assignees":list(&raw["assignees"])}),
    )
}

fn templates(api: &Call, scope: &str) -> Result<Value, Failure> {
    let repo = repo_path(scope);
    let found = array(api, &format!("{repo}/issue_templates"))?;
    // A repository with no config leaves the blank issue where Forgejo puts it.
    let blank = match read(api, &format!("{repo}/issue_config")) {
        Ok(config) => config["blank_issues_enabled"] != false,
        Err(error) if matches!(error.reason, "not-found" | "failed" | "forbidden") => true,
        Err(error) => return Err(error),
    };
    Ok(
        json!({"templates":found.iter().filter_map(template).collect::<Vec<_>>(),
        "blankIssuesEnabled":blank}),
    )
}

fn candidates(api: &Call, scope: &str) -> Result<Value, Failure> {
    let repo = repo_path(scope);
    let (own, more) = page_of(api, &format!("{repo}/labels"), 1, 0, false)?;
    let (org, org_more) = org_labels(api, scope, 1, 0)?;
    let people = array(api, &format!("{repo}/assignees"))?;
    let mut labels: Vec<Value> = Vec::new();
    for label in own.iter().chain(&org) {
        if !labels.iter().any(|found| found["name"] == label["name"]) {
            labels.push(json!({"name":label["name"],"color":label["color"],
                "description":label["description"]}));
        }
    }
    let assignees: Vec<Value> = people
        .iter()
        .filter_map(|user| {
            let mut found = actor(user);
            (!found.is_null()).then(|| {
                found["id"] = found["login"].clone();
                found
            })
        })
        .collect();
    Ok(json!({"labels":labels,"assignees":assignees,
        "truncated":more.is_some() || org_more.is_some()}))
}

/// One `issues.*` operation on a repository, by the name after `issues.`.
pub(crate) fn run(name: &str, scope: &str, input: &Value, api: &Api) -> Result<Value, Failure> {
    let field = |key: &str| text(&input[key]);
    let repo = repo_path(scope);
    let issue = || -> Result<(u64, String), Failure> {
        let number = number_of(field("key"))?;
        Ok((number, format!("{repo}/issues/{number}")))
    };
    match name {
        "detail" => detail(api, scope, field("key")),
        "comments" => {
            let before = comments_cursor(field("cursor"))
                .ok_or_else(|| refused("The cursor was not one Forgejo handed out."))?;
            let (number, _) = issue()?;
            let login = viewer(api)?;
            let (comments, next) = comments_page(api, scope, number, Some(before), &login)?;
            Ok(json!({"comments":comments,"nextCursor":next}))
        }
        "create" => {
            let labels = label_ids(api, scope, &input["labels"])?;
            let answer = write(
                api,
                &format!("{repo}/issues"),
                "POST",
                json!({"title":field("title"),"body":field("body"),"labels":labels,
                    "assignees":items(&input["assignees"]).collect::<Vec<_>>()}),
            )?;
            let created = body_of(&answer)?;
            match (created["number"].as_u64(), created["html_url"].as_str()) {
                (Some(number), Some(url)) => Ok(json!({"key":number.to_string(),
                    "displayKey":format!("#{number}"),"url":url})),
                _ => Err(invalid()),
            }
        }
        "comment" => {
            let (_, path) = issue()?;
            let body = json!({"body":field("body")});
            write(api, &format!("{path}/comments"), "POST", body)?;
            Ok(Value::Null)
        }
        "update" => {
            let (_, path) = issue()?;
            // Resolved before anything is written, so an unknown label changes nothing.
            let labels = (!input["labels"].is_null())
                .then(|| label_ids(api, scope, &input["labels"]))
                .transpose()?;
            let mut body = Map::new();
            for key in ["title", "body", "assignees"] {
                if !input[key].is_null() {
                    body.insert(key.into(), input[key].clone());
                }
            }
            if !body.is_empty() {
                write(api, &path, "PATCH", body.into())?;
            }
            if let Some(labels) = labels {
                let body = json!({"labels":labels});
                write(api, &format!("{path}/labels"), "PUT", body)?;
            }
            Ok(Value::Null)
        }
        "setState" => {
            let wanted = field("state");
            let state = states()
                .into_iter()
                .find(|state| state["name"] == wanted)
                .ok_or_else(|| refused(format!("A Forgejo issue has no \"{wanted}\" state.")))?;
            let (_, path) = issue()?;
            write(api, &path, "PATCH", json!({"state":state["category"]}))?;
            Ok(Value::Null)
        }
        "react" => {
            let (_, path) = issue()?;
            let target = match input["subjectId"].as_str() {
                None => format!("{path}/reactions"),
                Some(id) => {
                    number_of(id)
                        .map_err(|_| refused("The comment id names no Forgejo comment."))?;
                    format!("{repo}/issues/comments/{id}/reactions")
                }
            };
            let (_, emoji) = REACTIONS
                .iter()
                .find(|(content, _)| input["content"] == *content)
                .ok_or_else(|| refused("Forgejo has no such reaction."))?;
            let method = if input["reacted"] != false {
                "POST"
            } else {
                "DELETE"
            };
            write(api, &target, method, json!({"content":emoji}))?;
            Ok(Value::Null)
        }
        "templates" => templates(api, scope),
        "candidates" => candidates(api, scope),
        _ => Err(refused("Forgejo has no such issue operation.")),
    }
}

#[cfg(test)]
mod tests;
