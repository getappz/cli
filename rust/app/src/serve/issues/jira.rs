//! Node's `packages/issue-tracker-jira`: Jira Cloud's REST API (v3) and the tracker over it. A
//! scope is a project key (`ENG`) and an issue key its own (`ENG-123`).
//!
//! An operation is `METHOD /path?query` with its JSON body, and `origin`, which answers with the
//! site issues are linked on without a request.
use super::linear::{Api, Failure};
use base64::Engine as _;
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

mod adf;

pub(crate) const TRACKER: &str = "jira";
pub(crate) const HOST: &str = "atlassian.net";

const PAGE: usize = 100;
/// Pages read of a list that only feeds a picker; past it the list is reported truncated.
const MAX_PAGES: usize = 5;
const COMMENTS_PAGE: u64 = 50;
const ISSUE_FIELDS: [&str; 9] = [
    "summary",
    "status",
    "project",
    "reporter",
    "assignee",
    "labels",
    "created",
    "updated",
    "resolutiondate",
];

fn fail(reason: &'static str, detail: impl Into<String>) -> Failure {
    Failure {
        reason,
        detail: detail.into(),
        retry_at: None,
    }
}

fn failed(detail: impl Into<String>) -> Failure {
    fail("failed", detail)
}

fn not_found() -> Failure {
    fail(
        "not-found",
        "Jira has no issue by that key, or this account cannot see it.",
    )
}

/// `acme`, `acme.atlassian.net` or any page of the site, as the origin requests go to. Https
/// only: the email and token ride on every request.
pub(crate) fn site_origin(site: &str) -> Option<String> {
    let site = site.trim();
    let bare = !site.is_empty() && site.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    let named = if bare {
        format!("{site}.atlassian.net")
    } else {
        site.to_owned()
    };
    let url = if named.contains("://") {
        named
    } else {
        format!("https://{named}")
    };
    let url = url::Url::parse(&url).ok()?;
    (url.scheme() == "https" && url.host_str()?.contains('.'))
        .then(|| url.origin().ascii_serialization())
}

/// A stored credential: the token with the site and account email saved beside it.
struct Credential {
    origin: String,
    authorization: String,
}

fn credential(token: &str, fields: &Value) -> Result<Credential, Failure> {
    let origin = site_origin(fields["site"].as_str().unwrap_or_default()).ok_or_else(|| {
        fail(
            "unauthenticated",
            "Enter the Jira site as yourteam.atlassian.net.",
        )
    })?;
    let email = fields["email"].as_str().unwrap_or_default().trim();
    if email.is_empty() {
        return Err(fail("unauthenticated", "Enter the Jira account's email."));
    }
    let basic = base64::engine::general_purpose::STANDARD.encode(format!("{email}:{token}"));
    Ok(Credential {
        origin,
        authorization: format!("Basic {basic}"),
    })
}

/// What Jira wrote about a refusal, which it writes for people.
fn said(body: &Value) -> Option<String> {
    let listed = body["errorMessages"].as_array().into_iter().flatten();
    let keyed = body["errors"].as_object().into_iter().flat_map(Map::values);
    listed
        .chain(keyed)
        .chain(std::iter::once(&body["message"]))
        .filter_map(Value::as_str)
        .map(str::trim)
        .find(|message| !message.is_empty())
        .map(str::to_owned)
}

fn refusal(status: u16, body: &Value, retry_after: Option<&str>, now: u64) -> Failure {
    match status {
        429 => {
            let mut failure = fail("rate-limited", "Jira's rate limit was reached.");
            failure.retry_at = retry_after
                .and_then(|after| after.trim().parse::<u64>().ok())
                .map(|seconds| now.saturating_add(seconds.saturating_mul(1000)));
            failure
        }
        401 => fail("unauthenticated", "Jira rejected the email or API token."),
        404 => fail(
            "not-found",
            said(body).unwrap_or_else(|| "Jira has nothing at that address.".into()),
        ),
        _ => failed(said(body).unwrap_or_else(|| {
            if status == 403 {
                "This Jira account is not allowed to do that.".into()
            } else {
                format!("Jira returned HTTP {status}.")
            }
        })),
    }
}

