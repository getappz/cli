use super::{pull_request_inbox, pull_request_merge, pull_request_options, pull_request_review};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::Path,
    process::Command,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

mod breakdown;
pub(super) mod read_http;
pub(crate) mod create;
pub(crate) mod snapshots;
pub(crate) mod stack;

const TOKEN_TTL: Duration = Duration::from_secs(300);
const READ_CACHE_TTL: Duration = Duration::from_secs(15);

pub(super) fn http_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout_read(Duration::from_secs(30))
            .build()
    })
}

fn token_cache() -> &'static Mutex<HashMap<String, (String, Instant)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (String, Instant)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn detail_cache() -> &'static Mutex<HashMap<(String, String, u64), (Value, Instant)>> {
    static CACHE: OnceLock<Mutex<HashMap<(String, String, u64), (Value, Instant)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn activity_cache() -> &'static Mutex<HashMap<(String, String, u64), (Value, Instant)>> {
    static CACHE: OnceLock<Mutex<HashMap<(String, String, u64), (Value, Instant)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn github_capabilities() -> Value {
    json!({
        "diff": true,
        "comment": true,
        "actions": [
            "merge", "ready", "draft", "close", "reopen",
            "delete-branch", "update-branch", "enable-auto-merge",
            "disable-auto-merge", "revert", "approve-workflows"
        ],
        "mergeMethods": ["merge", "squash", "rebase"],
        "deleteBranch": true,
        "updateMethods": ["merge", "rebase"],
        "search": true,
        "reactions": true,
        "viewedFiles": "host",
        "review": {
            "inlineComment": true,
            "rangeComment": true,
            "reply": true,
            "resolve": true,
            "verdicts": ["comment", "approve", "request-changes"]
        },
        "reviewers": {
            "request": true,
            "listCandidates": true,
            "searchCandidates": true
        },
        "edit": {
            "changeRequest": true,
            "comment": true,
            "maintainerEdits": true
        },
        "stacks": false,
        "stackActions": false,
        "stackAutoMerge": false,
        "labels": true,
        "mentions": true,
        "referenceSigils": ["#"],
        "checksAlwaysReport": true,
        "withheldFileDiff": true
    })
}

fn unavailable_error(reason: &str, provider: Option<&str>, requirement: Option<&str>) -> Value {
    let mut err = json!({
        "_tag": "PullRequestUnavailableError",
        "reason": reason,
    });
    if let Some(p) = provider {
        err["provider"] = json!(p);
    }
    if let Some(r) = requirement {
        err["requirement"] = json!(r);
    }
    err
}

pub(super) fn operation_error(operation: &str, detail: &str) -> Value {
    json!({
        "_tag": "PullRequestOperationError",
        "operation": operation,
        "detail": detail,
    })
}

struct ProjectInfo {
    id: String,
    title: String,
    workspace_root: String,
    host: String,
    repository: String,
}

pub(super) fn parse_github_remote(remote: &str) -> Option<(String, String)> {
    let trimmed = remote.trim().trim_end_matches(".git");
    if let Some(rest) = trimmed.strip_prefix("git@") {
        let (host, repo) = rest.split_once(':')?;
        let mut parts = repo.trim_start_matches('/').split('/');
        let owner = parts.next()?;
        let name = parts.next()?;
        return Some((host.to_ascii_lowercase(), format!("{owner}/{name}")));
    }
    if let Ok(url) = url::Url::parse(trimmed) {
        let host = url.host_str()?.to_ascii_lowercase();
        let path = url.path().trim_start_matches('/');
        let mut parts = path.split('/');
        let owner = parts.next()?;
        let name = parts.next()?;
        if !owner.is_empty() && !name.is_empty() {
            return Some((host, format!("{owner}/{name}")));
        }
    }
    None
}

pub(crate) fn parse_pr_reference(cwd: &Path, reference: &str) -> Result<(String, u64), String> {
    let trimmed = reference.trim();
    if let Ok(url) = url::Url::parse(trimmed) {
        let segments: Vec<&str> = url
            .path_segments()
            .map(|s| s.collect())
            .unwrap_or_default();
        if segments.len() >= 4 && segments[2] == "pull" {
            let num = segments[3]
                .parse::<u64>()
                .map_err(|_| format!("Invalid pull request number in {reference}"))?;
            return Ok((format!("{}/{}", segments[0], segments[1]), num));
        }
    }
    let num_str = trimmed.strip_prefix('#').unwrap_or(trimmed);
    let num = num_str
        .parse::<u64>()
        .map_err(|_| format!("Invalid pull request reference: {reference}"))?;
    let remote = super::git_vcs::origin_remote_url(cwd)
        .ok_or_else(|| "No origin remote found in repository".to_owned())?;
    let (_, repo) = parse_github_remote(&remote)
        .ok_or_else(|| format!("Unsupported remote URL: {remote}"))?;
    Ok((repo, num))
}

fn require_project(dir: &Path, payload: &Value) -> Result<ProjectInfo, Value> {
    let project_id = payload["projectId"].as_str().unwrap_or("").trim();
    let req_repo = payload["repository"].as_str().unwrap_or("").trim();
    let req_host = payload["host"].as_str().map(|s| s.trim().to_ascii_lowercase());

    let db = crate::serve::shell::open(dir)
        .map_err(|e| operation_error("resolveRepository", &format!("Database error: {e}")))?;
    let projects = crate::project_cli::shell_projects(&db)
        .map_err(|e| operation_error("resolveRepository", &format!("Failed to list projects: {e}")))?;

    let selected = projects
        .iter()
        .find(|p| p["id"].as_str() == Some(project_id));

    if let Some(proj) = selected {
        let title = proj["title"].as_str().unwrap_or("Project").to_owned();
        let workspace_root = proj["workspaceRoot"].as_str().unwrap_or("").to_owned();
        let remote = super::git_vcs::origin_remote_url(Path::new(&workspace_root))
            .and_then(|u| parse_github_remote(&u));
        let host = req_host
            .or_else(|| remote.as_ref().map(|(h, _)| h.clone()))
            .unwrap_or_else(|| "github.com".into());
        let repository = if !req_repo.is_empty() {
            req_repo.to_owned()
        } else if let Some((_, r)) = remote {
            r
        } else {
            return Err(unavailable_error("provider-unsupported", None, None));
        };
        return Ok(ProjectInfo {
            id: project_id.to_owned(),
            title,
            workspace_root,
            host,
            repository,
        });
    }

    if let Some(host) = req_host {
        if host == "github.com" {
            return Err(unavailable_error("provider-unsupported", None, None));
        }
    }
    Err(unavailable_error("provider-unsupported", None, None))
}

pub(super) fn github_token(dir: &Path, host: &str) -> Result<String, Value> {
    github_token_with_cancel(dir, host, &|| false)
}

pub(super) fn github_token_with_cancel(
    dir: &Path,
    host: &str,
    cancelled: &dyn Fn() -> bool,
) -> Result<String, Value> {
    if cancelled() {
        return Err(operation_error("resolveCredential", "git command canceled"));
    }
    let settings_path = dir.join("settings.json");
    if let Ok(text) = std::fs::read_to_string(&settings_path) {
        if let Ok(settings) = serde_json::from_str::<Value>(&text) {
            if let Some(tok) = settings["sourceControl"]["hosts"][host]["token"]
                .as_str()
                .map(str::trim)
                .filter(|t| !t.is_empty())
            {
                return Ok(tok.to_owned());
            }
        }
    }
    // As in Node, the enterprise token goes to GH_HOST only, so a remote URL cannot draw it out.
    let env_keys: &[&str] = if host == "github.com" || host.ends_with(".ghe.com") {
        &["GH_TOKEN", "GITHUB_TOKEN"]
    } else if std::env::var("GH_HOST").is_ok_and(|named| named.trim().eq_ignore_ascii_case(host)) {
        &["GH_ENTERPRISE_TOKEN", "GITHUB_ENTERPRISE_TOKEN"]
    } else {
        &[]
    };
    for key in env_keys {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Ok(trimmed.to_owned());
            }
        }
    }

    if let Ok(guard) = token_cache().lock() {
        if let Some((cached, at)) = guard.get(host) {
            if at.elapsed() < TOKEN_TTL {
                return Ok(cached.clone());
            }
        }
    }

    let mut cmd = Command::new("gh");
    cmd.args(["auth", "token", "--hostname", host]);
    cmd.stdin(std::process::Stdio::null());
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::null());
    cmd.env("GH_ENTERPRISE_TOKEN", "");
    cmd.env("GITHUB_ENTERPRISE_TOKEN", "");
    match cmd.spawn() {
        Ok(mut child) => {
            let deadline = Instant::now() + Duration::from_secs(10);
            let status = loop {
                if cancelled() {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(operation_error("resolveCredential", "git command canceled"));
                }
                match child.try_wait() {
                    Ok(Some(status)) => break Ok(status),
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Ok(None) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break Err(unavailable_error(
                            "cli-unavailable",
                            Some("github"),
                            Some("Timed out waiting for `gh auth token`."),
                        ));
                    }
                    Err(err) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break Err(unavailable_error(
                            "cli-unavailable",
                            Some("github"),
                            Some(&format!("Failed waiting for `gh auth token`: {err}")),
                        ));
                    }
                }
            };
            match status {
                Ok(_) if cancelled() => {
                    Err(operation_error("resolveCredential", "git command canceled"))
                }
                Ok(st) if st.success() => {
                    let mut buf = Vec::new();
                    if let Some(out) = child.stdout.take() {
                        use std::io::Read;
                        let _ = out.take(4096).read_to_end(&mut buf);
                    }
                    let token = String::from_utf8_lossy(&buf).trim().to_owned();
                    if !token.is_empty() {
                        if let Ok(mut guard) = token_cache().lock() {
                            guard.retain(|_, (_, at)| at.elapsed() < TOKEN_TTL);
                            if guard.len() >= 64 {
                                guard.clear();
                            }
                            guard.insert(host.to_owned(), (token.clone(), Instant::now()));
                        }
                        return Ok(token);
                    }
                    Err(unavailable_error(
                        "cli-unauthenticated",
                        Some("github"),
                        Some(&format!(
                            "No GitHub credential for {host}: run `gh auth login --hostname {host}`."
                        )),
                    ))
                }
                Ok(_) => Err(unavailable_error(
                    "cli-unauthenticated",
                    Some("github"),
                    Some(&format!(
                        "No GitHub credential for {host}: run `gh auth login --hostname {host}`."
                    )),
                )),
                Err(e) => Err(e),
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Err(unavailable_error(
            "cli-missing",
            Some("github"),
            Some(&format!(
                "No GitHub credential for {host}: set GH_TOKEN, or install the GitHub CLI and run `gh auth login`."
            )),
        )),
        Err(err) => Err(operation_error("resolveCredential", &err.to_string())),
    }
}

