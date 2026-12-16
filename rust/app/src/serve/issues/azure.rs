//! Azure DevOps work items over `az`, as `packages/source-control-azure-devops`'s
//! `AzureDevOpsIssueTracker` reads and writes them. Work items belong to a project, so a scope is
//! `organization/project`. Listing is a WIQL query paged by a `(date, id)` cursor.
use super::gitlab::{Api as Shared, encode, spawn_read_with_cancel, spawn_with_cancel};
use super::linear::{Api as Call, Failure};
use percent_encoding::percent_decode_str;
use regex::Regex;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

pub(crate) const TRACKER: &str = "azure-devops";
/// WIQL's `@Me` does the filtering, so no name is ever looked up.
pub(crate) const VIEWER: &str = "@Me";
const PAGE_SIZE: u64 = 100;
const TIMEOUT: Duration = Duration::from_secs(120);
const CLOSED_STATES_TTL: Duration = Duration::from_secs(600);
/// Updates are read a page per `az` process, oldest first, so a long history is bounded.
const UPDATE_PAGE_LIMIT: u64 = 5;
const LINKED_PULL_REQUEST_LIMIT: usize = 10;
const CREATE_TYPES: [&str; 5] = ["Issue", "Bug", "Task", "User Story", "Product Backlog Item"];
const LIST_FIELDS: [&str; 11] = [
    "System.Id",
    "System.Title",
    "System.State",
    "System.CreatedDate",
    "System.ChangedDate",
    "System.CreatedBy",
    "System.AssignedTo",
    "System.CommentCount",
    "System.Tags",
    "System.TeamProject",
    "Microsoft.VSTS.Common.ClosedDate",
];
const FINISHED: [&str; 3] = ["Resolved", "Completed", "Removed"];
const REACTIONS: [(&str, &str); 6] = [
    ("like", "thumbs-up"),
    ("dislike", "thumbs-down"),
    ("heart", "heart"),
    ("hooray", "hooray"),
    ("smile", "laugh"),
    ("confused", "confused"),
];