fn request(site: &Credential, operation: &str, body: Value) -> Result<Value, Failure> {
    if operation == "origin" {
        return Ok(site.origin.clone().into());
    }
    let (method, path) = operation.split_once(' ').unwrap_or(("GET", operation));
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(30))
        .redirects(0)
        .build();
    let request = agent
        .request(method, &format!("{}{path}", site.origin))
        .set("authorization", &site.authorization)
        .set("accept", "application/json");
    let sent = if body.is_null() {
        request.call()
    } else {
        request
            .set("content-type", "application/json")
            .send_string(&body.to_string())
    };
    let response = match sent {
        Ok(response) | Err(ureq::Error::Status(_, response)) => response,
        Err(ureq::Error::Transport(_)) => return Err(failed("Jira could not be reached.")),
    };
    let status = response.status();
    let retry_after = response.header("retry-after").map(str::to_owned);
    // A write answers 204 with no body.
    if status == 204 {
        return Ok(Value::Null);
    }
    let answer = response
        .into_string()
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok());
    if !(200..300).contains(&status) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_millis() as u64);
        return Err(refusal(
            status,
            &answer.unwrap_or_default(),
            retry_after.as_deref(),
            now,
        ));
    }
    answer.ok_or_else(|| failed("Jira returned an unexpected body."))
}

/// The operations of one credential as it is stored.
pub(crate) fn connected(
    stored: Result<String, Failure>,
) -> impl Fn(&str, Value) -> Result<Value, Failure> {
    let site = stored.and_then(|stored| {
        let stored: Value = serde_json::from_str(&stored).unwrap_or_default();
        let token = stored["token"].as_str().unwrap_or_default();
        credential(token, &stored["fields"])
    });
    move |operation, body| match &site {
        Ok(site) => request(site, operation, body),
        Err(failure) => Err(failure.clone()),
    }
}

/// The operations of one saved account.
pub(crate) fn api(
    dir: &Path,
    account: Option<&str>,
) -> impl Fn(&str, Value) -> Result<Value, Failure> + use<> {
    let stored = std::fs::read_to_string(
        dir.join("secrets")
            .join(format!("{}.bin", secret_name(account))),
    )
    .map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            fail("unauthenticated", "Jira is not connected on this server.")
        } else {
            failed("The stored credential could not be read.")
        }
    });
    connected(stored)
}

/// Node's `issueTrackerSecretName`; the first account has no id.
pub(crate) fn secret_name(account: Option<&str>) -> String {
    // base64url("jira")
    match account {
        None => "issue-tracker-amlyYQ-token".to_owned(),
        Some(account) => format!("issue-tracker-amlyYQ-account-{account}-token"),
    }
}