/// Tests stand in a local forge. Only a loopback address is honored, so a credential cannot be
/// sent anywhere else.
fn local_forge() -> Option<String> {
    let base = std::env::var("T3CODE_GITHUB_API_BASE_URL").ok()?;
    let url = url::Url::parse(&base).ok()?;
    (url.host_str() == Some("127.0.0.1") && url.username().is_empty())
        .then(|| base.trim_end_matches('/').to_owned())
}

fn graphql_endpoint(host: &str) -> String {
    if let Some(base) = local_forge() {
        format!("{base}/graphql")
    } else if host == "github.com" {
        "https://api.github.com/graphql".to_owned()
    } else {
        format!("https://{host}/api/graphql")
    }
}

pub(super) fn rest_endpoint(host: &str, path: &str) -> String {
    if let Some(base) = local_forge() {
        format!("{base}{path}")
    } else if host == "github.com" {
        format!("https://api.github.com{path}")
    } else {
        format!("https://{host}/api/v3{path}")
    }
}

pub(super) fn github_read(
    host: &str,
    token: &str,
    path: Option<&str>,
    body: Option<Value>,
    cancelled: &dyn Fn() -> bool,
) -> Result<Value, Value> {
    let url = path.map_or_else(|| graphql_endpoint(host), |path| rest_endpoint(host, path));
    let (status, text) = read_http::request(&url, token, body.map(|v| v.to_string()), cancelled)
        .map_err(|e| operation_error("read", &e))?;
    if status == 401 && path.is_none() {
        return Err(unavailable_error(
            "cli-unauthenticated",
            Some("github"),
            Some(&format!("GitHub rejected the credential for {host}.")),
        ));
    }
    if !(200..300).contains(&status) {
        return Err(operation_error(
            "read",
            &format!("GitHub HTTP {status}: {text}"),
        ));
    }
    let data: Value = serde_json::from_str(&text)
        .map_err(|e| operation_error("read", &format!("Invalid JSON: {e}")))?;
    if path.is_some() {
        return Ok(data);
    }
    if let Some(errors) = data["errors"]
        .as_array()
        .filter(|errors| !errors.is_empty() && data["data"].is_null())
    {
        return Err(operation_error(
            "graphql",
            &errors
                .iter()
                .filter_map(|e| e["message"].as_str())
                .collect::<Vec<_>>()
                .join("; "),
        ));
    }
    Ok(data["data"].clone())
}

pub(super) fn github_graphql(host: &str, token: &str, query: &str, variables: Value) -> Result<Value, Value> {
    let url = graphql_endpoint(host);
    let body = json!({ "query": query, "variables": variables });
    let body_str = serde_json::to_string(&body)
        .map_err(|e| operation_error("graphql", &format!("Serialize error: {e}")))?;
    let resp = http_agent()
        .post(&url)
        .set("Authorization", &format!("Bearer {token}"))
        .set("User-Agent", "t3-code")
        .set("Accept", "application/vnd.github+json")
        .set("Content-Type", "application/json")
        .send_string(&body_str);

    match resp {
        Ok(r) => {
            let text = r
                .into_string()
                .map_err(|e| operation_error("graphql", &format!("Read error: {e}")))?;
            let data: Value = serde_json::from_str(&text)
                .map_err(|e| operation_error("graphql", &format!("Invalid JSON: {e}")))?;
            if let Some(errs) = data["errors"].as_array() {
                if !errs.is_empty() && data["data"].is_null() {
                    let msg = errs
                        .iter()
                        .filter_map(|e| e["message"].as_str())
                        .collect::<Vec<_>>()
                        .join("; ");
                    return Err(operation_error("graphql", &msg));
                }
            }
            Ok(data["data"].clone())
        }
        Err(ureq::Error::Status(401, _)) => Err(unavailable_error(
            "cli-unauthenticated",
            Some("github"),
            Some(&format!("GitHub rejected the credential for {host}.")),
        )),
        Err(ureq::Error::Status(status, r)) => {
            let text = r.into_string().unwrap_or_default();
            Err(operation_error("graphql", &format!("GitHub HTTP {status}: {text}")))
        }
        Err(e) => Err(operation_error("graphql", &e.to_string())),
    }
}

