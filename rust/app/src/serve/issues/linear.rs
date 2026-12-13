//! Node's `packages/issue-tracker-linear`: Linear's GraphQL API and the tracker over it. A scope is
//! a team key (`ENG`) and an issue key its identifier (`ENG-123`).
use super::{Refusal, Target, standalone::Standalone};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub(crate) const TRACKER: &str = "linear";
pub(crate) const HOST: &str = "linear.app";

/// The operations Node's client is generated from.
const DOCUMENT: &str =
    include_str!("../../../../../packages/issue-tracker-linear/src/server/LinearApi.graphql");

const COMMENTS_PAGE: u64 = 50;
const CLOSED: [&str; 3] = ["completed", "canceled", "duplicate"];
const CLOSED_AND_OPEN: [&str; 7] = [
    "triage",
    "backlog",
    "unstarted",
    "started",
    "completed",
    "canceled",
    "duplicate",
];
/// Contract name, the emoji Linear takes on a write, and the short name it answers with.
const REACTIONS: [(&str, &str, &str); 8] = [
    ("thumbs-up", "👍", "+1"),
    ("thumbs-down", "👎", "-1"),
    ("laugh", "😄", "smile"),
    ("hooray", "🎉", "tada"),
    ("confused", "😕", "confused"),
    ("heart", "❤️", "heart"),
    ("rocket", "🚀", "rocket"),
    ("eyes", "👀", "eyes"),
];

#[derive(Clone, Debug)]
pub(crate) struct Failure {
    pub reason: &'static str,
    pub detail: String,
    pub retry_at: Option<u64>,
}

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
        "Linear has no issue by that identifier, or this account cannot see it.",
    )
}

impl Failure {
    /// Node's `toIssueError`.
    pub(crate) fn wire(&self, tracker: &str, operation: &str) -> Value {
        let unusable = match self.reason {
            "unauthenticated" => Some("unauthenticated"),
            "missing-tool" => Some("tool-missing"),
            _ => None,
        };
        if let Some(reason) = unusable {
            return json!({"_tag":"IssueUnavailableError","reason":reason,
                "tracker":tracker,"detail":self.detail});
        }
        let mut error = json!({"_tag":"IssueOperationError","operation":operation,
            "detail":self.detail,"tracker":tracker});
        if matches!(self.reason, "not-found" | "rate-limited") {
            error["reason"] = self.reason.into();
        }
        if let Some(at) = self.retry_at {
            error["retryAt"] = at.into();
        }
        error
    }
}

/// One named operation with its variables, answering with the response's `data`.
pub(crate) type Api<'a> = dyn Fn(&str, Value) -> Result<Value, Failure> + 'a;

/// The named operation and the fragments it reaches: a server refuses a document with others.
fn document(name: &str) -> String {
    let blocks: Vec<&str> = DOCUMENT.split_inclusive("\n}").collect();
    let named = |block: &str, kinds: &[&str], name: &str| {
        let mut words = block.split_whitespace();
        kinds.contains(&words.next().unwrap_or_default())
            && words
                .next()
                .is_some_and(|word| word.split(['(', '{']).next().unwrap_or_default() == name)
    };
    let mut wanted = vec![false; blocks.len()];
    let mut queue: Vec<usize> = blocks
        .iter()
        .position(|block| named(block, &["query", "mutation"], name))
        .into_iter()
        .collect();
    while let Some(index) = queue.pop() {
        if std::mem::replace(&mut wanted[index], true) {
            continue;
        }
        for spread in blocks[index].split("...").skip(1) {
            let spread = spread.split_whitespace().next().unwrap_or_default();
            queue.extend(
                blocks
                    .iter()
                    .position(|block| named(block, &["fragment"], spread)),
            );
        }
    }
    blocks
        .iter()
        .zip(wanted)
        .filter_map(|(block, wanted)| wanted.then_some(*block))
        .collect()
}

pub(crate) fn api_url() -> String {
    std::env::var("T3CODE_LINEAR_API_URL")
        .unwrap_or_else(|_| "https://api.linear.app/graphql".to_owned())
}