pub(crate) fn capabilities() -> Value {
    json!({"create":true,"edit":true,"comment":true,"labels":true,"assignees":true,
        "reactions":false,"templates":false,"linkedPullRequests":false,"events":true,
        "search":true,"internalComments":true})
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn list_of(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn encoded(value: &str) -> String {
    percent_encoding::utf8_percent_encode(value, percent_encoding::NON_ALPHANUMERIC).to_string()
}

fn get(api: &Api, path: &str, query: &[(&str, &str)]) -> Result<Value, Failure> {
    let pairs = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(query)
        .finish();
    api(&format!("GET {path}?{pairs}"), Value::Null)
}

/// Reads `startAt` pages until Jira has no more or the cap is reached. A `filtered` endpoint
/// drops entries after paging, so only an empty page ends it.
fn paged(
    api: &Api,
    path: &str,
    query: &[(&str, &str)],
    field: Option<&str>,
    filtered: bool,
) -> Result<(Vec<Value>, bool), Failure> {
    let mut items = Vec::new();
    for page in 0..MAX_PAGES {
        let start = (page * PAGE).to_string();
        let size = PAGE.to_string();
        let mut query = query.to_vec();
        query.extend([("startAt", start.as_str()), ("maxResults", size.as_str())]);
        let mut answer = get(api, path, &query)?;
        let batch = match field {
            Some(field) => answer[field].take(),
            None => answer,
        };
        let batch = list_of(&batch);
        items.extend_from_slice(batch);
        if batch.len() < if filtered { 1 } else { PAGE } {
            return Ok((items, false));
        }
    }
    Ok((items, true))
}

fn assignable(
    api: &Api,
    project: &str,
    filter: Option<(&str, &str)>,
) -> Result<(Vec<Value>, bool), Failure> {
    let mut query = vec![("project", project)];
    query.extend(filter);
    paged(
        api,
        "/rest/api/3/user/assignable/search",
        &query,
        None,
        true,
    )
}

fn find_users(api: &Api, query: &str) -> Result<Vec<Value>, Failure> {
    let found = get(
        api,
        "/rest/api/3/user/search",
        &[("query", query), ("maxResults", "20")],
    )?;
    Ok(list_of(&found).to_vec())
}

fn myself(api: &Api) -> Result<Value, Failure> {
    api("GET /rest/api/3/myself", Value::Null)
}

/// The login is the display name, which is all Jira Cloud shows of a person.
fn login(user: &Value) -> &str {
    let name = text(&user["displayName"]).trim();
    if name.is_empty() {
        text(&user["accountId"])
    } else {
        name
    }
}

pub(crate) fn viewer(api: &Api) -> Result<String, Failure> {
    myself(api).map(|me| login(&me).to_owned())
}

/// Who the credential signs in as, its site, and the projects it reaches.
pub(crate) fn probe(api: &Api) -> Result<Value, Failure> {
    let me = myself(api)?;
    let (projects, _) = paged(
        api,
        "/rest/api/3/project/search",
        &[("orderBy", "name")],
        Some("values"),
        false,
    )?;
    let account = ["displayName", "emailAddress", "accountId"]
        .iter()
        .map(|key| text(&me[*key]).trim())
        .find(|value| !value.is_empty());
    let origin = api("origin", Value::Null)?;
    let workspace = url::Url::parse(text(&origin))
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned));
    let scopes: Vec<Value> = projects
        .iter()
        .filter(|p| !text(&p["key"]).trim().is_empty() && !text(&p["name"]).trim().is_empty())
        .map(|p| json!({"key":p["key"],"name":p["name"]}))
        .collect();
    Ok(json!({"account":account,"workspace":workspace,"scopes":scopes}))
}

/// Jira writes `+0000` where ISO 8601 has `+00:00`.
fn iso(value: &Value) -> String {
    let value = text(value);
    chrono::DateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%.f%z")
        .or_else(|_| chrono::DateTime::parse_from_rfc3339(value))
        .map(|at| {
            at.with_timezone(&chrono::Utc)
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        })
        .unwrap_or_else(|_| value.to_owned())
}

fn is_closed(status: &Value) -> bool {
    status["statusCategory"]["key"] == "done"
}

fn to_state(status: &Value) -> Value {
    json!({"category":if is_closed(status) { "closed" } else { "open" },"name":status["name"]})
}

fn to_actor(user: &Value) -> Value {
    let mut actor = json!({"login":login(user),"name":user["displayName"],
        "avatarUrl":user["avatarUrls"]["48x48"]});
    if user["accountType"] == "app" {
        actor["isBot"] = true.into();
    }
    actor
}

fn actor_of(user: &Value) -> Value {
    if user.is_null() {
        Value::Null
    } else {
        to_actor(user)
    }
}

fn summary(issue: &Value, origin: &str, comments: u64) -> Value {
    let fields = &issue["fields"];
    let key = text(&issue["key"]);
    let closed = is_closed(&fields["status"]) && !fields["resolutiondate"].is_null();
    let assignee = &fields["assignee"];
    json!({"key":key,"displayKey":key,"title":fields["summary"],
        "url":format!("{origin}/browse/{key}"),"author":actor_of(&fields["reporter"]),
        "state":to_state(&fields["status"]),"createdAt":iso(&fields["created"]),
        "updatedAt":iso(&fields["updated"]),
        "closedAt":closed.then(|| iso(&fields["resolutiondate"])),
        "assignees":(!assignee.is_null()).then(|| to_actor(assignee)).into_iter()
            .collect::<Vec<_>>(),
        "labels":list_of(&fields["labels"]).iter()
            .map(|name| json!({"name":name,"color":null})).collect::<Vec<_>>(),
        "commentCount":comments})
}