pub(crate) fn capabilities() -> Value {
    json!({"create":true,"edit":true,"comment":true,"labels":true,"assignees":true,
        "reactions":true,"templates":false,"linkedPullRequests":true,"events":true,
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

fn unreadable(operation: &str) -> Failure {
    refused(format!(
        "Azure DevOps returned an unreadable {operation} response."
    ))
}

fn not_found() -> Failure {
    failure(
        "not-found",
        "Azure DevOps could not find the requested work item.",
    )
}

/// What az's stderr says went wrong, as `classifyAzFailure` reads it.
fn classify(stderr: &str) -> Failure {
    let said = stderr.to_lowercase();
    if said.contains("az devops login")
        || said.contains("please run 'az login'")
        || said.contains("please run az login")
    {
        failure(
            "unauthenticated",
            "Azure DevOps CLI is not authenticated. Run `az devops login` and retry.",
        )
    } else if said.contains("tf400733") {
        failure("rate-limited", "Azure DevOps API rate limit exceeded.")
    } else if said.contains("pull request")
        && (said.contains("not found") || said.contains("does not exist"))
    {
        failure(
            "not-found",
            "Pull request not found. Check the PR number or URL and try again.",
        )
    } else {
        refused("Azure DevOps CLI command failed.")
    }
}

/// The interpreter a Windows `az.cmd` runs, and its installer name, as `azureCliInstall` finds it.
fn install(launcher: &Path) -> Option<(PathBuf, &'static str)> {
    let directory = launcher.parent()?;
    let name = directory.file_name()?.to_str()?;
    let installer = if name.eq_ignore_ascii_case("wbin") {
        "MSI"
    } else if name.eq_ignore_ascii_case("bin") {
        "ZIP"
    } else {
        return None;
    };
    let root = directory.parent()?;
    let interpreter = root.join("python.exe");
    (root.join("Lib/site-packages/azure/cli").exists() && interpreter.is_file())
        .then_some((interpreter, installer))
}

/// On Windows `az` is a batch file, which cannot take a multi-line argument and reads in the ANSI
/// code page, so its own interpreter is run in UTF-8 mode where the layout is recognised.
fn az() -> Command {
    if cfg!(windows)
        && let Some(launcher) = std::env::var_os("PATH").and_then(|path| {
            std::env::split_paths(&path)
                .map(|directory| directory.join("az.cmd"))
                .find(|file| file.is_file())
        })
    {
        let Some((interpreter, installer)) = install(&launcher) else {
            return Command::new(launcher);
        };
        let mut command = Command::new(interpreter);
        command
            .args(["-X", "utf8", "-IBm", "azure.cli"])
            .env("AZ_INSTALLER", installer);
        return command;
    }
    Command::new("az")
}

/// One `az` call from `{args, body?, stdin?}`. Answers with its stdout.
pub(crate) fn api(cwd: &Path) -> impl Fn(&str, Value) -> Result<Value, Failure> + Sync + use<> {
    let cwd = cwd.to_path_buf();
    move |_, request| {
        let mut command = az();
        command.current_dir(&cwd).args(
            request["args"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str),
        );
        // `az devops invoke` takes a request body only from a file.
        let mut file = None;
        if !request["body"].is_null() {
            let unwritable = |_| refused("Could not write the Azure DevOps request body.");
            let mut body = tempfile::Builder::new()
                .prefix("t3-azure-issue-")
                .tempfile()
                .map_err(unwritable)?;
            body.write_all(request["body"].to_string().as_bytes())
                .map_err(unwritable)?;
            let path = body.into_temp_path();
            command
                .arg("--in-file")
                .arg(&path)
                .args(["--media-type", "application/json"]);
            file = Some(path);
        }
        let result = execute(command, |command| {
            spawn_with_cancel(command, request["stdin"].as_str(), TIMEOUT, &|| false)
        });
        drop(file);
        result.map(Value::String)
    }
}

pub(crate) fn list_pull_requests(
    cwd: &Path,
    args: &[String],
    cancelled: &dyn Fn() -> bool,
) -> Result<String, String> {
    let mut command = az();
    command.current_dir(cwd).args(args);
    let result = execute(command, |command| {
        spawn_read_with_cancel(command, TIMEOUT, cancelled)
    });
    if cancelled() {
        Err("git command canceled".into())
    } else {
        result.map_err(|failure| failure.detail)
    }
}

fn execute(
    mut command: Command,
    run: impl FnOnce(Command) -> Result<Output, bool>,
) -> Result<String, Failure> {
    command.args(["--only-show-errors", "--output", "json"]);
    let output = run(command).map_err(|missing| {
        if missing {
            failure(
                "missing-tool",
                "Azure CLI (`az`) with the Azure DevOps extension is required but not available on PATH.",
            )
        } else {
            refused("Azure DevOps CLI command failed.")
        }
    })?;
    if !output.status.success() {
        return Err(classify(&String::from_utf8_lossy(&output.stderr)));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn run_az(api: &Call, request: Value) -> Result<String, Failure> {
    api("az", request).map(|out| out.as_str().unwrap_or_default().to_owned())
}

fn read(api: &Call, request: Value, operation: &str) -> Result<Value, Failure> {
    serde_json::from_str(&run_az(api, request)?).map_err(|_| unreadable(operation))
}

struct Scope {
    organization: String,
    project: String,
}

/// An `organization/project` scope, as the organization URL and the project name.
fn parse_scope(host: &str, scope: &str) -> Result<Scope, Failure> {
    let named = || refused("An Azure DevOps scope is named `organization/project`.");
    let parts: Vec<&str> = scope
        .split('/')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    // `az` replaces a value starting with `@` by the contents of that local file.
    if parts.iter().any(|part| part.starts_with('@')) {
        return Err(named());
    }
    // A legacy organization is its hostname, so its scope may be the project alone.
    if host.to_lowercase().ends_with(".visualstudio.com") {
        return match parts[..] {
            [project] | [_, project] => Ok(Scope {
                organization: format!("https://{host}"),
                project: project.to_owned(),
            }),
            _ => Err(named()),
        };
    }
    match parts[..] {
        [organization, project] => Ok(Scope {
            organization: format!("https://{host}/{}", encode(organization)),
            project: project.to_owned(),
        }),
        _ => Err(named()),
    }
}

/// `organization/project` out of a remote's canonical `organization/project/_git/repository`.
pub(crate) fn scope_of(path: &str) -> Option<String> {
    let segments: Vec<String> = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(decode)
        .collect();
    match &segments[..] {
        [organization, project, git, _] if git == "_git" => {
            Some(format!("{organization}/{project}"))
        }
        _ => None,
    }
}

fn decode(value: &str) -> String {
    percent_decode_str(value).decode_utf8_lossy().into_owned()
}

/// A work item's web URL, as host, scope and number.
pub(crate) fn parse_url(value: &str) -> Option<(String, String, u64)> {
    let url = url::Url::parse(value.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    let segments: Vec<String> = url
        .path_segments()?
        .map(|segment| decode(segment).to_lowercase())
        .collect();
    let at = segments.iter().position(|part| part == "_workitems")?;
    if segments.get(at + 1).map(String::as_str) != Some("edit") {
        return None;
    }
    let number = segments.get(at + 2)?.parse().ok().filter(|n| *n > 0)?;
    let before = &segments[..at];
    // Remotes are keyed on dev.azure.com whichever spelling they use, so links are too.
    if let Some(organization) = host.strip_suffix(".visualstudio.com") {
        let project = match before {
            [project] => project,
            [collection, project] if collection == "defaultcollection" => project,
            _ => return None,
        };
        let scope = format!("{organization}/{project}");
        return Some(("dev.azure.com".into(), scope, number));
    }
    match before {
        [organization, project] if host == "dev.azure.com" => {
            Some((host, format!("{organization}/{project}"), number))
        }
        _ => None,
    }
}

fn trimmed(value: &Value) -> Option<&str> {
    value.as_str().map(str::trim).filter(|s| !s.is_empty())
}

/// An identity is an object, or a plain "Name <email>" string under some project rules.
fn actor(value: &Value) -> Value {
    if let Some(login) = trimmed(value) {
        return json!({"login":login,"name":null,"avatarUrl":null});
    }
    match trimmed(&value["uniqueName"]).or_else(|| trimmed(&value["displayName"])) {
        Some(login) => json!({"login":login,"name":trimmed(&value["displayName"]),
            "avatarUrl":trimmed(&value["imageUrl"])}),
        None => Value::Null,
    }
}

type Closed = HashSet<String>;

/// A project's finished states, by their category: custom processes name their own.
fn closed_names(types: &[Value]) -> Closed {
    let names: Closed = types
        .iter()
        .flat_map(|kind| kind["states"].as_array().into_iter().flatten())
        .filter(|state| FINISHED.iter().any(|c| state["category"] == *c))
        .filter_map(|state| state["name"].as_str().map(str::to_lowercase))
        .collect();
    if names.is_empty() {
        ["closed", "done", "removed", "resolved", "completed"]
            .map(str::to_owned)
            .into()
    } else {
        names
    }
}

fn state(name: &Value, closed: &Closed) -> Value {
    let name = trimmed(name).unwrap_or("New");
    let category = if closed.contains(&name.to_lowercase()) {
        "closed"
    } else {
        "open"
    };
    json!({"category":category,"name":name})
}

/// The states a work item can be in: its own type's, else the stock ones.
fn states(types: &[Value], item: &Item) -> Vec<Value> {
    let own: Vec<Value> = types
        .iter()
        .find(|kind| {
            kind["name"]
                .as_str()
                .is_some_and(|name| name.eq_ignore_ascii_case(&item.kind))
        })
        .into_iter()
        .flat_map(|kind| kind["states"].as_array().into_iter().flatten())
        .filter_map(|state| {
            let category = if FINISHED.iter().any(|c| state["category"] == *c) {
                "closed"
            } else {
                "open"
            };
            Some(json!({"category":category,"name":trimmed(&state["name"])?}))
        })
        .collect();
    let mut all = if own.is_empty() {
        [
            ("open", "New"),
            ("open", "To Do"),
            ("open", "Active"),
            ("open", "Doing"),
            ("closed", "Resolved"),
            ("closed", "Done"),
            ("closed", "Closed"),
            ("closed", "Removed"),
        ]
        .map(|(category, name)| json!({"category":category,"name":name}))
        .into()
    } else {
        own
    };
    let current = &item.summary["state"];
    if !all.iter().any(|state| state["name"] == current["name"]) {
        all.push(current.clone());
    }
    all
}

/// Azure keeps tags as one `; `-separated string.
fn tags(value: &Value) -> Vec<String> {
    let mut all: Vec<String> = Vec::new();
    for tag in value.as_str().unwrap_or_default().split(';') {
        let tag = tag.trim();
        if !tag.is_empty() && !all.iter().any(|one| one == tag) {
            all.push(tag.to_owned());
        }
    }
    all
}

/// The page a reader can open, built from the REST address `az` returns.
fn browser_url(api_url: &str, id: u64, project: &str) -> Option<String> {
    static ROUTE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(https?://([^/]+))(?:/([^/]+))?(?:/[^/]+)?/_apis/wit/workItems/")
            .expect("a valid route")
    });
    let found = ROUTE.captures(api_url)?;
    let origin = &found[1];
    let base = if found[2].to_lowercase().ends_with(".visualstudio.com") {
        origin.to_owned()
    } else {
        format!("{origin}/{}", found.get(3)?.as_str())
    };
    Some(format!("{base}/{}/_workitems/edit/{id}", encode(project)))
}

struct Item {
    /// The entry a list shows.
    summary: Value,
    body: String,
    body_field: &'static str,
    project: String,
    kind: String,
    relations: Vec<Value>,
}

/// `None` for a row with no title, dates or project to build a link from.
fn item(raw: &Value, closed: &Closed) -> Option<Item> {
    let fields = &raw["fields"];
    let id = raw["id"].as_u64().filter(|id| *id > 0)?;
    let title = trimmed(&fields["System.Title"])?;
    let created = trimmed(&fields["System.CreatedDate"])?;
    let updated = trimmed(&fields["System.ChangedDate"]).unwrap_or(created);
    let project = trimmed(&fields["System.TeamProject"])?;
    let url = browser_url(raw["url"].as_str()?, id, project)?;
    let kind = trimmed(&fields["System.WorkItemType"]).unwrap_or_default();
    // A Bug has Repro Steps where other types have a Description.
    let repro = "Microsoft.VSTS.TCM.ReproSteps";
    let body_field = if trimmed(&fields["System.Description"]).is_none()
        && (kind.eq_ignore_ascii_case("bug") || trimmed(&fields[repro]).is_some())
    {
        repro
    } else {
        "System.Description"
    };
    let assignee = actor(&fields["System.AssignedTo"]);
    let labels: Vec<Value> = tags(&fields["System.Tags"])
        .into_iter()
        .map(|name| json!({"name":name,"color":null}))
        .collect();
    let summary = json!({
        "key":id.to_string(),"displayKey":format!("#{id}"),"title":title,"url":url,
        "author":actor(&fields["System.CreatedBy"]),
        "state":state(&fields["System.State"], closed),
        "createdAt":created,"updatedAt":updated,
        "closedAt":trimmed(&fields["Microsoft.VSTS.Common.ClosedDate"]),
        "assignees":if assignee.is_null() { vec![] } else { vec![assignee] },
        "labels":labels,
        "commentCount":fields["System.CommentCount"].as_u64().unwrap_or(0),
    });
    Some(Item {
        summary,
        body: fields[body_field].as_str().unwrap_or_default().to_owned(),
        body_field,
        project: project.to_owned(),
        kind: kind.to_owned(),
        relations: raw["relations"].as_array().cloned().unwrap_or_default(),
    })
}

/// A `wit` REST route, addressed by resource and route parameters rather than by URL.
fn invoke(
    scope: &Scope,
    resource: &str,
    version: &str,
    route: &[String],
    query: &[String],
    method: Option<&str>,
) -> Vec<String> {
    let project = format!("project={}", scope.project);
    let mut args: Vec<String> = [
        "devops",
        "invoke",
        "--detect",
        "false",
        "--organization",
        &scope.organization,
        "--area",
        "wit",
        "--resource",
        resource,
        "--api-version",
        version,
        "--route-parameters",
        &project,
    ]
    .map(str::to_owned)
    .into();
    args.extend_from_slice(route);
    if !query.is_empty() {
        args.push("--query-parameters".into());
        args.extend_from_slice(query);
    }
    if let Some(method) = method {
        args.extend(["--http-method".into(), method.into()]);
    }
    args
}

/// An `az <group> … --detect false --organization <url>` command.
fn scoped(command: &[&str], scope: &Scope, rest: &[&str]) -> Vec<String> {
    command
        .iter()
        .chain(&["--detect", "false", "--organization", &scope.organization])
        .chain(rest)
        .map(|arg| (*arg).to_owned())
        .collect()
}

fn work_item_types(api: &Call, scope: &Scope, operation: &str) -> Result<Vec<Value>, Failure> {
    let mut args = invoke(scope, "workitemtypes", "7.1", &[], &[], None);
    // Form layouts can exceed the output cap; only workflow metadata is needed.
    args.extend([
        "--query".into(),
        "{value: value[].{name: name, isDisabled: isDisabled || `false`, states: (states || `[]`)[].{name: name, category: category}}}".into(),
    ]);
    let found = read(api, json!({"args":args}), operation)?;
    found["value"]
        .as_array()
        .cloned()
        .ok_or_else(|| unreadable(operation))
}

/// The finished states by organization and project: each `az` call costs seconds, and they rarely
/// change.
static CLOSED_STATES: LazyLock<Mutex<HashMap<String, (Instant, Closed)>>> =
    LazyLock::new(Default::default);

fn closed_states(api: &Call, scope: &Scope, refresh: bool) -> Result<Closed, Failure> {
    let key = format!("{} {}", scope.organization, scope.project);
    let cache = || {
        CLOSED_STATES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    };
    if !refresh
        && let Some((at, closed)) = cache().get(&key)
        && at.elapsed() < CLOSED_STATES_TTL
    {
        return Ok(closed.clone());
    }
    let closed = closed_names(&work_item_types(api, scope, "listIssues")?);
    cache().insert(key, (Instant::now(), closed.clone()));
    Ok(closed)
}

/// `az` addresses a work item by organization and id alone, so the project is checked here.
fn work_item(
    api: &Call,
    scope: &Scope,
    number: u64,
    closed: &Closed,
    operation: &str,
) -> Result<Item, Failure> {
    let args = scoped(
        &["boards", "work-item", "show"],
        scope,
        &["--id", &number.to_string(), "--expand", "relations"],
    );
    let raw = read(api, json!({"args":args}), operation)?;
    item(&raw, closed)
        .filter(|item| item.project.to_lowercase() == scope.project.to_lowercase())
        .ok_or_else(not_found)
}

/// A WIQL string literal.
fn quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// `<date>|<id>` of the last row handed over, where the next page starts.
fn parse_cursor(cursor: &str) -> Option<(&str, u64)> {
    static CURSOR: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z)\|([1-9]\d{0,9})$")
            .expect("a valid cursor")
    });
    let found = CURSOR.captures(cursor)?;
    Some((found.get(1)?.as_str(), found[2].parse().ok()?))
}

/// One project's page as list entries, and the cursor after it.
pub(crate) fn list(
    api: &Call,
    host: &str,
    scope: &str,
    input: &Value,
    cursor: Option<&Value>,
    limit: u64,
) -> Result<(Vec<Value>, Value), Failure> {
    let cursor = match cursor.filter(|c| !c.is_null()) {
        None => None,
        Some(cursor) => Some(
            cursor
                .as_str()
                .and_then(parse_cursor)
                .ok_or_else(|| refused("The cursor was not one Azure DevOps handed out."))?,
        ),
    };
    let limit = limit.clamp(1, PAGE_SIZE) as usize;
    let created = input["sort"] == "created";
    let (date, stamp) = if created {
        ("[System.CreatedDate]", "createdAt")
    } else {
        ("[System.ChangedDate]", "updatedAt")
    };
    let scope = parse_scope(host, scope)?;
    let closed = closed_states(api, &scope, cursor.is_none() && input["refresh"] == true)?;
    let mut wiql = format!(
        "SELECT [System.Id] FROM WorkItems WHERE [System.TeamProject] = {}",
        quoted(&scope.project)
    );
    let mut names: Vec<&String> = closed.iter().collect();
    names.sort();
    let names: Vec<String> = names.into_iter().map(|name| quoted(name)).collect();
    let names = names.join(", ");
    match input["state"].as_str() {
        Some("open") => wiql += &format!(" AND [System.State] NOT IN ({names})"),
        Some("closed") => wiql += &format!(" AND [System.State] IN ({names})"),
        _ => {}
    }
    // WIQL over REST cannot ask who was mentioned.
    match input["involvement"].as_str() {
        Some("assigned") => wiql += " AND [System.AssignedTo] = @Me",
        Some("authored") => wiql += " AND [System.CreatedBy] = @Me",
        _ => {}
    }
    if let Some(text) = trimmed(&input["query"]) {
        wiql += &format!(" AND [System.Title] CONTAINS {}", quoted(text));
    }
    for label in input["labels"].as_array().into_iter().flatten() {
        if let Some(label) = label.as_str() {
            wiql += &format!(" AND [System.Tags] CONTAINS {}", quoted(label));
        }
    }
    if let Some(assignee) = input["assignee"].as_str() {
        wiql += &format!(" AND [System.AssignedTo] = {}", quoted(assignee));
    }
    if let Some((at, id)) = cursor {
        let at = quoted(at);
        wiql += &format!(" AND ({date} < {at} OR ({date} = {at} AND [System.Id] < {id}))");
    }
    wiql += &format!(" ORDER BY {date} DESC, [System.Id] DESC");
    // One more than the page, which is how a next page reveals itself.
    let query = ["timePrecision=true".into(), format!("$top={}", limit + 1)];
    let args = invoke(&scope, "wiql", "7.1", &[], &query, Some("POST"));
    let found = read(
        api,
        json!({"args":args,"body":{"query":wiql}}),
        "listIssues",
    )?;
    let ids: Vec<u64> = found["workItems"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|row| row["id"].as_u64().ok_or_else(|| unreadable("listIssues")))
        .collect::<Result<_, _>>()?;
    if ids.is_empty() {
        return Ok((Vec::new(), Value::Null));
    }
    // `az` resolves `wit/workitems` to the create route; `workitemsbatch` has a single route.
    let args = invoke(&scope, "workitemsbatch", "7.1", &[], &[], Some("POST"));
    let body = json!({"ids":&ids[..ids.len().min(limit)],"fields":LIST_FIELDS});
    let hydrated = read(api, json!({"args":args,"body":body}), "listIssues")?;
    let mut entries: Vec<Value> = hydrated["value"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|raw| Some(item(raw, &closed)?.summary))
        .collect();
    // The cursor is the last row WIQL sorted, so its order is restored.
    entries.sort_by_key(|entry| {
        ids.iter()
            .position(|id| entry["key"] == id.to_string().as_str())
    });
    let next = match entries.last() {
        Some(last) if ids.len() > limit => format!(
            "{}|{}",
            last[stamp].as_str().unwrap_or_default(),
            last["key"].as_str().unwrap_or_default()
        )
        .into(),
        _ => Value::Null,
    };
    Ok((entries, next))
}

/// A page of comments, newest page first and oldest first within it, and the cursor to older ones.
fn comments(
    api: &Call,
    scope: &Scope,
    number: u64,
    cursor: Option<&str>,
    operation: &str,
) -> Result<(Vec<Value>, Value), Failure> {
    let mut query = vec![
        format!("$top={PAGE_SIZE}"),
        "order=desc".into(),
        "$expand=reactions".into(),
        "api-version=7.1-preview.4".into(),
    ];
    query.extend(cursor.map(|cursor| format!("continuationToken={cursor}")));
    let route = [format!("workItemId={number}")];
    let args = invoke(scope, "comments", "7.1-preview", &route, &query, None);
    let page = read(api, json!({"args":args}), operation)?;
    let mut all: Vec<Value> = page["comments"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|comment| comment["isDeleted"] != true)
        .filter_map(|comment| {
            let reactions: Vec<Value> = comment["reactions"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|reaction| {
                    let kind = reaction["type"].as_str()?.to_lowercase();
                    let (_, content) = REACTIONS.iter().find(|(name, _)| *name == kind)?;
                    let count = reaction["count"].as_u64().filter(|n| *n > 0)?;
                    // Azure counts reactions but names nobody.
                    Some(json!({"content":content,"count":count,"actors":[],
                        "viewerHasReacted":reaction["isCurrentUserEngaged"] == true}))
                })
                .collect();
            Some(json!({"id":comment["id"].as_u64()?.to_string(),
                "author":actor(&comment["createdBy"]),
                "body":comment["text"].as_str().unwrap_or_default(),
                "createdAt":comment["createdDate"].as_str()?,
                "url":null,"reactions":reactions}))
        })
        .collect();
    all.reverse();
    Ok((all, trimmed(&page["continuationToken"]).into()))
}

/// The timeline events one revision's field changes describe.
fn revision_events(update: &Value, closed: &Closed) -> Vec<Value> {
    let (Some(id), Some(revised)) = (update["id"].as_u64(), update["revisedDate"].as_str()) else {
        return Vec::new();
    };
    // The first revision is the item being filed.
    if id == 1 {
        return Vec::new();
    }
    let fields = &update["fields"];
    // `revisedDate` is when a revision was superseded, so the changed date is preferred.
    let at = fields["System.ChangedDate"]["newValue"]
        .as_str()
        .unwrap_or(revised);
    let by = actor(&update["revisedBy"]);
    let mut changes: Vec<(&str, Value)> = Vec::new();
    let was = &fields["System.State"]["oldValue"];
    let now = &fields["System.State"]["newValue"];
    if was.is_string() && now.is_string() {
        let (was, now) = (state(was, closed), state(now, closed));
        let kind = if was["category"] == now["category"] {
            "state-changed"
        } else if now["category"] == "closed" {
            "closed"
        } else {
            "reopened"
        };
        changes.push((kind, now["name"].clone()));
    }
    let title = &fields["System.Title"];
    if title["oldValue"].is_string() && title["newValue"].is_string() {
        changes.push(("renamed", trimmed(&title["newValue"]).into()));
    }
    let labels = &fields["System.Tags"];
    if !labels.is_null() {
        let (before, after) = (tags(&labels["oldValue"]), tags(&labels["newValue"]));
        for tag in before.iter().filter(|tag| !after.contains(tag)) {
            changes.push(("unlabeled", tag.as_str().into()));
        }
        for tag in after.iter().filter(|tag| !before.contains(tag)) {
            changes.push(("labeled", tag.as_str().into()));
        }
    }
    let assigned = &fields["System.AssignedTo"];
    if !assigned.is_null() {
        let before = actor(&assigned["oldValue"])["login"].clone();
        let after = actor(&assigned["newValue"])["login"].clone();
        if before != after {
            if !before.is_null() {
                changes.push(("unassigned", before));
            }
            if !after.is_null() {
                changes.push(("assigned", after));
            }
        }
    }
    changes
        .into_iter()
        .enumerate()
        .map(|(index, (kind, detail))| {
            json!({"id":format!("update-{id}-{index}"),"kind":kind,"actor":by,
                "createdAt":at,"detail":detail})
        })
        .collect()
}

fn events(api: &Call, scope: &Scope, number: u64, closed: &Closed) -> Result<Vec<Value>, Failure> {
    let route = [format!("id={number}")];
    let mut all = Vec::new();
    for page in 0..UPDATE_PAGE_LIMIT {
        let mut query = vec![format!("$top={PAGE_SIZE}")];
        if page > 0 {
            query.push(format!("$skip={}", page * PAGE_SIZE));
        }
        let args = invoke(scope, "updates", "7.1", &route, &query, None);
        let answer = read(api, json!({"args":args}), "getIssue")?;
        let found = answer["value"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        all.extend(
            found
                .iter()
                .flat_map(|update| revision_events(update, closed)),
        );
        if (found.len() as u64) < PAGE_SIZE {
            break;
        }
    }
    Ok(all)
}

/// `vstfs:///Git/PullRequestId/{project}/{repository}/{id}`, percent-encoded.
fn pull_request_number(relation: &Value) -> Option<u64> {
    if relation["rel"] != "ArtifactLink" {
        return None;
    }
    let path = relation["url"]
        .as_str()?
        .strip_prefix("vstfs:///Git/PullRequestId/")?;
    decode(path)
        .split('/')
        .next_back()?
        .parse()
        .ok()
        .filter(|number| *number > 0)
}

fn pull_request(api: &Call, scope: &Scope, number: u64) -> Result<Option<Value>, Failure> {
    let args = scoped(
        &["repos", "pr", "show"],
        scope,
        &["--id", &number.to_string()],
    );
    let raw = match read(api, json!({"args":args}), "getIssue") {
        Ok(raw) => raw,
        // A link to a pull request this account cannot see is left out.
        Err(error) if error.reason == "not-found" => return Ok(None),
        Err(error) => return Err(error),
    };
    let repository = &raw["repository"];
    let (Some(project), Some(name), Some(title)) = (
        trimmed(&repository["project"]["name"]),
        trimmed(&repository["name"]),
        raw["title"].as_str(),
    ) else {
        return Ok(None);
    };
    let web = trimmed(&raw["_links"]["web"]["href"])
        .map(str::to_owned)
        .or_else(|| {
            let base = trimmed(&repository["webUrl"])
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    format!(
                        "{}/{}/_git/{}",
                        scope.organization,
                        encode(project),
                        encode(name)
                    )
                });
            Some(format!("{base}/pullrequest/{number}"))
        });
    let status = match raw["status"].as_str().map(str::to_lowercase).as_deref() {
        Some("completed") => "merged",
        Some("abandoned") => "closed",
        _ => "open",
    };
    // Azure never says whether completing a pull request resolves the item.
    Ok(Some(
        json!({"repository":format!("{project}/{name}"),"number":number,"title":title,
        "url":web,"state":status,"isDraft":raw["isDraft"] == true,"closesIssue":false}),
    ))
}

fn detail(api: &Shared, scope: &Scope, number: u64) -> Result<Value, Failure> {
    let types = work_item_types(api, scope, "getIssue")?;
    let closed = closed_names(&types);
    let item = work_item(api, scope, number, &closed, "getIssue")?;
    let states = states(&types, &item);
    let mut linked: Vec<u64> = Vec::new();
    for number in item.relations.iter().filter_map(pull_request_number) {
        if !linked.contains(&number) && linked.len() < LINKED_PULL_REQUEST_LIMIT {
            linked.push(number);
        }
    }
    let (conversation, events, links) = std::thread::scope(|threads| {
        let conversation = threads.spawn(|| comments(api, scope, number, None, "getIssue"));
        let history = threads.spawn(|| events(api, scope, number, &closed));
        let links = linked
            .iter()
            .map(|number| pull_request(api, scope, *number))
            .collect::<Result<Vec<_>, _>>();
        let joined = "an az reader does not panic";
        (
            conversation.join().expect(joined),
            history.join().expect(joined),
            links,
        )
    });
    let ((conversation, cursor), events) = (conversation?, events?);
    let links: Vec<Value> = links?.into_iter().flatten().collect();
    let mut issue = item.summary;
    // Its type's own entry, so the category is the one that type gives the name.
    if let Some(own) = states.iter().find(|s| s["name"] == issue["state"]["name"]) {
        issue["state"] = own.clone();
    }
    for (key, value) in [
        ("body", item.body.into()),
        ("states", states.into()),
        ("viewer", Value::Null),
        // Azure states no permission `az boards` can reach, so it explains refusals itself.
        (
            "viewerPermissions",
            json!({"setState":true,"comment":true,"edit":true,"labels":true,"assignees":true}),
        ),
        ("comments", conversation.into()),
        ("commentsCursor", cursor),
        ("events", events.into()),
        ("linkedPullRequests", links.into()),
    ] {
        issue[key] = value;
    }
    Ok(issue)
}

/// `--option=value` for free text. `az` replaces a value starting with `@` by that file's
/// contents, and `@-` reads it from stdin instead.
fn text_option<'a>(option: &str, value: &'a str) -> (String, Option<&'a str>) {
    if value.starts_with('@') {
        (format!("{option}=@-"), Some(value))
    } else {
        (format!("{option}={value}"), None)
    }
}