pub(super) fn github_rest(
    method: &str,
    host: &str,
    token: &str,
    path: &str,
    body: Option<Value>,
) -> Result<Value, Value> {
    let url = rest_endpoint(host, path);
    let req = http_agent()
        .request(method, &url)
        .set("Authorization", &format!("Bearer {token}"))
        .set("User-Agent", "t3-code")
        .set("Accept", "application/vnd.github+json");
    let resp = match body {
        Some(b) => {
            let body_str = serde_json::to_string(&b)
                .map_err(|e| operation_error("rest", &format!("Serialize error: {e}")))?;
            req.set("Content-Type", "application/json")
                .send_string(&body_str)
        }
        None => req.call(),
    };
    match resp {
        Ok(r) => {
            let text = r.into_string().unwrap_or_default();
            if text.trim().is_empty() {
                Ok(Value::Null)
            } else {
                serde_json::from_str(&text)
                    .map_err(|e| operation_error("rest", &format!("Invalid JSON: {e}")))
            }
        }
        Err(ureq::Error::Status(status, r)) => {
            let text = r.into_string().unwrap_or_default();
            Err(operation_error("rest", &format!("GitHub HTTP {status}: {text}")))
        }
        Err(e) => Err(operation_error("rest", &e.to_string())),
    }
}

fn github_raw(host: &str, token: &str, path: &str, accept: &str) -> Result<String, Value> {
    let url = rest_endpoint(host, path);
    let resp = http_agent()
        .get(&url)
        .set("Authorization", &format!("Bearer {token}"))
        .set("User-Agent", "t3-code")
        .set("Accept", accept)
        .call();
    match resp {
        Ok(r) => r
            .into_string()
            .map_err(|e| operation_error("rest", &format!("Read error: {e}"))),
        Err(ureq::Error::Status(401, _)) => Err(unavailable_error(
            "cli-unauthenticated",
            Some("github"),
            Some(&format!("GitHub rejected the credential for {host}.")),
        )),
        Err(ureq::Error::Status(status, r)) => {
            let text = r.into_string().unwrap_or_default();
            Err(operation_error("rest", &format!("GitHub HTTP {status}: {text}")))
        }
        Err(e) => Err(operation_error("rest", &e.to_string())),
    }
}

fn split_repo(repo: &str) -> Result<(&str, &str), Value> {
    repo.split_once('/')
        .ok_or_else(|| operation_error("resolveRepository", &format!("Invalid repository: {repo}")))
}

fn map_actor(node: &Value) -> Value {
    if node.is_null() {
        return Value::Null;
    }
    let login = node["login"].as_str().unwrap_or("ghost");
    json!({
        "login": login,
        "name": node["name"].clone(),
        "avatarUrl": node["avatarUrl"].clone(),
    })
}

fn map_pr_state(state: &str) -> &'static str {
    match state {
        "MERGED" => "merged",
        "CLOSED" => "closed",
        _ => "open",
    }
}

fn map_mergeability(mergeable: &str) -> &'static str {
    match mergeable {
        "MERGEABLE" => "mergeable",
        "CONFLICTING" => "conflicting",
        _ => "unknown",
    }
}

fn map_check_node(node: &Value) -> Option<Value> {
    if let Some(name) = node["name"].as_str() {
        let status_raw = node["status"].as_str().unwrap_or("QUEUED");
        let conclusion = node["conclusion"].as_str().unwrap_or("");
        let status = match (status_raw, conclusion) {
            (_, "SUCCESS") => "success",
            (_, "FAILURE" | "TIMED_OUT" | "STARTUP_FAILURE") => "failure",
            (_, "CANCELLED") => "cancelled",
            (_, "SKIPPED") => "skipped",
            (_, "NEUTRAL") => "neutral",
            (_, "ACTION_REQUIRED") => "action-required",
            _ => "pending",
        };
        return Some(json!({
            "name": name,
            "status": status,
            "description": null,
            "url": node["detailsUrl"].clone(),
            "required": node["isRequired"].as_bool().unwrap_or(false),
        }));
    }
    if let Some(ctx) = node["context"].as_str() {
        let status = match node["state"].as_str().unwrap_or("PENDING") {
            "SUCCESS" => "success",
            "FAILURE" | "ERROR" => "failure",
            _ => "pending",
        };
        return Some(json!({
            "name": ctx,
            "status": status,
            "description": node["description"].clone(),
            "url": node["targetUrl"].clone(),
            "required": node["isRequired"].as_bool().unwrap_or(false),
        }));
    }
    None
}

const PR_DETAIL_QUERY: &str = r#"
query PullRequestCore($owner: String!, $name: String!, $number: Int!) {
  viewer { login }
  repository(owner: $owner, name: $name) {
    mergeCommitAllowed
    squashMergeAllowed
    rebaseMergeAllowed
    viewerPermission
    pullRequest(number: $number) {
      number
      title
      url
      body
      state
      isDraft
      mergeable
      additions
      deletions
      changedFiles
      createdAt
      updatedAt
      mergedAt
      mergeCommit { oid }
      mergedBy { login avatarUrl ... on User { name } }
      closedAt
      headRefName
      baseRefName
      headRefOid
      maintainerCanModify
      headRepository { nameWithOwner }
      author { login avatarUrl ... on User { name } }
      autoMergeRequest { mergeMethod }
      viewerCanUpdate
      labels(first: 100) { nodes { name color description } }
      reviewRequests(first: 20) {
        nodes {
          requestedReviewer {
            ... on User { login name avatarUrl }
            ... on Bot { login avatarUrl }
          }
        }
      }
      commits(last: 1) {
        nodes {
          commit {
            statusCheckRollup {
              contexts(first: 100) {
                nodes {
                  ... on StatusContext { context state targetUrl description }
                  ... on CheckRun { name status conclusion detailsUrl }
                }
              }
            }
          }
        }
      }
    }
  }
}
"#;

const PR_ACTIVITY_QUERY: &str = r#"
query PullRequestActivity($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      author { login avatarUrl ... on User { name } }
      comments(first: 100) {
        totalCount
        pageInfo { hasNextPage }
        nodes {
          id
          body
          createdAt
          updatedAt
          url
          author { login avatarUrl ... on User { name } }
        }
      }
      reviews(first: 100) {
        nodes {
          id
          state
          body
          submittedAt
          url
          author { login avatarUrl ... on User { name } }
        }
      }
      reviewThreads(first: 100) {
        pageInfo { hasNextPage }
        nodes {
          id
          isResolved
          isOutdated
          path
          line
          startLine
          diffSide
          comments(first: 50) {
            pageInfo { hasNextPage endCursor }
            nodes {
              id
              body
              createdAt
              updatedAt
              url
              author { login avatarUrl ... on User { name } }
            }
          }
        }
      }
      commits(first: 100) {
        nodes {
          commit {
            oid
            messageHeadline
            committedDate
            url
            author {
              name
              email
              user { login avatarUrl name }
            }
          }
        }
      }
    }
  }
}
"#;

pub(crate) fn fetch_github_pr_summary(repo: &str, host: &str, number: u64) -> Result<Value, String> {
    let token = std::env::var("GH_TOKEN")
        .or_else(|_| std::env::var("GITHUB_TOKEN"))
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            Command::new("gh")
                .args(["auth", "token", "--hostname", host])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
                .filter(|s| !s.is_empty())
        })
        .ok_or_else(|| "Missing GitHub token".to_owned())?;
    let (owner, name) = repo.split_once('/').ok_or("Invalid repo")?;
    let data = github_graphql(
        host,
        &token,
        PR_DETAIL_QUERY,
        json!({ "owner": owner, "name": name, "number": number }),
    )
    .map_err(|e| e["detail"].as_str().unwrap_or("GraphQL failed").to_owned())?;
    let pr = &data["repository"]["pullRequest"];
    if pr.is_null() {
        return Err(format!("Pull request #{number} not found"));
    }
    Ok(json!({
        "number": pr["number"],
        "title": pr["title"],
        "url": pr["url"],
        "baseBranch": pr["baseRefName"],
        "headBranch": pr["headRefName"],
        "state": map_pr_state(pr["state"].as_str().unwrap_or("OPEN")),
    }))
}