/// A rate limit arrives as HTTP 429 or as a `RATELIMITED` error on a 400.
pub(crate) fn request(
    url: &str,
    token: &str,
    operation: &str,
    variables: Value,
) -> Result<Value, Failure> {
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(30))
        .redirects(0)
        .build();
    let body = json!({"query":document(operation),"operationName":operation,
        "variables":variables});
    // A personal API key goes in as-is; `Bearer` is for OAuth tokens.
    let sent = agent
        .post(url)
        .set("authorization", token)
        .set("content-type", "application/json")
        .send_string(&body.to_string());
    let response = match sent {
        Ok(response) | Err(ureq::Error::Status(_, response)) => response,
        Err(ureq::Error::Transport(_)) => return Err(failed("Linear could not be reached.")),
    };
    let status = response.status();
    let reset = response
        .header("x-ratelimit-requests-reset")
        .or_else(|| response.header("x-ratelimit-complexity-reset"))
        .and_then(|value| value.trim().parse::<u64>().ok());
    let mut answer: Value = response
        .into_string()
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    let errors = answer["errors"].as_array().cloned().unwrap_or_default();
    let coded = |code: &str| errors.iter().any(|e| e["extensions"]["code"] == code);
    if status == 429 || coded("RATELIMITED") {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_millis() as u64);
        let mut failure = fail("rate-limited", "Linear's rate limit was reached.");
        failure.retry_at = reset.filter(|at| *at > now);
        return Err(failure);
    }
    if status == 401 || status == 403 || coded("AUTHENTICATION_ERROR") {
        return Err(fail("unauthenticated", "Linear rejected the API key."));
    }
    if let Some(first) = errors.first() {
        let message = first["message"].as_str().unwrap_or_default().trim();
        return Err(failed(if message.is_empty() {
            "Linear refused the request."
        } else {
            message
        }));
    }
    if (200..300).contains(&status) && answer["data"].is_object() {
        return Ok(answer["data"].take());
    }
    Err(failed(format!(
        "Linear returned HTTP {status} with an unexpected body."
    )))
}

/// Node's `issueTrackerSecretName`; the first account has no id.
pub(crate) fn secret_name(account: Option<&str>) -> String {
    // base64url("linear")
    match account {
        None => "issue-tracker-bGluZWFy-token".to_owned(),
        Some(account) => format!("issue-tracker-bGluZWFy-account-{account}-token"),
    }
}

/// A key alone is stored as itself; one with fields as JSON, which no API key reads as.
pub(crate) fn stored_token(stored: &str) -> String {
    serde_json::from_str::<Value>(stored)
        .ok()
        .and_then(|value| value["token"].as_str().map(str::to_owned))
        .unwrap_or_else(|| stored.to_owned())
}

/// The operations of one saved account.
pub(crate) fn api(
    dir: &Path,
    account: Option<&str>,
) -> impl Fn(&str, Value) -> Result<Value, Failure> + use<> {
    let token = std::fs::read_to_string(
        dir.join("secrets")
            .join(format!("{}.bin", secret_name(account))),
    )
    .map(|stored| stored_token(&stored))
    .map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            ("unauthenticated", "Linear is not connected on this server.")
        } else {
            ("failed", "The stored credential could not be read.")
        }
    });
    let url = api_url();
    move |operation, variables| match &token {
        Ok(token) => request(&url, token, operation, variables),
        Err((reason, detail)) => Err(fail(reason, *detail)),
    }
}

pub(crate) fn capabilities() -> Value {
    json!({"create":true,"edit":true,"comment":true,"labels":true,"assignees":true,
        "reactions":true,"templates":true,"linkedPullRequests":true,"events":true,
        "search":true})
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn list_of(connection: &Value) -> &[Value] {
    connection["nodes"].as_array().map_or(&[], Vec::as_slice)
}

/// How a user shows in a picker and an event.
pub(crate) fn user_name(user: &Value) -> &str {
    ["displayName", "name", "email", "id"]
        .iter()
        .find_map(|key| user[*key].as_str())
        .unwrap_or_default()
}

/// The login is Linear's handle, which is what filters and writes are named by.
fn login(user: &Value) -> &str {
    user["displayName"]
        .as_str()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| text(&user["id"]))
}

fn to_actor(user: &Value) -> Value {
    json!({"login":login(user),"name":user["name"],"avatarUrl":user["avatarUrl"]})
}

/// The person, else the integration that acted, which Linear reports beside an empty user.
fn actor(user: &Value, bot: &Value) -> Value {
    if !user.is_null() {
        return to_actor(user);
    }
    match bot["userDisplayName"]
        .as_str()
        .or_else(|| bot["name"].as_str())
    {
        Some(name) if !name.is_empty() => json!({"isBot":true,
            "login":bot["name"].as_str().unwrap_or(name),"name":name,
            "avatarUrl":bot["avatarUrl"]}),
        _ => Value::Null,
    }
}

fn is_closed(state: &Value) -> bool {
    CLOSED.contains(&text(&state["type"]))
}

fn to_state(state: &Value) -> Value {
    if is_closed(state) {
        json!({"category":"closed","name":state["name"],"closeReason":state["type"]})
    } else {
        json!({"category":"open","name":state["name"]})
    }
}