/// Azure keeps tags as one field and takes exactly one assignee. `null` leaves a field alone.
fn field_args(labels: &Value, assignees: &Value) -> Result<Vec<String>, Failure> {
    let strings = |value: &Value| -> Option<Vec<String>> {
        let list = value.as_array()?;
        Some(
            list.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
        )
    };
    let mut fields = Vec::new();
    if let Some(labels) = strings(labels) {
        fields.push(("System.Tags", labels.join("; ")));
    }
    if let Some(assignees) = strings(assignees) {
        if assignees.len() > 1 {
            return Err(refused(
                "An Azure DevOps work item has one assignee at most.",
            ));
        }
        fields.push((
            "System.AssignedTo",
            assignees.into_iter().next().unwrap_or_default(),
        ));
    }
    // `az` reads `field=@path` as that local file, and a field has no stdin to go through.
    if fields.iter().any(|(_, value)| value.starts_with('@')) {
        return Err(refused(
            "Azure DevOps takes no label or assignee that starts with `@`.",
        ));
    }
    Ok(fields
        .into_iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect())
}

fn update(
    api: &Call,
    scope: &Scope,
    number: u64,
    args: &[String],
    stdin: Option<&str>,
) -> Result<(), Failure> {
    let mut all = scoped(
        &["boards", "work-item", "update"],
        scope,
        &["--id", &number.to_string()],
    );
    all.extend_from_slice(args);
    run_az(api, json!({"args":all,"stdin":stdin})).map(drop)
}