/// Drops cached reads: one pull request's, or all of them.
fn forget_reads(reference: Option<&Value>) {
    let kept = |(_, repository, number): &(String, String, u64)| {
        reference.is_some_and(|reference| {
            let wanted = reference["repository"].as_str().unwrap_or("").trim();
            reference["number"].as_u64() != Some(*number) || !repository.eq_ignore_ascii_case(wanted)
        })
    };
    for cache in [detail_cache(), activity_cache(), breakdown::cache()] {
        if let Ok(mut held) = cache.lock() {
            held.retain(|key, _| kept(key));
        }
    }
}

pub(crate) fn handle(dir: &Path, tag: &str, payload: &Value) -> Result<Value, Value> {
    let answer = dispatch(dir, tag, payload);
    // A write that may have reached the host, even one that failed, outdates what was read.
    if matches!(
        tag,
        "pullRequests.comment"
            | "pullRequests.updateComment"
            | "pullRequests.runAction"
            | "pullRequests.update"
            | "pullRequests.setThreadResolution"
            | "pullRequests.replyToThread"
            | "pullRequests.submitReview"
            | "pullRequests.setReaction"
            | "pullRequests.requestReviewers"
            | "pullRequests.setLabels"
    ) {
        forget_reads(Some(payload));
    }
    answer
}

fn dispatch(dir: &Path, tag: &str, payload: &Value) -> Result<Value, Value> {
    match tag {
        "pullRequests.linkedThreads" => crate::provider_jobs::pull_request_links::linked_threads(dir, payload)
            .map_err(|_| operation_error("linkedThreads", "Could not load linked threads.")),
        "pullRequests.invalidate" => {
            // No files-viewed read is cached here, so that narrower request has nothing to drop.
            if payload["filesViewedOnly"] != true {
                forget_reads(Some(&payload["reference"]).filter(|reference| !reference.is_null()));
            }
            Ok(Value::Null)
        }
        "pullRequests.reportState" => report_state(dir, payload),
        "pullRequests.changeBreakdown" => breakdown::change_breakdown(dir, payload),
        "pullRequests.stack" => stack::stack(dir, payload),
        "pullRequests.filesViewed" => files_viewed(dir, payload),
        "pullRequests.setFilesViewed" => set_files_viewed(dir, payload),
        "pullRequests.reviewGuide" => super::pull_request_review_guide::get(dir, payload),
        "pullRequests.generateReviewGuide" => {
            super::pull_request_review_guide::generate(dir, payload).map(|(result, _)| result)
        }
        "pullRequests.detail" => detail(dir, payload),
        "pullRequests.diffFileContents" => diff_file_contents(dir, payload),
        "pullRequests.threadComments" => thread_comments(dir, payload),
        "pullRequests.activity" => activity(dir, payload),
        "pullRequests.checks" => checks(dir, payload),
        "pullRequests.summary" => summary(dir, payload),
        "pullRequests.preview" => preview(dir, payload),
        "pullRequests.list" => pull_request_inbox::list(dir, payload),
        "pullRequests.listStats" => pull_request_inbox::stats(dir, payload),
        "pullRequests.filterOptions" => pull_request_options::filter_options(dir, payload),
        "pullRequests.routing" => routing(dir, payload),
        "pullRequests.routingIdentity" => routing_identity(dir, payload),
        "pullRequests.comment" => comment(dir, payload),
        "pullRequests.updateComment" => update_comment(dir, payload),
        "pullRequests.runAction" => run_action(dir, payload),
        "pullRequests.update" => update_pr(dir, payload),
        "pullRequests.setThreadResolution" => set_thread_resolution(dir, payload),
        "pullRequests.replyToThread" => reply_to_thread(dir, payload),
        "pullRequests.submitReview" => submit_review(dir, payload),
        "pullRequests.setReaction" => set_reaction(dir, payload),
        "pullRequests.reviewerCandidates" => reviewer_candidates(dir, payload),
        "pullRequests.requestReviewers" => request_reviewers(dir, payload),
        "pullRequests.labelCandidates" => label_candidates(dir, payload),
        "pullRequests.setLabels" => set_labels(dir, payload),
        _ => Err(operation_error(tag, "Pull request operation not supported")),
    }
}

fn report_state(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let reference = &payload["reference"];
    let project = require_project(dir, reference)?;
    let number = reference["number"].as_u64().unwrap_or(0);
    crate::provider_jobs::pull_request_sync::report(
        crate::forge_urls::normalize(&project.host, &project.repository, number, None),
        &payload["state"],
        &payload["isDraft"],
    );
    Ok(Value::Null)
}