/// Linear's connections report no totals, so a listing shows no comment count.
fn summary(issue: &Value, comments: usize) -> Value {
    let assignee = &issue["assignee"];
    let closed = if issue["completedAt"].is_null() {
        &issue["canceledAt"]
    } else {
        &issue["completedAt"]
    };
    json!({"key":issue["identifier"],"displayKey":issue["identifier"],"title":issue["title"],
        "url":issue["url"],"author":actor(&issue["creator"], &issue["botActor"]),
        "state":to_state(&issue["state"]),"createdAt":issue["createdAt"],
        "updatedAt":issue["updatedAt"],"closedAt":closed,
        "assignees":if assignee.is_null() { vec![] } else { vec![to_actor(assignee)] },
        "labels":list_of(&issue["labels"]).iter()
            .map(|label| json!({"name":label["name"],"color":label["color"]}))
            .collect::<Vec<_>>(),
        "commentCount":comments})
}

fn content_of(emoji: &str) -> Option<&'static str> {
    REACTIONS
        .iter()
        .find(|(_, symbol, name)| *symbol == emoji || *name == emoji)
        .map(|(content, ..)| *content)
}

fn reactions(found: &Value, viewer: Option<&str>) -> Vec<Value> {
    let mut grouped: Vec<(&str, u64, Vec<&str>, bool)> = Vec::new();
    for reaction in found.as_array().into_iter().flatten() {
        let Some(content) = content_of(text(&reaction["emoji"])) else {
            continue;
        };
        let user = &reaction["user"];
        let mine = !user.is_null() && user["id"].as_str() == viewer;
        let index = grouped
            .iter()
            .position(|group| group.0 == content)
            .unwrap_or_else(|| {
                grouped.push((content, 0, Vec::new(), false));
                grouped.len() - 1
            });
        let group = &mut grouped[index];
        group.1 += 1;
        group.3 |= mine;
        if !user.is_null() && !mine {
            group.2.push(user_name(user));
        }
    }
    grouped
        .into_iter()
        .map(|(content, count, actors, mine)| {
            json!({"content":content,"count":count,"actors":actors,"viewerHasReacted":mine})
        })
        .collect()
}

fn comment(found: &Value, viewer: Option<&str>) -> Value {
    json!({"id":found["id"],"author":actor(&found["user"], &found["botActor"]),
        "body":found["body"],"createdAt":found["createdAt"],"url":found["url"],
        "reactions":reactions(&found["reactions"], viewer)})
}

fn events(history: &[Value]) -> Vec<Value> {
    let mut events = Vec::new();
    for entry in history {
        let actor = actor(&entry["actor"], &entry["botActor"]);
        let mut add = |kind: &str, detail: &Value, suffix: String| {
            events.push(
                json!({"id":format!("{}:{suffix}", text(&entry["id"])),"kind":kind,
                "actor":actor,"createdAt":entry["createdAt"],"detail":detail}),
            );
        };
        let (from, to) = (&entry["fromState"], &entry["toState"]);
        if !to.is_null() && to["id"] != from["id"] {
            let kind = match (is_closed(from), is_closed(to)) {
                (false, true) => "closed",
                (true, false) => "reopened",
                _ => "state-changed",
            };
            add(kind, &to["name"], "state".into());
        }
        for (field, kind, sign) in [
            ("addedLabels", "labeled", '+'),
            ("removedLabels", "unlabeled", '-'),
        ] {
            for label in entry[field].as_array().into_iter().flatten() {
                add(
                    kind,
                    &label["name"],
                    format!("label{sign}{}", text(&label["id"])),
                );
            }
        }
        let (from, to) = (&entry["fromAssignee"], &entry["toAssignee"]);
        if !from.is_null() && from["id"] != to["id"] {
            add("unassigned", &user_name(from).into(), "unassigned".into());
        }
        if !to.is_null() && to["id"] != from["id"] {
            add("assigned", &user_name(to).into(), "assigned".into());
        }
        let title = &entry["toTitle"];
        if !title.is_null() && *title != entry["fromTitle"] {
            add("renamed", title, "title".into());
        }
    }
    events
}