fn create(api: &Call, scope: &Scope, input: &Value) -> Result<Value, Failure> {
    let title = input["title"].as_str().unwrap_or_default();
    let (title, title_stdin) = text_option("--title", title);
    let body = input["body"].as_str().filter(|body| !body.is_empty());
    let body = body.map(|body| text_option("--description", body));
    // az has one stdin, so a second value read from it goes in a call of its own.
    let follows = title_stdin.is_some() && body.as_ref().is_some_and(|b| b.1.is_some());
    let types = work_item_types(api, scope, "create")?;
    let names: Vec<&str> = types
        .iter()
        .filter(|kind| kind["isDisabled"] != true)
        .filter_map(|kind| kind["name"].as_str())
        .collect();
    let kind = CREATE_TYPES
        .into_iter()
        .find(|name| names.contains(name))
        .or_else(|| names.first().copied())
        .ok_or_else(|| refused("The project offers no work item type to file."))?;
    let filled = |value: &Value| {
        if value.as_array().is_some_and(|list| !list.is_empty()) {
            value.clone()
        } else {
            Value::Null
        }
    };
    let fields = field_args(&filled(&input["labels"]), &filled(&input["assignees"]))?;
    let mut args = scoped(
        &["boards", "work-item", "create"],
        scope,
        &["--project", &scope.project, "--type", kind, &title],
    );
    if !follows {
        args.extend(body.as_ref().map(|b| b.0.clone()));
    }
    if !fields.is_empty() {
        args.push("--fields".into());
        args.extend(fields);
    }
    let stdin = title_stdin.or_else(|| body.as_ref().and_then(|b| b.1));
    let raw = read(api, json!({"args":args,"stdin":stdin}), "create")?;
    let created = item(&raw, &closed_names(&types)).ok_or_else(|| unreadable("create"))?;
    let entry = created.summary;
    if follows && let Some((arg, stdin)) = body {
        let number = entry["key"]
            .as_str()
            .and_then(number)
            .ok_or_else(not_found)?;
        update(api, scope, number, &[arg], stdin)?;
    }
    Ok(json!({"key":entry["key"],"displayKey":entry["displayKey"],"url":entry["url"]}))
}