fn detail(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let project = require_project(dir, payload)?;
    let number = payload["number"].as_u64().unwrap_or(0);
    let allow_stale = payload["allowStale"].as_bool().unwrap_or(true);
    let cache_key = (project.host.clone(), project.repository.clone(), number);
    if allow_stale {
        if let Ok(guard) = detail_cache().lock() {
            if let Some((cached, at)) = guard.get(&cache_key) {
                if at.elapsed() < READ_CACHE_TTL {
                    return Ok(cached.clone());
                }
            }
        }
    }
    let token = github_token(dir, &project.host)?;
    let (owner, name) = split_repo(&project.repository)?;
    let data = github_graphql(
        &project.host,
        &token,
        PR_DETAIL_QUERY,
        json!({ "owner": owner, "name": name, "number": number }),
    )?;
    let repo_node = &data["repository"];
    let pr = &repo_node["pullRequest"];
    if pr.is_null() {
        return Err(operation_error("detail", &format!("Pull request #{number} not found.")));
    }

    let checks: Vec<Value> = pr["commits"]["nodes"]
        .as_array()
        .and_then(|n| n.first())
        .and_then(|n| n["commit"]["statusCheckRollup"]["contexts"]["nodes"].as_array())
        .map(|nodes| nodes.iter().filter_map(map_check_node).collect())
        .unwrap_or_default();

    let labels: Vec<Value> = pr["labels"]["nodes"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .map(|l| {
                    json!({
                        "name": l["name"],
                        "color": l["color"],
                        "description": l["description"],
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let reviewers: Vec<Value> = pr["reviewRequests"]["nodes"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|n| {
                    let r = &n["requestedReviewer"];
                    r["login"].as_str().map(|_| map_actor(r))
                })
                .collect()
        })
        .unwrap_or_default();

    let perm = repo_node["viewerPermission"].as_str().unwrap_or("READ");
    let can_write = matches!(perm, "ADMIN" | "MAINTAIN" | "WRITE");
    let can_update = pr["viewerCanUpdate"].as_bool().unwrap_or(false);
    let viewer = data["viewer"]["login"].as_str().unwrap_or("").to_owned();

    let mut out = json!({
        "provider": "github",
        "capabilities": github_capabilities(),
        "viewerPermissions": {
            "actions": if can_write { json!(["merge", "ready", "draft", "close", "reopen", "update-branch"]) } else { json!([]) },
            "comment": true,
            "resolve": can_write,
            "verdicts": ["comment", "approve", "request-changes"],
            "requestReviewers": can_write || can_update,
            "labels": can_write,
            "maintainerEdits": can_update,
        },
        "projectId": project.id,
        "projectTitle": project.title,
        "workspaceRoot": project.workspace_root,
        "repository": project.repository,
        "number": pr["number"],
        "title": pr["title"],
        "body": pr["body"].as_str().unwrap_or(""),
        "url": pr["url"],
        "author": map_actor(&pr["author"]),
        "state": map_pr_state(pr["state"].as_str().unwrap_or("OPEN")),
        "isDraft": pr["isDraft"].as_bool().unwrap_or(false),
        "mergeability": map_mergeability(pr["mergeable"].as_str().unwrap_or("UNKNOWN")),
        "additions": pr["additions"].as_u64().unwrap_or(0),
        "deletions": pr["deletions"].as_u64().unwrap_or(0),
        "changedFiles": pr["changedFiles"].as_u64().unwrap_or(0),
        "headBranch": pr["headRefName"],
        "headRepositoryNameWithOwner": pr["headRepository"]["nameWithOwner"].clone(),
        "headSha": pr["headRefOid"].clone(),
        "baseBranch": pr["baseRefName"],
        "createdAt": pr["createdAt"],
        "updatedAt": pr["updatedAt"],
        "observedAt": now_ms(),
        "mergedAt": pr["mergedAt"],
        "closedAt": pr["closedAt"],
        "reviewers": reviewers,
        "labels": labels,
        "checks": checks,
        "mergeCapabilities": {
            "merge": repo_node["mergeCommitAllowed"].as_bool().unwrap_or(true),
            "squash": repo_node["squashMergeAllowed"].as_bool().unwrap_or(true),
            "rebase": repo_node["rebaseMergeAllowed"].as_bool().unwrap_or(true),
        },
        "baseComparison": "unknown",
        "autoMergeEnabled": !pr["autoMergeRequest"].is_null(),
        "workflowApprovalsRequired": 0,
        "maintainerCanModify": pr["maintainerCanModify"].as_bool().unwrap_or(false),
    });
    if let Some(sha) = pr["mergeCommit"]["oid"].as_str() {
        out["mergeCommitSha"] = json!(sha);
    }
    if !pr["mergedBy"].is_null() {
        out["mergedBy"] = map_actor(&pr["mergedBy"]);
    }
    if !viewer.is_empty() {
        out["viewer"] = json!(viewer);
    }
    crate::provider_jobs::pull_request_sync::observed(
        crate::forge_urls::normalize(&project.host, &project.repository, number, None),
        &out["state"],
        &out["isDraft"],
    );
    if let Ok(mut guard) = detail_cache().lock() {
        if guard.len() >= 128 {
            guard.clear();
        }
        guard.insert(cache_key, (out.clone(), Instant::now()));
    }
    Ok(out)
}

fn activity(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let project = require_project(dir, payload)?;
    let number = payload["number"].as_u64().unwrap_or(0);
    let cache_key = (project.host.clone(), project.repository.clone(), number);
    let allow_stale = payload["allowStale"].as_bool().unwrap_or(true);
    if let Ok(guard) = activity_cache().lock() {
        if let Some((cached, at)) = guard.get(&cache_key).filter(|_| allow_stale) {
            if at.elapsed() < READ_CACHE_TTL {
                return Ok(cached.clone());
            }
        }
    }
    let token = github_token(dir, &project.host)?;
    let (owner, name) = split_repo(&project.repository)?;
    let data = github_graphql(
        &project.host,
        &token,
        PR_ACTIVITY_QUERY,
        json!({ "owner": owner, "name": name, "number": number }),
    )?;
    let pr = &data["repository"]["pullRequest"];
    if pr.is_null() {
        return Err(operation_error("activity", &format!("Pull request #{number} not found.")));
    }

    let mut comments = Vec::new();
    if let Some(nodes) = pr["comments"]["nodes"].as_array() {
        for c in nodes {
            comments.push(json!({
                "id": c["id"],
                "kind": "issue-comment",
                "author": map_actor(&c["author"]),
                "body": c["body"].as_str().unwrap_or(""),
                "createdAt": c["createdAt"],
                "editedAt": c["updatedAt"],
                "url": c["url"],
                "path": Value::Null,
                "reviewState": Value::Null,
            }));
        }
    }
    if let Some(nodes) = pr["reviews"]["nodes"].as_array() {
        for r in nodes {
            let body = r["body"].as_str().unwrap_or("");
            let state = r["state"].as_str().unwrap_or("COMMENTED");
            if body.trim().is_empty() && state == "COMMENTED" {
                continue;
            }
            comments.push(json!({
                "id": r["id"],
                "kind": "review",
                "author": map_actor(&r["author"]),
                "body": body,
                "createdAt": r["submittedAt"],
                "url": r["url"],
                "path": Value::Null,
                "reviewState": state,
            }));
        }
    }

    let review_threads: Vec<Value> = pr["reviewThreads"]["nodes"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|t| {
                    let path = t["path"].as_str().unwrap_or("").trim();
                    if path.is_empty() {
                        return None;
                    }
                    let thread_comments: Vec<Value> = t["comments"]["nodes"]
                        .as_array()
                        .map(|cn| cn.iter().map(map_thread_comment).collect())
                        .unwrap_or_default();
                    let mut thread = json!({
                        "id": t["id"],
                        "path": path,
                        "line": t["line"],
                        "side": t["diffSide"].as_str().unwrap_or("RIGHT").to_ascii_lowercase(),
                        "isResolved": t["isResolved"].as_bool().unwrap_or(false),
                        "isOutdated": t["isOutdated"].as_bool().unwrap_or(false),
                        "comments": thread_comments,
                    });
                    if let Some(next) = next_cursor(&t["comments"]) {
                        thread["nextCommentsCursor"] = next.into();
                    }
                    Some(thread)
                })
                .collect()
        })
        .unwrap_or_default();

    let commits: Vec<Value> = pr["commits"]["nodes"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|n| {
                    let c = &n["commit"];
                    let oid = c["oid"].as_str().map(str::trim).filter(|s| !s.is_empty())?;
                    let authors = if !c["author"]["user"].is_null() {
                        vec![map_actor(&c["author"]["user"])]
                    } else {
                        Vec::new()
                    };
                    Some(json!({
                        "oid": oid,
                        "messageHeadline": c["messageHeadline"].as_str().unwrap_or(""),
                        "committedDate": c["committedDate"],
                        "authors": authors,
                    }))
                })
                .collect()
        })
        .unwrap_or_default();

    let total_count = pr["comments"]["totalCount"].as_u64().unwrap_or(comments.len() as u64);
    let out = json!({
        "author": map_actor(&pr["author"]),
        "comments": comments,
        "commentCount": total_count,
        "commentsTruncated": pr["comments"]["pageInfo"]["hasNextPage"].as_bool().unwrap_or(false),
        "reviewThreadsTruncated": pr["reviewThreads"]["pageInfo"]["hasNextPage"].as_bool().unwrap_or(false),
        "reviewThreads": review_threads,
        "commits": commits,
    });
    if let Ok(mut guard) = activity_cache().lock() {
        if guard.len() >= 128 {
            guard.clear();
        }
        guard.insert(cache_key, (out.clone(), Instant::now()));
    }
    Ok(out)
}

fn map_thread_comment(node: &Value) -> Value {
    json!({
        "id": node["id"],
        "author": map_actor(&node["author"]),
        "body": node["body"].as_str().unwrap_or(""),
        "createdAt": node["createdAt"],
        "editedAt": node["updatedAt"],
        "url": node["url"],
    })
}

fn next_cursor(connection: &Value) -> Option<&str> {
    (connection["pageInfo"]["hasNextPage"] == true)
        .then(|| connection["pageInfo"]["endCursor"].as_str())
        .flatten()
}