/// Linear's GitHub and GitLab integrations record change requests as attachments.
fn linked_pull_requests(attachments: &[Value]) -> Vec<Value> {
    static URL: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"^https://(?:github\.com/([^/]+/[^/]+)/pull|gitlab\.com/(.+?)/-/merge_requests)/([0-9]+)/?(?:[?#]|$)",
        )
        .expect("valid change request pattern")
    });
    let mut seen = BTreeSet::new();
    attachments
        .iter()
        .filter_map(|attachment| {
            let url = text(&attachment["url"]);
            let found = URL.captures(url)?;
            if !seen.insert(url) {
                return None;
            }
            let fields = &attachment["metadata"];
            let status = text(&fields["status"]);
            let title = text(&attachment["title"]).trim();
            Some(json!({
                "repository":found.get(1).or_else(|| found.get(2))?.as_str(),
                "number":found[3].parse::<u64>().ok()?,
                "title":if title.is_empty() { url } else { title },
                "url":url,
                "state":match status { "merged" => "merged", "closed" => "closed", _ => "open" },
                "isDraft":status == "draft" || fields["draft"] == true,
                "closesIssue":false}))
        })
        .collect()
}

/// `ENG-123` in upper case, or `None` for anything that is not a Linear identifier.
fn identifier(key: &str) -> Option<String> {
    let key = key.trim();
    let (team, number) = key.split_once('-')?;
    let valid = team.starts_with(|c: char| c.is_ascii_alphabetic())
        && team.bytes().all(|b| b.is_ascii_alphanumeric())
        && !number.is_empty()
        && !number.starts_with('0')
        && number.bytes().all(|b| b.is_ascii_digit());
    valid.then(|| key.to_ascii_uppercase())
}

/// `https://linear.app/<workspace>/issue/<TEAM>-<n>[/<slug>]`, as workspace, team and key.
pub(crate) fn parse_url(value: &str) -> Option<(String, String, String)> {
    let url = url::Url::parse(value.trim()).ok()?;
    if url.scheme() != "https" || url.host_str()? != HOST || url.port().is_some() {
        return None;
    }
    let mut segments = url.path_segments()?;
    let workspace = segments.next().filter(|w| !w.is_empty())?;
    if segments.next()? != "issue" {
        return None;
    }
    let key = segments.next()?;
    let (team, number) = key.split_once('-')?;
    let upper = |b: u8| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_';
    (team.starts_with(|c: char| c.is_ascii_uppercase())
        && team.bytes().all(upper)
        && !number.starts_with('0')
        && !number.is_empty()
        && number.bytes().all(|b| b.is_ascii_digit()))
    .then(|| (workspace.to_owned(), team.to_owned(), key.to_owned()))
}