/// Where the issue stands and everywhere its workflow lets this account move it, in board order.
fn states(issue: &Value) -> Vec<Value> {
    let transitions = list_of(&issue["transitions"]);
    if transitions.is_empty() {
        return Vec::new();
    }
    let mut all: Vec<&Value> = Vec::new();
    for status in std::iter::once(&issue["fields"]["status"])
        .chain(transitions.iter().map(|transition| &transition["to"]))
    {
        match all.iter_mut().find(|seen| seen["name"] == status["name"]) {
            Some(seen) => *seen = status,
            None => all.push(status),
        }
    }
    all.sort_by_key(|status| match text(&status["statusCategory"]["key"]) {
        "new" => 0,
        "done" => 2,
        _ => 1,
    });
    all.into_iter().map(to_state).collect()
}

fn comment(found: &Value, issue_url: &str) -> Value {
    let id = text(&found["id"]);
    let mut comment = json!({"id":id,"author":actor_of(&found["author"]),
        "body":adf::to_markdown(&found["body"]),"createdAt":iso(&found["created"]),
        "url":format!("{issue_url}?focusedCommentId={id}")});
    if found["jsdPublic"] == false {
        comment["internal"] = true.into();
    }
    comment
}

/// Jira records a resolution beside the status change that closes or reopens an issue.
fn events(histories: &[Value]) -> Vec<Value> {
    let mut events = Vec::new();
    for entry in histories {
        let mut add = |kind: &str, detail: &str, suffix: String| {
            let detail = Some(detail.trim()).filter(|d| !d.is_empty());
            events.push(
                json!({"id":format!("{}:{suffix}", text(&entry["id"])),"kind":kind,
                "actor":actor_of(&entry["author"]),"createdAt":iso(&entry["created"]),
                "detail":detail}),
            );
        };
        let items = list_of(&entry["items"]);
        let resolution = items.iter().find(|item| item["field"] == "resolution");
        for (index, item) in items.iter().enumerate() {
            let from = item["fromString"].as_str();
            let to = item["toString"].as_str();
            match text(&item["field"]) {
                "status" => {
                    let kind = match resolution {
                        None => "state-changed",
                        Some(found) if !found["toString"].is_null() => "closed",
                        Some(_) => "reopened",
                    };
                    add(kind, to.unwrap_or_default(), format!("status{index}"));
                }
                "labels" => {
                    let words = |value: Option<&str>| {
                        let mut seen = BTreeSet::new();
                        value
                            .unwrap_or_default()
                            .split_whitespace()
                            .filter(|word| seen.insert(word.to_string()))
                            .map(str::to_owned)
                            .collect::<Vec<_>>()
                    };
                    let (before, after) = (words(from), words(to));
                    for label in after.iter().filter(|l| !before.contains(l)) {
                        add("labeled", label, format!("label+{label}"));
                    }
                    for label in before.iter().filter(|l| !after.contains(l)) {
                        add("unlabeled", label, format!("label-{label}"));
                    }
                }
                "assignee" => {
                    if let Some(from) = from {
                        add("unassigned", from, format!("unassigned{index}"));
                    }
                    if let Some(to) = to {
                        add("assigned", to, format!("assigned{index}"));
                    }
                }
                "summary" => {
                    if let Some(to) = to {
                        add("renamed", to, format!("summary{index}"));
                    }
                }
                _ => {}
            }
        }
    }
    events
}