const THREAD_COMMENTS_QUERY: &str = r#"
query PullRequestThreadComments($id: ID!, $after: String) {
  node(id: $id) {
    ... on PullRequestReviewThread {
      comments(first: 100, after: $after) {
        pageInfo { hasNextPage endCursor }
        nodes { id body createdAt updatedAt url author { login avatarUrl ... on User { name } } }
      }
    }
  }
}
"#;

fn thread_comments(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let project = require_project(dir, payload)?;
    let token = github_token(dir, &project.host)?;
    let data = github_graphql(
        &project.host,
        &token,
        THREAD_COMMENTS_QUERY,
        json!({ "id": payload["threadId"], "after": payload["cursor"] }),
    )?;
    let comments = &data["node"]["comments"];
    let Some(nodes) = comments["nodes"].as_array() else {
        return Err(operation_error("threadComments", "Review thread not found."));
    };
    Ok(json!({
        "comments": nodes.iter().map(map_thread_comment).collect::<Vec<_>>(),
        "nextCursor": next_cursor(comments),
    }))
}

fn checks(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let d = detail(dir, payload)?;
    Ok(json!({
        "observedAt": d["observedAt"],
        "state": d["state"],
        "checks": d["checks"],
        "workflowApprovalsRequired": d["workflowApprovalsRequired"],
    }))
}

fn summary(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let d = detail(dir, payload)?;
    Ok(json!({
        "provider": d["provider"],
        "projectId": d["projectId"],
        "repository": d["repository"],
        "number": d["number"],
        "title": d["title"],
        "url": d["url"],
        "state": d["state"],
        "isDraft": d["isDraft"],
        "headBranch": d["headBranch"],
        "baseBranch": d["baseBranch"],
        "closedAt": d["closedAt"],
        "mergedAt": d["mergedAt"],
        "updatedAt": d["updatedAt"],
        "observedAt": d["observedAt"],
        "author": d["author"],
        "additions": d["additions"],
        "deletions": d["deletions"],
        "changedFiles": d["changedFiles"],
    }))
}

fn preview(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let d = detail(dir, payload)?;
    Ok(json!({
        "projectId": d["projectId"],
        "repository": d["repository"],
        "number": d["number"],
        "title": d["title"],
        "url": d["url"],
        "state": d["state"],
        "isDraft": d["isDraft"],
        "createdAt": d["createdAt"],
        "author": d["author"],
    }))
}

fn routing_identity(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let host = payload["host"].as_str().unwrap_or("github.com").trim();
    let token = github_token(dir, host)?;
    let data = github_graphql(host, &token, "query { viewer { databaseId login } }", json!({}))?;
    let viewer = data["viewer"]["login"].as_str().unwrap_or("").to_owned();
    let id = data["viewer"]["databaseId"]
        .as_u64()
        .map(|n| n.to_string())
        .unwrap_or_else(|| viewer.clone());
    Ok(json!({
        "accountId": id,
        "host": host,
        "provider": "github",
        "viewer": viewer,
    }))
}

fn routing(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let project = require_project(dir, payload)?;
    let mut route = routing_identity(dir, &json!({ "host": project.host }))?;
    let blank = |key: &str| route[key].as_str().is_none_or(|value| value.trim().is_empty());
    if blank("viewer") || blank("accountId") {
        return Err(operation_error("routeIdentity", "The signed-in account could not be verified."));
    }
    route["projectTitle"] = json!(project.title);
    route["workspaceRoot"] = json!(project.workspace_root);
    Ok(route)
}

fn comment(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let project = require_project(dir, payload)?;
    let token = github_token(dir, &project.host)?;
    let number = payload["number"].as_u64().unwrap_or(0);
    let body = payload["body"].as_str().unwrap_or("");
    let res = github_rest(
        "POST",
        &project.host,
        &token,
        &format!("/repos/{}/issues/{number}/comments", project.repository),
        Some(json!({ "body": body })),
    )?;
    Ok(json!({
        "id": res["node_id"].as_str().unwrap_or(""),
        "url": res["html_url"],
    }))
}

fn run_action(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let project = require_project(dir, payload)?;
    let token = github_token(dir, &project.host)?;
    let number = payload["number"].as_u64().unwrap_or(0);
    let action = payload["action"].as_str().unwrap_or("");
    match action {
        "merge" | "enable-auto-merge" | "disable-auto-merge" => {
            let (owner, name) = split_repo(&project.repository)?;
            let repository = pull_request_merge::Repository {
                host: &project.host,
                owner,
                name,
                project_id: &project.id,
            };
            pull_request_merge::run(dir, &token, &repository, payload, action)?;
        }
        "close" => {
            github_rest(
                "PATCH",
                &project.host,
                &token,
                &format!("/repos/{}/pulls/{number}", project.repository),
                Some(json!({ "state": "closed" })),
            )?;
        }
        "reopen" => {
            github_rest(
                "PATCH",
                &project.host,
                &token,
                &format!("/repos/{}/pulls/{number}", project.repository),
                Some(json!({ "state": "open" })),
            )?;
        }
        "update-branch" => {
            github_rest(
                "PUT",
                &project.host,
                &token,
                &format!("/repos/{}/pulls/{number}/update-branch", project.repository),
                Some(json!({})),
            )?;
        }
        "ready" | "draft" => {
            let (owner, name) = split_repo(&project.repository)?;
            let data = github_graphql(
                &project.host,
                &token,
                "query($owner: String!, $name: String!, $number: Int!) { repository(owner: $owner, name: $name) { pullRequest(number: $number) { id } } }",
                json!({ "owner": owner, "name": name, "number": number }),
            )?;
            let id = &data["repository"]["pullRequest"]["id"];
            let mutation = if action == "ready" {
                "mutation($id: ID!) { markPullRequestReadyForReview(input: { pullRequestId: $id }) { pullRequest { id } } }"
            } else {
                "mutation($id: ID!) { convertPullRequestToDraft(input: { pullRequestId: $id }) { pullRequest { id } } }"
            };
            github_graphql(&project.host, &token, mutation, json!({ "id": id }))?;
        }
        _ => return Err(operation_error("runAction", &format!("Unsupported action: {action}"))),
    }
    Ok(Value::Null)
}

fn update_pr(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let project = require_project(dir, payload)?;
    let token = github_token(dir, &project.host)?;
    let number = payload["number"].as_u64().unwrap_or(0);
    let mut patch = serde_json::Map::new();
    if let Some(title) = payload["title"].as_str() {
        patch.insert("title".into(), json!(title));
    }
    if let Some(body) = payload["body"].as_str() {
        patch.insert("body".into(), json!(body));
    }
    if let Some(base) = payload["baseBranch"].as_str() {
        patch.insert("base".into(), json!(base));
    }
    github_rest(
        "PATCH",
        &project.host,
        &token,
        &format!("/repos/{}/pulls/{number}", project.repository),
        Some(Value::Object(patch)),
    )?;
    detail(dir, payload)
}

fn set_thread_resolution(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let project = require_project(dir, payload)?;
    let token = github_token(dir, &project.host)?;
    let thread_id = payload["threadId"].as_str().unwrap_or("");
    let resolved = payload["resolved"].as_bool().unwrap_or(true);
    let mutation = if resolved {
        "mutation($id: ID!) { resolveReviewThread(input: { threadId: $id }) { thread { isResolved } } }"
    } else {
        "mutation($id: ID!) { unresolveReviewThread(input: { threadId: $id }) { thread { isResolved } } }"
    };
    github_graphql(&project.host, &token, mutation, json!({ "id": thread_id }))?;
    Ok(Value::Null)
}