/// `None` when Linear has no such issue, which it answers with an error and no data.
fn issue(api: &Api, identifier: &str, comments: u64) -> Result<Option<Value>, Failure> {
    match api("T3Issue", json!({"id":identifier,"comments":comments})) {
        Ok(mut data) => Ok(Some(data["issue"].take()).filter(|issue| !issue.is_null())),
        Err(error)
            if error.reason == "failed" && error.detail.to_lowercase().contains("not found") =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Account name, workspace and the teams a credential reaches.
pub(crate) fn probe(api: &Api) -> Result<Value, Failure> {
    let data = api("T3Viewer", json!({}))?;
    Ok(json!({"account":user_name(&data["viewer"]),
        "workspace":data["organization"]["urlKey"],
        "scopes":list_of(&data["teams"]).iter()
            .map(|team| json!({"key":team["key"],"name":team["name"]}))
            .collect::<Vec<_>>()}))
}

/// The handle listings name the signed-in person by.
pub(crate) fn viewer(api: &Api) -> Result<String, Failure> {
    api("T3Viewer", json!({})).map(|data| login(&data["viewer"]).to_owned())
}

fn viewer_id(api: &Api) -> Option<String> {
    api("T3Viewer", json!({})).ok()?["viewer"]["id"]
        .as_str()
        .map(str::to_owned)
}

/// The filter of one team's listing, for the fields of an `issues.list` input.
fn filter(input: &Value, team: &str, viewer: Option<&str>) -> Value {
    let query = input["query"].as_str();
    // A qualified issue number applies only to its own team.
    let number = query.and_then(|query| {
        let query = query.trim();
        let digits = match query.split_once('-') {
            Some((named, digits)) if named.eq_ignore_ascii_case(team) => digits,
            Some(_) => return None,
            None => query.strip_prefix('#').unwrap_or(query),
        };
        digits
            .bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| digits.parse::<u64>().ok())?
    });
    let mut filter = json!({"team":{"key":{"eq":team}}});
    let involved = match input["involvement"].as_str() {
        Some("assigned") => Some("assignee"),
        Some("authored") => Some("creator"),
        Some("mentioned") => Some("subscribers"),
        _ => None,
    };
    if let (Some(field), Some(viewer)) = (involved, viewer) {
        let named = json!({"displayName":{"eq":viewer}});
        filter[field] = if field == "subscribers" {
            json!({"some":named})
        } else {
            named
        };
    }
    match input["state"].as_str() {
        Some("closed") => filter["state"] = json!({"type":{"in":CLOSED}}),
        Some("open") => filter["state"] = json!({"type":{"nin":CLOSED}}),
        _ => {}
    }
    // Each is its own clause: an assignee filter must narrow "assigned to me", not replace it.
    let mut clauses = Vec::new();
    if let Some(assignee) = input["assignee"].as_str() {
        clauses.push(json!({"assignee":{"displayName":{"eq":assignee}}}));
    }
    for label in input["labels"].as_array().into_iter().flatten() {
        clauses.push(json!({"labels":{"some":{"name":{"eq":label}}}}));
    }
    if !clauses.is_empty() {
        filter["and"] = clauses.into();
    }
    if let Some(query) = query {
        let mut any = vec![
            json!({"title":{"containsIgnoreCase":query}}),
            json!({"description":{"containsIgnoreCase":query}}),
        ];
        any.extend(number.map(|number| json!({"number":{"eq":number}})));
        filter["or"] = any.into();
    }
    filter
}

/// One page of a team's issues, and the cursor after it.
pub(crate) fn list(
    api: &Api,
    scope: &str,
    input: &Value,
    viewer: Option<&str>,
    cursor: Option<&Value>,
    limit: u64,
) -> Result<(Vec<Value>, Value), Failure> {
    let order = if input["sort"] == "created" {
        "createdAt"
    } else {
        "updatedAt"
    };
    let team = scope.trim().to_ascii_uppercase();
    let data = api(
        "T3Issues",
        json!({"first":limit,"after":cursor,"filter":filter(input, &team, viewer),
            "orderBy":order}),
    )?;
    let page = &data["issues"];
    let next = if page["pageInfo"]["hasNextPage"] == true {
        page["pageInfo"]["endCursor"].clone()
    } else {
        Value::Null
    };
    Ok((list_of(page).iter().map(|i| summary(i, 0)).collect(), next))
}

/// The tracker's detail; the caller adds the project it was read through.
pub(crate) fn detail(api: &Api, key: &str) -> Result<Value, Failure> {
    let identifier = identifier(key).ok_or_else(not_found)?;
    let found = issue(api, &identifier, COMMENTS_PAGE)?.ok_or_else(not_found)?;
    let me = api("T3Viewer", json!({}))
        .ok()
        .map(|mut data| data["viewer"].take())
        .filter(|viewer| !viewer.is_null());
    let viewer = me.as_ref().and_then(|me| me["id"].as_str());
    let comments = list_of(&found["comments"]);
    let mut states: Vec<&Value> = list_of(&found["team"]["states"]).iter().collect();
    let rank = |state: &Value| {
        (
            CLOSED_AND_OPEN.iter().position(|t| state["type"] == *t),
            state["position"].as_f64().unwrap_or(0.0),
        )
    };
    states.sort_by(|a, b| {
        rank(a)
            .partial_cmp(&rank(b))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let page = &found["comments"]["pageInfo"];
    let mut detail = summary(&found, comments.len());
    let rest = json!({
        "body":text(&found["description"]),
        "viewer":me.as_ref().map(login),
        // Linear reports no per-issue permissions and refuses with a message.
        "viewerPermissions":{"setState":true,"comment":true,"edit":true,"labels":true,
            "assignees":true},
        "states":states.into_iter().map(to_state).collect::<Vec<_>>(),
        "reactions":reactions(&found["reactions"], viewer),
        "comments":comments.iter().map(|c| comment(c, viewer)).collect::<Vec<_>>(),
        "commentsCursor":if page["hasNextPage"] == true { page["endCursor"].clone() }
            else { Value::Null },
        "events":events(list_of(&found["history"])),
        "linkedPullRequests":linked_pull_requests(list_of(&found["attachments"])),
    });
    if let (Some(detail), Value::Object(rest)) = (detail.as_object_mut(), rest) {
        detail.extend(rest);
    }
    Ok(detail)
}

/// The team with the workspace-wide labels that any of its issues may also carry.
struct Team {
    team: Value,
    labels: Vec<Value>,
    truncated: bool,
}

fn team(api: &Api, scope: &str) -> Result<Team, Failure> {
    let mut data = api("T3Team", json!({"key":scope.trim().to_ascii_uppercase()}))?;
    let team = data["teams"]["nodes"][0].take();
    if team.is_null() {
        return Err(failed(format!("No Linear team has the key \"{scope}\".")));
    }
    let labels = list_of(&team["labels"])
        .iter()
        .chain(list_of(&data["issueLabels"]))
        .cloned()
        .collect();
    let truncated = ["states", "labels", "members"]
        .iter()
        .map(|list| &team[*list])
        .chain(std::iter::once(&data["issueLabels"]))
        .any(|list| list["pageInfo"]["hasNextPage"] == true);
    Ok(Team {
        team,
        labels,
        truncated,
    })
}

fn label_ids(team: &Team, names: &Value) -> Result<Vec<Value>, Failure> {
    names
        .as_array()
        .into_iter()
        .flatten()
        .map(|name| {
            let name = text(name);
            team.labels
                .iter()
                .find(|l| text(&l["name"]).to_lowercase() == name.trim().to_lowercase())
                .map(|label| label["id"].clone())
                .ok_or_else(|| {
                    failed(format!(
                        "Linear has no label named \"{name}\" for this team."
                    ))
                })
        })
        .collect()
}

/// A Linear issue has a single assignee.
fn assignee_id(team: &Team, assignees: &Value) -> Result<Value, Failure> {
    let wanted = match assignees.as_array().map(Vec::as_slice) {
        None | Some([]) => return Ok(Value::Null),
        Some([one]) => text(one),
        Some(_) => return Err(failed("A Linear issue has one assignee at most.")),
    };
    let lower = wanted.to_lowercase();
    list_of(&team.team["members"])
        .iter()
        .find(|user| {
            user["id"] == wanted
                || ["email", "displayName"].iter().any(|key| {
                    user[*key]
                        .as_str()
                        .is_some_and(|v| v.to_lowercase() == lower)
                })
        })
        .map(|user| user["id"].clone())
        .ok_or_else(|| failed(format!("\"{wanted}\" is not a member of this Linear team.")))
}

/// The issue a write names, refused unless it sits in the bound team.
fn team_issue(api: &Api, scope: &str, key: &str) -> Result<Value, Failure> {
    let identifier = identifier(key).ok_or_else(not_found)?;
    // One comment, not none: Linear refuses a page of zero.
    let found = issue(api, &identifier, 1)?.ok_or_else(not_found)?;
    let team = scope.trim().to_ascii_uppercase();
    if found["team"]["key"] != team.as_str() {
        return Err(failed(format!(
            "{} belongs to Linear team {}, not {team}.",
            text(&found["identifier"]),
            text(&found["team"]["key"])
        )));
    }
    Ok(found)
}

fn applied(data: &Value, field: &str) -> Result<(), Failure> {
    if data[field]["success"] == true {
        Ok(())
    } else {
        Err(failed("Linear did not apply the change."))
    }
}

/// A template the composer can hold is markdown with no form fields; others are links into Linear.
fn templates(found: &Team, scope: &str) -> Value {
    let mut templates = Vec::new();
    let mut external = Vec::new();
    for template in list_of(&found.team["templates"]) {
        if template["type"] != "issue" {
            continue;
        }
        // Linear sends the data as a JSON string, and has sent an object.
        let data = match &template["templateData"] {
            Value::String(raw) => serde_json::from_str(raw).unwrap_or_default(),
            other => other.clone(),
        };
        let body = template["content"]
            .as_str()
            .or_else(|| data["description"].as_str());
        let about = text(&template["description"]);
        if template["hasFormFields"] == true
            || (body.is_none() && !data["descriptionData"].is_null())
        {
            let team = found.team["key"].as_str().unwrap_or(scope);
            let id = text(&template["id"]);
            let url = url::Url::parse_with_params(
                &format!("https://linear.app/team/{team}/new"),
                [("template", id)],
            );
            if let Ok(url) = url {
                external.push(json!({"name":template["name"],"about":about,"url":url.as_str()}));
            }
            continue;
        }
        let labels: Vec<&Value> = data["labelIds"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|id| found.labels.iter().find(|label| label["id"] == *id))
            .map(|label| &label["name"])
            .collect();
        let assignees: Vec<&str> = data["assigneeId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .into_iter()
            .collect();
        templates.push(
            json!({"key":template["id"],"name":template["name"],"about":about,
            "title":text(&data["title"]),"body":body.unwrap_or_default(),
            "labels":labels,"assignees":assignees}),
        );
    }
    json!({"templates":templates,"externalTemplates":external,"blankIssuesEnabled":true})
}

/// One `issues.*` operation on the team `scope`, after the project check.
pub(crate) fn run(name: &str, scope: &str, input: &Value, api: &Api) -> Result<Value, Failure> {
    let key = text(&input["key"]);
    match name {
        "detail" => detail(api, key),
        "comments" => {
            let identifier = identifier(key).ok_or_else(not_found)?;
            let data = api(
                "T3Comments",
                json!({"id":identifier,"first":COMMENTS_PAGE,"after":input["cursor"]}),
            )?;
            if data["issue"].is_null() {
                return Err(fail("not-found", "This issue no longer exists."));
            }
            let page = &data["issue"]["comments"];
            let found = list_of(page);
            let reacted = found
                .iter()
                .any(|c| c["reactions"].as_array().is_some_and(|r| !r.is_empty()));
            let viewer = reacted.then(|| viewer_id(api)).flatten();
            Ok(json!({
            "comments":found.iter().map(|c| comment(c, viewer.as_deref())).collect::<Vec<_>>(),
            "nextCursor":if page["pageInfo"]["hasNextPage"] == true {
                page["pageInfo"]["endCursor"].clone()
            } else {
                Value::Null
            }}))
        }
        "create" => {
            let title = text(&input["title"]).trim();
            if title.is_empty() {
                return Err(failed("An issue needs a title."));
            }
            let found = team(api, scope)?;
            let mut issue = json!({"teamId":found.team["id"],"title":title,
                "description":text(&input["body"]),
                "labelIds":label_ids(&found, &input["labels"])?});
            let assignee = assignee_id(&found, &input["assignees"])?;
            if !assignee.is_null() {
                issue["assigneeId"] = assignee;
            }
            let data = api("T3IssueCreate", json!({"input":issue}))?;
            let created = &data["issueCreate"];
            if created["success"] != true || created["issue"].is_null() {
                return Err(failed("Linear did not create the issue."));
            }
            let identifier = &created["issue"]["identifier"];
            Ok(json!({"key":identifier,"displayKey":identifier,"url":created["issue"]["url"]}))
        }
        "comment" => {
            let found = team_issue(api, scope, key)?;
            let data = api(
                "T3CommentCreate",
                json!({"input":{"issueId":found["id"],"body":input["body"]}}),
            )?;
            applied(&data, "commentCreate")?;
            Ok(Value::Null)
        }
        "update" => {
            let found = team_issue(api, scope, key)?;
            let lists = !input["labels"].is_null() || !input["assignees"].is_null();
            let team = lists.then(|| team(api, scope)).transpose()?;
            let mut change = Map::new();
            for (from, to) in [("title", "title"), ("body", "description")] {
                if !input[from].is_null() {
                    change.insert(to.into(), input[from].clone());
                }
            }
            if let Some(team) = &team {
                if !input["labels"].is_null() {
                    change.insert("labelIds".into(), label_ids(team, &input["labels"])?.into());
                }
                if !input["assignees"].is_null() {
                    change.insert("assigneeId".into(), assignee_id(team, &input["assignees"])?);
                }
            }
            let data = api(
                "T3IssueUpdate",
                json!({"id":found["identifier"],"input":change}),
            )?;
            applied(&data, "issueUpdate")?;
            Ok(Value::Null)
        }
        "setState" => {
            let found = team_issue(api, scope, key)?;
            let team = team(api, scope)?;
            let wanted = text(&input["state"]);
            let state = list_of(&team.team["states"])
                .iter()
                .find(|state| state["name"] == wanted)
                .ok_or_else(|| {
                    failed(format!("This team's workflow has no \"{wanted}\" state."))
                })?;
            let data = api(
                "T3IssueUpdate",
                json!({"id":found["identifier"],"input":{"stateId":state["id"]}}),
            )?;
            applied(&data, "issueUpdate")?;
            Ok(Value::Null)
        }
        "react" => {
            react(api, scope, input)?;
            Ok(Value::Null)
        }
        "templates" => Ok(templates(&team(api, scope)?, scope)),
        "candidates" => {
            let found = team(api, scope)?;
            Ok(json!({
                "labels":found.labels.iter().map(|label| json!({"name":label["name"],
                    "color":label["color"],"description":label["description"]}))
                    .collect::<Vec<_>>(),
                "assignees":list_of(&found.team["members"]).iter().map(|user| {
                    let mut actor = to_actor(user);
                    actor["id"] = user["id"].clone();
                    actor
                }).collect::<Vec<_>>(),
                "truncated":found.truncated}))
        }
        _ => Err(failed("This server does not serve this issue operation.")),
    }
}

fn react(api: &Api, scope: &str, input: &Value) -> Result<(), Failure> {
    let found = team_issue(api, scope, text(&input["key"]))?;
    let content = text(&input["content"]);
    let (_, emoji, _) = REACTIONS
        .iter()
        .find(|reaction| reaction.0 == content)
        .ok_or_else(|| failed("Linear has no such reaction."))?;
    let comment = super::rpc::trimmed(&input["subjectId"]);
    let reacted = input["reacted"] != false;
    let target = match comment {
        Some(comment) => json!({"commentId":comment}),
        None => json!({"issueId":found["id"]}),
    };
    // Comment ids are global: prove the comment belongs to this issue before writing.
    let subject = match comment {
        Some(comment) => {
            let data = api("T3CommentReactions", json!({"id":comment}))?;
            if data["comment"]["issue"]["id"] != found["id"] {
                return Err(failed("The comment does not belong to the selected issue."));
            }
            Some(data["comment"]["reactions"].clone())
        }
        None if !reacted => {
            let mut data = api("T3IssueReactions", json!({"id":found["id"]}))?;
            Some(data["issue"]["reactions"].take())
        }
        None => None,
    };
    let Some(existing) = subject.filter(|_| !reacted) else {
        let mut reaction = target;
        reaction["emoji"] = (*emoji).into();
        let data = api("T3ReactionCreate", json!({"input":reaction}))?;
        return applied(&data, "reactionCreate");
    };
    let viewer = viewer_id(api);
    let own = existing.as_array().into_iter().flatten().find(|reaction| {
        content_of(text(&reaction["emoji"])) == Some(content)
            && reaction["user"]["id"].as_str() == viewer.as_deref()
    });
    if let Some(own) = own {
        let data = api("T3ReactionDelete", json!({"id":own["id"]}))?;
        applied(&data, "reactionDelete")?;
    }
    Ok(())
}

/// A project a Linear URL may be read through: its id, the team it binds, and the account.
pub(crate) struct Lender {
    pub project_id: String,
    pub scope: String,
    pub account: Option<String>,
}

/// Reads one issue's detail with a saved account.
pub(crate) type Read<'a> = dyn Fn(Option<&str>, &str) -> Result<Value, Failure> + 'a;

/// Node's `resolveUrl` for a standalone tracker. Keys repeat across workspaces and each account
/// reaches one, so the accounts are tried in order and the issue's own URL must name the link's
/// workspace.
pub(crate) fn resolve_url(
    kind: Standalone,
    url: &str,
    lenders: &[Lender],
    preferred: &str,
    read: &Read,
) -> Result<Target, Refusal> {
    let refused = |detail: String| -> Refusal { ("IssueOperationError", detail) };
    let (workspace, team, key) = kind
        .parse_url(url)
        .ok_or_else(|| refused("This is not a recognised issue URL.".into()))?;
    let exact = |l: &&Lender| l.scope.eq_ignore_ascii_case(&team);
    let mine = |l: &&Lender| l.project_id == preferred;
    let mut ordered: Vec<&Lender> = lenders.iter().filter(exact).collect();
    ordered.sort_by_key(|l| !mine(l));
    let mut others: Vec<&Lender> = lenders.iter().filter(|l| !exact(l)).collect();
    others.sort_by_key(|l| !mine(l));
    ordered.extend(others);
    let fallback = Lender {
        project_id: preferred.to_owned(),
        scope: team.clone(),
        account: None,
    };
    // No project is bound: the caller's project reads the link with the first account.
    if ordered.is_empty() {
        if preferred.is_empty() {
            return Err(refused(
                "Issues cannot be browsed for this project yet.".into(),
            ));
        }
        ordered.push(&fallback);
    }
    let mut tried = BTreeSet::new();
    let mut failure: Option<Failure> = None;
    for lender in ordered {
        if !tried.insert(lender.account.as_deref()) {
            continue;
        }
        match read(lender.account.as_deref(), &key) {
            Ok(found) => {
                let own = kind.parse_url(text(&found["url"]));
                if own.is_some_and(|own| own.0 == workspace) {
                    return Ok(Target {
                        tracker: kind.tracker(),
                        project_id: lender.project_id.clone(),
                        host: kind.host().to_owned(),
                        scope: if lender.scope.eq_ignore_ascii_case(&team) {
                            lender.scope.clone()
                        } else {
                            team
                        },
                        key,
                        url: Some(url.to_owned()),
                        account: lender.account.clone(),
                    });
                }
            }
            // Another workspace's account not having the key is a miss, not why the link failed.
            Err(error) => {
                if failure.as_ref().is_none_or(|f| f.reason == "not-found") {
                    failure = Some(error);
                }
            }
        }
    }
    Err(refused(failure.map_or_else(
        || "This issue URL does not belong to the connected workspace.".to_owned(),
        |failure| failure.detail,
    )))
}

#[cfg(test)]
mod tests;