/// A JQL string literal.
fn quoted(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

fn same_text(a: &Value, b: &str) -> bool {
    a.as_str()
        .is_some_and(|a| a.trim().to_lowercase() == b.trim().to_lowercase())
}

fn matches_user(user: &Value, named: &str) -> bool {
    user["accountId"] == named
        || same_text(&user["displayName"], named)
        || same_text(&user["emailAddress"], named)
}

fn project_key(scope: &str) -> String {
    scope.trim().to_ascii_uppercase()
}

/// `ENG-12`, in upper case.
fn issue_key(key: &str) -> Option<String> {
    let key = key.trim().to_ascii_uppercase();
    let (project, number) = key.split_once('-')?;
    let named = project.starts_with(|c: char| c.is_ascii_uppercase())
        && project
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_');
    let numbered = !number.starts_with('0')
        && !number.is_empty()
        && number.bytes().all(|b| b.is_ascii_digit());
    (named && numbered).then_some(key)
}

/// The key a write names, refused unless it is one of the bound project's.
fn project_issue(scope: &str, key: &str) -> Result<String, Failure> {
    let key = issue_key(key).ok_or_else(not_found)?;
    let project = project_key(scope);
    if !key.starts_with(&format!("{project}-")) {
        return Err(failed(format!(
            "{key} does not belong to Jira project {project}."
        )));
    }
    Ok(key)
}

/// `https://<site>.atlassian.net/browse/<PROJECT>-<n>`, as the site, project and key.
pub(crate) fn parse_url(value: &str) -> Option<(String, String, String)> {
    let url = url::Url::parse(value.trim()).ok()?;
    let site = url.host_str()?.to_ascii_lowercase();
    if url.scheme() != "https" || !site.ends_with(".atlassian.net") {
        return None;
    }
    let mut segments = url.path_segments()?;
    if segments.next() != Some("browse") {
        return None;
    }
    let key = segments.next()?;
    let issue = issue_key(key).filter(|issue| issue == key)?;
    let project = issue.split_once('-')?.0.to_owned();
    Some((site, project, issue))
}

/// One page of a project's issues, and the cursor after it.
pub(crate) fn list(
    api: &Api,
    scope: &str,
    input: &Value,
    cursor: Option<&Value>,
    limit: u64,
) -> Result<(Vec<Value>, Value), Failure> {
    let project = project_key(scope);
    let origin = api("origin", Value::Null)?;
    // The filter names a person as issues do; JQL is only exact about an account id.
    let assignee = match input["assignee"].as_str() {
        None => None,
        Some(named) => Some(
            find_users(api, named)?
                .iter()
                .find(|user| same_text(&user["displayName"], named))
                .and_then(|user| user["accountId"].as_str())
                .unwrap_or(named)
                .to_owned(),
        ),
    };
    let query = input["query"].as_str();
    // `ENG-12`, `#12` or `12` also asks for that one issue of this project.
    let reference = query.and_then(|query| {
        let query = query.trim().to_ascii_uppercase();
        let digits = query
            .strip_prefix(&format!("{project}-"))
            .or_else(|| query.strip_prefix('#'))
            .unwrap_or(&query);
        let number = !digits.starts_with('0')
            && !digits.is_empty()
            && digits.bytes().all(|b| b.is_ascii_digit());
        number.then(|| format!("{project}-{digits}"))
    });
    let jql = |with_reference: bool| {
        let mut clauses = vec![format!("project = {}", quoted(&project))];
        match input["state"].as_str() {
            Some("all") => {}
            Some("closed") => clauses.push("statusCategory = Done".into()),
            _ => clauses.push("statusCategory != Done".into()),
        }
        clauses.extend(match input["involvement"].as_str() {
            Some("assigned") => Some("assignee = currentUser()".to_owned()),
            Some("authored") => Some("reporter = currentUser()".to_owned()),
            // Jira cannot search for mentions of a person; watching is the nearest it keeps.
            Some("mentioned") => Some("watcher = currentUser()".to_owned()),
            _ => None,
        });
        clauses.extend(
            assignee
                .as_ref()
                .map(|a| format!("assignee = {}", quoted(a))),
        );
        for label in list_of(&input["labels"]) {
            clauses.push(format!("labels = {}", quoted(text(label))));
        }
        if let Some(query) = query {
            clauses.push(match &reference {
                Some(key) if with_reference => {
                    format!("(text ~ {} OR key = {})", quoted(query), quoted(key))
                }
                _ => format!("text ~ {}", quoted(query)),
            });
        }
        let sort = if input["sort"] == "created" {
            "created"
        } else {
            "updated"
        };
        format!("{} ORDER BY {sort} DESC", clauses.join(" AND "))
    };
    let search = |with_reference: bool| {
        let mut body = json!({"jql":jql(with_reference),"maxResults":limit,
            "fields":ISSUE_FIELDS});
        if let Some(token) = cursor.and_then(Value::as_str) {
            body["nextPageToken"] = token.into();
        }
        api("POST /rest/api/3/search/jql", body)
    };
    let page = match search(true) {
        // Jira refuses the whole query over a key that names no issue.
        Err(error) if reference.is_some() && error.reason == "failed" => search(false),
        other => other,
    }?;
    let issues = list_of(&page["issues"])
        .iter()
        .map(|issue| summary(issue, text(&origin), 0))
        .collect();
    Ok((issues, page["nextPageToken"].clone()))
}

fn issue(api: &Api, key: &str) -> Result<Value, Failure> {
    let mut fields = ISSUE_FIELDS.to_vec();
    fields.push("description");
    get(
        api,
        &format!("/rest/api/3/issue/{}", encoded(key)),
        &[
            ("fields", &fields.join(",")),
            ("expand", "transitions,changelog"),
        ],
    )
}

fn comments(api: &Api, key: &str, start: u64) -> Result<Value, Failure> {
    get(
        api,
        &format!("/rest/api/3/issue/{}/comment", encoded(key)),
        &[
            ("startAt", &start.to_string()),
            ("maxResults", &COMMENTS_PAGE.to_string()),
            ("orderBy", "-created"),
        ],
    )
}

/// The tracker's detail; the caller adds the project it was read through.
pub(crate) fn detail(api: &Api, key: &str) -> Result<Value, Failure> {
    let key = issue_key(key).ok_or_else(not_found)?;
    let origin = api("origin", Value::Null)?;
    let found = issue(api, &key)?;
    let page = comments(api, &key, 0)?;
    let allowed = get(
        api,
        "/rest/api/3/mypermissions",
        &[
            ("issueKey", &key),
            (
                "permissions",
                "TRANSITION_ISSUES,ADD_COMMENTS,EDIT_ISSUES,ASSIGN_ISSUES",
            ),
        ],
    )
    .ok();
    let may = |name: &str| {
        allowed
            .as_ref()
            .is_none_or(|all| all["permissions"][name]["havePermission"] == true)
    };
    let me = viewer(api).ok();
    let total = page["total"].as_u64().unwrap_or(0);
    let found_comments = list_of(&page["comments"]);
    let mut detail = summary(&found, text(&origin), total);
    let url = text(&detail["url"]).to_owned();
    let read = found_comments.len() as u64;
    let rest = json!({
        "body":adf::to_markdown(&found["fields"]["description"]),
        "viewer":me,
        "viewerPermissions":{"setState":may("TRANSITION_ISSUES"),"comment":may("ADD_COMMENTS"),
            "edit":may("EDIT_ISSUES"),"labels":may("EDIT_ISSUES"),
            "assignees":may("ASSIGN_ISSUES")},
        "states":states(&found),
        "comments":found_comments.iter().map(|c| comment(c, &url)).collect::<Vec<_>>(),
        "commentsCursor":(total > read).then(|| read.to_string()),
        "events":events(list_of(&found["changelog"]["histories"])),
        "linkedPullRequests":[],
    });
    if let (Some(detail), Value::Object(rest)) = (detail.as_object_mut(), rest) {
        detail.extend(rest);
    }
    if found["fields"]["project"]["projectTypeKey"] == "service_desk" {
        detail["commentAudiences"] = true.into();
    }
    Ok(detail)
}

/// A Jira label has no spaces.
fn label_names(labels: &Value) -> Result<Vec<String>, Failure> {
    list_of(labels)
        .iter()
        .map(|label| {
            let label = text(label);
            if label.trim().chars().any(char::is_whitespace) {
                Err(failed(format!("A Jira label has no spaces: \"{label}\".")))
            } else {
                Ok(label.trim().to_owned())
            }
        })
        .collect()
}

/// The account a client named by display name, email or id, among those the project assigns.
fn account_id(api: &Api, scope: &str, assignees: &Value) -> Result<Option<String>, Failure> {
    let named = match list_of(assignees) {
        [] => return Ok(None),
        [one] => text(one),
        _ => return Err(failed("A Jira issue has one assignee at most.")),
    };
    let project = project_key(scope);
    let (users, _) = assignable(api, &project, None)?;
    let find = |users: &[Value]| {
        users
            .iter()
            .find(|user| matches_user(user, named))
            .and_then(|user| user["accountId"].as_str())
            .map(str::to_owned)
    };
    // Jira hides users after paging, so the pages read never prove someone is missing.
    let mut found = find(&users);
    if found.is_none() {
        found = find(&find_users(api, named)?);
    }
    // A picker search past the pages read sends an account id, which user search does not match.
    if found.is_none() && !named.chars().any(|c| c.is_whitespace() || c == '@') {
        let (users, _) = assignable(api, &project, Some(("accountId", named)))?;
        found = users
            .iter()
            .any(|user| user["accountId"] == named)
            .then(|| named.to_owned());
    }
    found.map(Some).ok_or_else(|| {
        failed(format!(
            "\"{named}\" cannot be assigned issues in this Jira project."
        ))
    })
}

fn create(api: &Api, scope: &str, input: &Value) -> Result<Value, Failure> {
    let title = text(&input["title"]).trim();
    if title.is_empty() {
        return Err(failed("An issue needs a title."));
    }
    let project = project_key(scope);
    let origin = api("origin", Value::Null)?;
    let types = get(
        api,
        &format!(
            "/rest/api/3/issue/createmeta/{}/issuetypes",
            encoded(&project)
        ),
        &[("maxResults", &PAGE.to_string())],
    )?;
    let labels = label_names(&input["labels"])?;
    let assignee = account_id(api, scope, &input["assignees"])?;
    // Jira files nothing without a type; a Task is the one nearly every project has.
    let types = list_of(&types["issueTypes"]);
    let kind = types
        .iter()
        .find(|kind| kind["name"] == "Task")
        .or_else(|| types.iter().find(|kind| kind["subtask"] != true))
        .ok_or_else(|| {
            failed(format!(
                "Jira project {project} has no issue type this account can create."
            ))
        })?;
    let mut fields = json!({"project":{"key":project},"issuetype":{"id":kind["id"]},
        "summary":title});
    let body = text(&input["body"]);
    if !body.trim().is_empty() {
        fields["description"] = adf::from_markdown(body);
    }
    if !labels.is_empty() {
        fields["labels"] = labels.into();
    }
    if let Some(assignee) = assignee {
        fields["assignee"] = json!({"accountId":assignee});
    }
    let created = api("POST /rest/api/3/issue", json!({"fields":fields}))?;
    let key = text(&created["key"]);
    Ok(json!({"key":key,"displayKey":key,"url":format!("{}/browse/{key}", text(&origin))}))
}

/// On a Service Management issue the comment is an internal note unless the audience is public.
fn add_comment(api: &Api, scope: &str, input: &Value) -> Result<(), Failure> {
    let key = project_issue(scope, text(&input["key"]))?;
    let path = format!("/rest/api/3/issue/{}", encoded(&key));
    let found = get(api, &path, &[("fields", "project")])?;
    let service_desk = found["fields"]["project"]["projectTypeKey"] == "service_desk";
    if !service_desk && input["audience"] == "internal" {
        return Err(failed(format!(
            "{key} is not in a Service Management project, so it has no internal notes."
        )));
    }
    let mut body = json!({"body":adf::from_markdown(text(&input["body"]))});
    if service_desk {
        body["properties"] = json!([{"key":"sd.public.comment",
            "value":{"internal":input["audience"] != "public"}}]);
    }
    api(&format!("POST {path}/comment"), body).map(drop)
}

fn update(api: &Api, scope: &str, input: &Value) -> Result<(), Failure> {
    let key = project_issue(scope, text(&input["key"]))?;
    if !input["body"].is_null() && adf::has_unwritable(&issue(api, &key)?["fields"]["description"])
    {
        return Err(failed(
            "This description holds formatting Markdown cannot keep, such as attachments, mentions, panels or colored text. Edit it in Jira.",
        ));
    }
    let mut fields = Map::new();
    if !input["title"].is_null() {
        fields.insert("summary".into(), input["title"].clone());
    }
    if !input["body"].is_null() {
        let body = adf::from_markdown(text(&input["body"]));
        fields.insert("description".into(), body);
    }
    if !input["labels"].is_null() {
        fields.insert("labels".into(), label_names(&input["labels"])?.into());
    }
    if !input["assignees"].is_null() {
        let assignee = account_id(api, scope, &input["assignees"])?;
        let assignee = assignee.map(|id| json!({"accountId":id}));
        fields.insert("assignee".into(), assignee.into());
    }
    let path = format!("PUT /rest/api/3/issue/{}", encoded(&key));
    api(&path, json!({"fields":fields})).map(drop)
}

/// An issue moves only along the transitions its workflow offers from where it stands.
fn set_state(api: &Api, scope: &str, input: &Value) -> Result<(), Failure> {
    let key = project_issue(scope, text(&input["key"]))?;
    let found = issue(api, &key)?;
    let wanted = text(&input["state"]);
    let current = text(&found["fields"]["status"]["name"]);
    if current == wanted {
        return Ok(());
    }
    let transitions = list_of(&found["transitions"]);
    // A move's own name picks one of several that reach the same status (Resolve, Cancel).
    let named = transitions.iter().find(|t| t["name"] == wanted);
    let reaching: Vec<&Value> = transitions
        .iter()
        .filter(|t| t["to"]["name"] == wanted)
        .collect();
    if named.is_none() && reaching.len() > 1 {
        let names: Vec<String> = reaching
            .iter()
            .map(|t| format!("\"{}\"", text(&t["name"])))
            .collect();
        return Err(failed(format!(
            "Several moves reach \"{wanted}\": {}. Name the move to make.",
            names.join(", ")
        )));
    }
    let transition = named.or_else(|| reaching.first().copied()).ok_or_else(|| {
        failed(format!(
            "This issue's workflow has no move to \"{wanted}\" from \"{current}\"."
        ))
    })?;
    let path = format!("POST /rest/api/3/issue/{}/transitions", encoded(&key));
    api(&path, json!({"transition":{"id":transition["id"]}})).map(drop)
}

fn candidates(api: &Api, scope: &str, input: &Value) -> Result<Value, Failure> {
    let query = input["query"].as_str();
    // A person search does not need the label catalogue.
    let (labels, more_labels) = match query {
        None => paged(api, "/rest/api/3/label", &[], Some("values"), false)?,
        Some(_) => (Vec::new(), false),
    };
    let filter = query.map(|query| ("query", query));
    let (users, more_users) = assignable(api, &project_key(scope), filter)?;
    let labels: Vec<Value> = labels
        .iter()
        .filter(|name| !text(name).trim().is_empty())
        .map(|name| json!({"name":name,"color":null,"description":null}))
        .collect();
    let assignees: Vec<Value> = users
        .iter()
        .map(|user| {
            let mut actor = to_actor(user);
            actor["id"] = user["accountId"].clone();
            actor
        })
        .collect();
    // Jira filters each assignable page after reading it, so no page shows the list ended.
    Ok(
        json!({"labels":labels,"assignees":assignees,"assigneeSearch":true,
        "truncated":more_labels || more_users}),
    )
}

/// One `issues.*` operation on the project `scope`, after the project check.
pub(crate) fn run(name: &str, scope: &str, input: &Value, api: &Api) -> Result<Value, Failure> {
    match name {
        "detail" => detail(api, text(&input["key"])),
        "comments" => {
            let key = issue_key(text(&input["key"])).ok_or_else(not_found)?;
            let start = text(&input["cursor"]).parse::<u64>().unwrap_or(0);
            let origin = api("origin", Value::Null)?;
            let page = comments(api, &key, start)?;
            let found = list_of(&page["comments"]);
            let url = format!("{}/browse/{key}", text(&origin));
            let read = start + found.len() as u64;
            let more = !found.is_empty() && read < page["total"].as_u64().unwrap_or(0);
            Ok(
                json!({"comments":found.iter().map(|c| comment(c, &url)).collect::<Vec<_>>(),
                "nextCursor":more.then(|| read.to_string())}),
            )
        }
        "create" => create(api, scope, input),
        "comment" => add_comment(api, scope, input).map(|()| Value::Null),
        "update" => update(api, scope, input).map(|()| Value::Null),
        "setState" => set_state(api, scope, input).map(|()| Value::Null),
        "candidates" => candidates(api, scope, input),
        "templates" => Err(failed("This tracker does not support issue templates.")),
        "react" => Err(failed("This tracker does not support reactions.")),
        _ => Err(failed("This server does not serve this issue operation.")),
    }
}

#[cfg(test)]
mod tests;