/// The title, body and fields of an edit, in as many calls as stdin needs.
fn edit(api: &Call, scope: &Scope, number: u64, input: &Value) -> Result<(), Failure> {
    let fields = field_args(&input["labels"], &input["assignees"])?;
    // The read proves the item is the scope's own, and names the field its text is in.
    let body_field = work_item(api, scope, number, &Closed::new(), "update")?.body_field;
    // Each text, its stdin, and whether it goes under `--fields`.
    let mut texts: Vec<(String, Option<&str>, bool)> = Vec::new();
    if let Some(title) = input["title"].as_str() {
        let (arg, stdin) = text_option("--title", title);
        texts.push((arg, stdin, false));
    }
    if let Some(body) = input["body"].as_str() {
        let field = body_field != "System.Description";
        let option = if field { body_field } else { "--description" };
        let (arg, stdin) = text_option(option, body);
        texts.push((arg, stdin, field));
    }
    // az has one stdin, so each value read from it needs its own call.
    let batches: Vec<&[(String, Option<&str>, bool)]> =
        if texts.iter().filter(|text| text.1.is_some()).count() > 1 {
            texts.chunks(1).collect()
        } else {
            vec![&texts[..]]
        };
    for (index, batch) in batches.into_iter().enumerate() {
        // az keeps only the last `--fields`, so every field of a call goes in one.
        let mut pairs = if index == 0 {
            fields.clone()
        } else {
            Vec::new()
        };
        pairs.extend(batch.iter().filter(|t| t.2).map(|t| t.0.clone()));
        let mut args: Vec<String> = batch.iter().filter(|t| !t.2).map(|t| t.0.clone()).collect();
        if !pairs.is_empty() {
            args.push("--fields".into());
            args.extend(pairs);
        }
        update(api, scope, number, &args, batch.iter().find_map(|t| t.1))?;
    }
    Ok(())
}