fn reply_to_thread(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let project = require_project(dir, payload)?;
    let token = github_token(dir, &project.host)?;
    let thread_id = payload["threadId"].as_str().unwrap_or("");
    let body = payload["body"].as_str().unwrap_or("");
    let mutation = "mutation($id: ID!, $body: String!) { addPullRequestReviewThreadReply(input: { pullRequestReviewThreadId: $id, body: $body }) { comment { id url } } }";
    let res = github_graphql(
        &project.host,
        &token,
        mutation,
        json!({ "id": thread_id, "body": body }),
    )?;
    Ok(res["addPullRequestReviewThreadReply"]["comment"].clone())
}

fn submit_review(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let project = require_project(dir, payload)?;
    let token = github_token(dir, &project.host)?;
    let number = payload["number"].as_u64().unwrap_or(0);
    let event = match payload["verdict"].as_str().unwrap_or("comment") {
        "approve" => "APPROVE",
        "request-changes" => "REQUEST_CHANGES",
        _ => "COMMENT",
    };
    let body = payload["body"].as_str().unwrap_or("");
    let comments: Vec<Value> = payload["comments"]
        .as_array()
        .into_iter()
        .flatten()
        .map(pull_request_review::rest_comment)
        .collect();
    let mut review = json!({ "event": event, "body": body, "comments": comments });
    let pull = format!("/repos/{}/pulls/{number}", project.repository);
    if let Some(expected) = payload["expectedHeadSha"].as_str() {
        let current = github_rest("GET", &project.host, &token, &pull, None)?;
        let head = current["head"]["sha"].as_str().unwrap_or("");
        pull_request_merge::moved_head(head, expected, "submitReview")?;
        review["commit_id"] = head.into();
    }
    github_rest(
        "POST",
        &project.host,
        &token,
        &format!("{pull}/reviews"),
        Some(review),
    )?;
    Ok(Value::Null)
}

pub(crate) fn diff(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let project = require_project(dir, payload)?;
    let token = github_token(dir, &project.host)?;
    let number = payload["number"].as_u64().unwrap_or(0);
    let commit = payload["commit"].as_str().map(str::trim).filter(|s| !s.is_empty());
    let path = if let Some(sha) = commit {
        format!("/repos/{}/commits/{sha}", project.repository)
    } else {
        format!("/repos/{}/pulls/{number}", project.repository)
    };
    let patch = github_raw(&project.host, &token, &path, "application/vnd.github.v3.diff")?;
    Ok(json!({
        "patch": patch,
        "truncated": false,
        "nextCursor": Value::Null,
        "withheldFilesReadable": false,
    }))
}

fn diff_file_contents(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let project = require_project(dir, payload)?;
    let token = github_token(dir, &project.host)?;
    let number = payload["number"].as_u64().unwrap_or(0);
    let change_type = payload["changeType"].as_str().unwrap_or("change");
    let old_path = payload["oldPath"].as_str().unwrap_or("").trim();
    let new_path = payload["newPath"].as_str().unwrap_or("").trim();
    let (base_ref, head_ref) = if let Some(sha) = payload["commit"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        (format!("{sha}^"), sha.to_owned())
    } else {
        let pr = github_rest(
            "GET",
            &project.host,
            &token,
            &format!("/repos/{}/pulls/{number}", project.repository),
            None,
        )?;
        let base_sha = pr["base"]["sha"].as_str().unwrap_or("HEAD").to_owned();
        let head_sha = pr["head"]["sha"].as_str().unwrap_or("HEAD").to_owned();
        (base_sha, head_sha)
    };
    let fetch_file = |file_path: &str, git_ref: &str| -> String {
        if file_path.is_empty() {
            return String::new();
        }
        let api_path = format!(
            "/repos/{}/contents/{}?ref={}",
            project.repository,
            file_path.trim_start_matches('/'),
            git_ref
        );
        github_raw(&project.host, &token, &api_path, "application/vnd.github.v3.raw")
            .unwrap_or_default()
    };
    let old_contents = if change_type == "new" {
        String::new()
    } else {
        fetch_file(old_path, &base_ref)
    };
    let new_contents = if change_type == "deleted" {
        String::new()
    } else {
        fetch_file(new_path, &head_ref)
    };
    Ok(json!({
        "oldContents": old_contents,
        "newContents": new_contents,
    }))
}

fn files_viewed(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let project = require_project(dir, payload)?;
    let token = github_token(dir, &project.host)?;
    let (owner, name) = split_repo(&project.repository)?;
    let number = payload["number"].as_u64().unwrap_or(0);
    let query = "query($owner: String!, $name: String!, $number: Int!) { repository(owner: $owner, name: $name) { pullRequest(number: $number) { files(first: 100) { pageInfo { hasNextPage } nodes { path viewerViewedState } } } } }";
    let data = github_graphql(
        &project.host,
        &token,
        query,
        json!({ "owner": owner, "name": name, "number": number }),
    )?;
    let files_node = &data["repository"]["pullRequest"]["files"];
    let files: Vec<Value> = files_node["nodes"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|f| {
                    let path = f["path"].as_str()?;
                    let state = match f["viewerViewedState"].as_str().unwrap_or("UNVIEWED") {
                        "VIEWED" => "viewed",
                        "DISMISSED" => "dismissed",
                        _ => "unviewed",
                    };
                    if state == "unviewed" {
                        return None;
                    }
                    Some(json!({ "path": path, "state": state }))
                })
                .collect()
        })
        .unwrap_or_default();
    let truncated = files_node["pageInfo"]["hasNextPage"].as_bool().unwrap_or(false);
    Ok(json!({ "files": files, "truncated": truncated }))
}

fn set_files_viewed(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let project = require_project(dir, payload)?;
    let token = github_token(dir, &project.host)?;
    let (owner, name) = split_repo(&project.repository)?;
    let number = payload["number"].as_u64().unwrap_or(0);
    let id_query = "query($owner: String!, $name: String!, $number: Int!) { repository(owner: $owner, name: $name) { pullRequest(number: $number) { id } } }";
    let data = github_graphql(
        &project.host,
        &token,
        id_query,
        json!({ "owner": owner, "name": name, "number": number }),
    )?;
    let Some(pr_id) = data["repository"]["pullRequest"]["id"].as_str() else {
        return Err(operation_error("setFilesViewed", "Pull request not found"));
    };
    if let Some(files) = payload["files"].as_array() {
        for f in files {
            let Some(path) = f["path"].as_str() else { continue };
            let viewed = f["viewed"].as_bool().unwrap_or(true);
            let mutation = if viewed {
                "mutation($id: ID!, $path: String!) { markFileAsViewed(input: { pullRequestId: $id, path: $path }) { clientMutationId } }"
            } else {
                "mutation($id: ID!, $path: String!) { unmarkFileAsViewed(input: { pullRequestId: $id, path: $path }) { clientMutationId } }"
            };
            github_graphql(&project.host, &token, mutation, json!({ "id": pr_id, "path": path }))?;
        }
    }
    Ok(Value::Null)
}

fn update_comment(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let project = require_project(dir, payload)?;
    let token = github_token(dir, &project.host)?;
    let id = payload["commentId"].as_str().unwrap_or("");
    let kind = payload["kind"].as_str().unwrap_or("issue-comment");
    let body = payload["body"].as_str().unwrap_or("");
    let mutation = if kind == "review-comment" {
        "mutation($id: ID!, $body: String!) { updatePullRequestReviewComment(input: { pullRequestReviewCommentId: $id, body: $body }) { pullRequestReviewComment { id } } }"
    } else {
        "mutation($id: ID!, $body: String!) { updateIssueComment(input: { id: $id, body: $body }) { issueComment { id } } }"
    };
    github_graphql(&project.host, &token, mutation, json!({ "id": id, "body": body }))?;
    Ok(Value::Null)
}