fn number(key: &str) -> Option<u64> {
    (!key.starts_with('0') && key.len() <= 10 && key.bytes().all(|b| b.is_ascii_digit()))
        .then(|| key.parse().ok())
        .flatten()
}

fn candidates(api: &Call, scope: &Scope) -> Result<Value, Failure> {
    let operation = "listCandidates";
    let args = invoke(scope, "tags", "7.1", &[], &[], None);
    let found = read(api, json!({"args":args}), operation)?;
    let labels: Vec<Value> = found["value"]
        .as_array()
        .ok_or_else(|| unreadable(operation))?
        .iter()
        .filter_map(|tag| {
            Some(json!({"name":tag["name"].as_str()?,"color":null,"description":null}))
        })
        .collect();
    // Nothing lists who a work item may go to; the project's teams are the nearest thing.
    let team = |verb: &str, rest: &[&str]| {
        let mut all = vec!["--project", scope.project.as_str()];
        all.extend_from_slice(rest);
        let args = scoped(&["devops", "team", verb], scope, &all);
        read(api, json!({"args":args}), operation)
    };
    let teams = team("list", &["--top", "10"])?;
    let mut seen = HashSet::new();
    let mut assignees = Vec::new();
    for one in teams.as_array().ok_or_else(|| unreadable(operation))? {
        let id = one["id"].as_str().ok_or_else(|| unreadable(operation))?;
        let members = team("list-member", &["--team", id, "--top", "100"])?;
        for member in members.as_array().ok_or_else(|| unreadable(operation))? {
            let identity = &member["identity"];
            let Some(login) = trimmed(&identity["uniqueName"]) else {
                continue;
            };
            if identity["isContainer"] == true || !seen.insert(login.to_lowercase()) {
                continue;
            }
            assignees.push(json!({"id":login,"login":login,
                "name":trimmed(&identity["displayName"]),
                "avatarUrl":trimmed(&identity["imageUrl"])}));
        }
    }
    Ok(json!({"labels":labels,"assignees":assignees,"truncated":true}))
}

/// One `issues.*` operation on a project, by the name after `issues.`.
pub(crate) fn run(
    name: &str,
    host: &str,
    scope: &str,
    input: &Value,
    api: &Shared,
) -> Result<Value, Failure> {
    let text = |key: &str| input[key].as_str().unwrap_or_default();
    // Azure has no issue templates.
    if name == "templates" {
        return Err(refused("This tracker does not support issue templates."));
    }
    let scope = parse_scope(host, scope)?;
    let target = || number(text("key")).ok_or_else(not_found);
    match name {
        "detail" => detail(api, &scope, target()?),
        "comments" => {
            let cursor = text("cursor");
            // `az` would read a `continuationToken=@path` as that local file.
            if cursor.starts_with('@') {
                return Err(refused("The cursor was not one Azure DevOps handed out."));
            }
            let (comments, next) = comments(api, &scope, target()?, Some(cursor), "getComments")?;
            Ok(json!({"comments":comments,"nextCursor":next}))
        }
        "create" => create(api, &scope, input),
        "comment" => {
            let route = [format!("workItemId={}", target()?)];
            let query = ["format=markdown".into(), "api-version=7.1-preview.4".into()];
            let args = invoke(
                &scope,
                "comments",
                "7.1-preview",
                &route,
                &query,
                Some("POST"),
            );
            run_az(api, json!({"args":args,"body":{"text":text("body")}}))?;
            Ok(Value::Null)
        }
        "update" => {
            edit(api, &scope, target()?, input)?;
            Ok(Value::Null)
        }
        "setState" => {
            let (number, wanted) = (target()?, text("state"));
            let item = work_item(api, &scope, number, &Closed::new(), "setState")?;
            let types = work_item_types(api, &scope, "setState")?;
            if !states(&types, &item).iter().any(|s| s["name"] == wanted) {
                return Err(refused(format!(
                    "This work item has no \"{wanted}\" state."
                )));
            }
            update(
                api,
                &scope,
                number,
                &["--state".into(), wanted.into()],
                None,
            )?;
            Ok(Value::Null)
        }
        "react" => {
            let item = target()?;
            let subject = input["subjectId"]
                .as_str()
                .ok_or_else(|| refused("Azure DevOps reactions go on comments only."))?;
            let comment = number(subject)
                .ok_or_else(|| refused("The comment id names no Azure DevOps comment."))?;
            let (reaction, _) = REACTIONS
                .iter()
                .find(|(_, content)| input["content"] == *content)
                .ok_or_else(|| refused("Azure DevOps has no such reaction."))?;
            let route = [
                format!("workItemId={item}"),
                format!("commentId={comment}"),
                format!("reactionType={reaction}"),
            ];
            let method = if input["reacted"] != false {
                "PUT"
            } else {
                "DELETE"
            };
            let query = ["api-version=7.1-preview.1".into()];
            let args = invoke(
                &scope,
                "commentsReactions",
                "7.1-preview",
                &route,
                &query,
                Some(method),
            );
            run_az(api, json!({"args":args}))?;
            Ok(Value::Null)
        }
        "candidates" => candidates(api, &scope),
        _ => Err(refused("This server does not serve this issue operation.")),
    }
}

#[cfg(test)]
mod tests;