fn set_reaction(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let project = require_project(dir, payload)?;
    let token = github_token(dir, &project.host)?;
    let content = match payload["content"].as_str().unwrap_or("") {
        "thumbs-up" => "THUMBS_UP",
        "thumbs-down" => "THUMBS_DOWN",
        "laugh" => "LAUGH",
        "hooray" => "HOORAY",
        "confused" => "CONFUSED",
        "heart" => "HEART",
        "rocket" => "ROCKET",
        "eyes" => "EYES",
        other => return Err(operation_error("setReaction", &format!("Unsupported reaction: {other}"))),
    };
    let reacted = payload["reacted"].as_bool().unwrap_or(true);
    let subject_id = if let Some(sid) = payload["subjectId"].as_str().filter(|s| !s.is_empty()) {
        sid.to_owned()
    } else {
        let (owner, name) = split_repo(&project.repository)?;
        let number = payload["number"].as_u64().unwrap_or(0);
        let id_query = "query($owner: String!, $name: String!, $number: Int!) { repository(owner: $owner, name: $name) { pullRequest(number: $number) { id } } }";
        let data = github_graphql(
            &project.host,
            &token,
            id_query,
            json!({ "owner": owner, "name": name, "number": number }),
        )?;
        data["repository"]["pullRequest"]["id"]
            .as_str()
            .ok_or_else(|| operation_error("setReaction", "Pull request not found"))?
            .to_owned()
    };
    let mutation = if reacted {
        "mutation($id: ID!, $content: ReactionContent!) { addReaction(input: { subjectId: $id, content: $content }) { clientMutationId } }"
    } else {
        "mutation($id: ID!, $content: ReactionContent!) { removeReaction(input: { subjectId: $id, content: $content }) { clientMutationId } }"
    };
    github_graphql(
        &project.host,
        &token,
        mutation,
        json!({ "id": subject_id, "content": content }),
    )?;
    Ok(Value::Null)
}

fn reviewer_candidates(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let project = require_project(dir, payload)?;
    let token = github_token(dir, &project.host)?;
    let (owner, name) = split_repo(&project.repository)?;
    let number = payload["number"].as_u64().unwrap_or(0);
    let search = payload["query"].as_str().unwrap_or("");
    let query = "query($owner: String!, $name: String!, $number: Int!, $search: String) { repository(owner: $owner, name: $name) { pullRequest(number: $number) { reviewRequests(first: 50) { nodes { requestedReviewer { ... on User { login } } } } } assignableUsers(first: 50, query: $search) { pageInfo { hasNextPage } nodes { login name avatarUrl } } } }";
    let data = github_graphql(
        &project.host,
        &token,
        query,
        json!({ "owner": owner, "name": name, "number": number, "search": search }),
    )?;
    let requested: std::collections::HashSet<String> = data["repository"]["pullRequest"]["reviewRequests"]["nodes"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|n| n["requestedReviewer"]["login"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let users = &data["repository"]["assignableUsers"];
    let candidates: Vec<Value> = users["nodes"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|u| {
                    let login = u["login"].as_str()?;
                    Some(json!({
                        "id": login,
                        "kind": "user",
                        "login": login,
                        "name": u["name"],
                        "avatarUrl": u["avatarUrl"],
                        "isRequested": requested.contains(login),
                    }))
                })
                .collect()
        })
        .unwrap_or_default();
    let truncated = users["pageInfo"]["hasNextPage"].as_bool().unwrap_or(false);
    Ok(json!({ "candidates": candidates, "truncated": truncated }))
}

fn request_reviewers(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let project = require_project(dir, payload)?;
    let token = github_token(dir, &project.host)?;
    let number = payload["number"].as_u64().unwrap_or(0);
    let requested = payload["requested"].as_bool().unwrap_or(true);
    let mut users = Vec::new();
    let mut teams = Vec::new();
    if let Some(arr) = payload["reviewers"].as_array() {
        for r in arr {
            let Some(id) = r["id"].as_str() else { continue };
            if r["kind"].as_str() == Some("team") {
                teams.push(id.to_owned());
            } else {
                users.push(id.to_owned());
            }
        }
    }
    let method = if requested { "POST" } else { "DELETE" };
    github_rest(
        method,
        &project.host,
        &token,
        &format!("/repos/{}/pulls/{number}/requested_reviewers", project.repository),
        Some(json!({ "reviewers": users, "team_reviewers": teams })),
    )?;
    Ok(Value::Null)
}

fn label_candidates(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let project = require_project(dir, payload)?;
    let token = github_token(dir, &project.host)?;
    let d = detail(dir, payload)?;
    let applied: std::collections::HashSet<String> = d["labels"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|l| l["name"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let res = github_rest(
        "GET",
        &project.host,
        &token,
        &format!("/repos/{}/labels?per_page=100", project.repository),
        None,
    )?;
    let arr = res.as_array().cloned().unwrap_or_default();
    let truncated = arr.len() >= 100;
    let candidates: Vec<Value> = arr
        .iter()
        .filter_map(|l| {
            let name = l["name"].as_str()?;
            Some(json!({
                "name": name,
                "color": l["color"],
                "description": l["description"],
                "isApplied": applied.contains(name),
            }))
        })
        .collect();
    Ok(json!({ "candidates": candidates, "truncated": truncated }))
}

fn set_labels(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let project = require_project(dir, payload)?;
    let token = github_token(dir, &project.host)?;
    let number = payload["number"].as_u64().unwrap_or(0);
    let applied = payload["applied"].as_bool().unwrap_or(true);
    let changed: Vec<String> = payload["labels"]
        .as_array()
        .map(|arr| arr.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
        .unwrap_or_default();
    if applied {
        github_rest(
            "POST",
            &project.host,
            &token,
            &format!("/repos/{}/issues/{number}/labels", project.repository),
            Some(json!({ "labels": changed })),
        )?;
    } else {
        for label in changed {
            // A path segment: a form encoding would send a space as a literal `+`.
            let encoded = percent_encoding::utf8_percent_encode(
                &label,
                percent_encoding::NON_ALPHANUMERIC,
            );
            let _ = github_rest(
                "DELETE",
                &project.host,
                &token,
                &format!("/repos/{}/issues/{number}/labels/{encoded}", project.repository),
                None,
            )?;
        }
    }
    Ok(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalidating_a_reference_drops_only_its_cached_reads() {
        let key = |number| ("github.com".to_owned(), "o/invalidate".to_owned(), number);
        let held = |number| detail_cache().lock().unwrap().contains_key(&key(number));
        for number in [1, 2] {
            detail_cache().lock().unwrap().insert(key(number), (Value::Null, Instant::now()));
        }
        let reference = json!({"reference":{"repository":"O/Invalidate","number":1}});
        handle(Path::new("."), "pullRequests.invalidate", &reference).unwrap();
        assert!(!held(1) && held(2));
        handle(Path::new("."), "pullRequests.invalidate", &json!({"filesViewedOnly":true})).unwrap();
        assert!(held(2));
    }

    #[test]
    fn routing_resolves_the_project_before_it_answers() {
        let dir = tempfile::tempdir().unwrap();
        let reference = json!({"projectId":"missing","repository":"o/r","number":1});
        let error = handle(dir.path(), "pullRequests.routing", &reference).unwrap_err();
        assert_eq!(error["_tag"], "PullRequestOperationError");
        assert_eq!(error["operation"], "resolveRepository");
    }
}
