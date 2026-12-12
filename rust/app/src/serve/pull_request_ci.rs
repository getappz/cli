//! A pull request's CI checks, for the `ci_logs` and `ci_rerun` tools. GitHub only.
use super::pull_requests::{github_graphql, github_token, http_agent, rest_endpoint};
use serde_json::{Value, json};
use std::{collections::HashMap, io::Read, path::Path, sync::LazyLock};

/// The pull request a tool call named, once its thread and project are read.
pub(crate) struct Target {
    pub project_id: String,
    pub host: String,
    pub repository: String,
    pub number: u64,
    pub url: String,
    /// Set when only the host knows which branch the thread's new PR was opened from.
    pub expect_head: Option<Value>,
}

pub(crate) enum ApiError {
    /// The host answered, so only the check that asked is affected.
    Refused(String),
    /// Sign-in, rate limit or transport: nothing else will work either.
    Failed(String),
}

/// `(method, path)` to the response body and whether it was cut off.
type Rest<'a> = dyn Fn(&str, &str) -> Result<(String, bool), ApiError> + 'a;

const LOG_MAX_BYTES: u64 = 16 * 1024 * 1024;
const LOG_TAIL_MAX_CHARS: usize = 32_000;
const DEFAULT_CHECK_LOGS: usize = 5;
const NOT_A_LOG: &str = "This check is not a GitHub Actions job, so GitHub holds no log for it.";
const NOT_A_JOB: &str = "This check is not a GitHub Actions job, so GitHub cannot re-run it.";
const ONE_JOB_AT_A_TIME: &str =
    "GitHub re-runs one job of a run at a time. Re-run this one after the other finishes.";

const CHECKS_QUERY: &str = r#"
query PullRequestChecks($owner: String!, $name: String!, $number: Int!, $after: String, $required: Boolean!) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      headRefName
      commits(last: 1) {
        nodes {
          commit {
            statusCheckRollup {
              contexts(first: 100, after: $after) {
                nodes {
                  ... on StatusContext { context state targetUrl description isRequired(pullRequestNumber: $number) @include(if: $required) }
                  ... on CheckRun {
                    name status conclusion startedAt completedAt detailsUrl
                    isRequired(pullRequestNumber: $number) @include(if: $required)
                    checkSuite { workflowRun { event runNumber workflow { id name } } }
                  }
                }
                pageInfo { hasNextPage endCursor }
              }
            }
          }
        }
      }
    }
  }
}
"#;

#[derive(Debug)]
struct Check {
    name: String,
    status: &'static str,
    description: Option<String>,
    url: Option<String>,
    required: Option<bool>,
}

impl Check {
    fn failed(&self) -> bool {
        matches!(self.status, "failure" | "cancelled")
    }
}

fn trimmed(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn status_of(raw: &Value) -> &'static str {
    let status = trimmed(&raw["status"]).map(str::to_ascii_uppercase);
    if status.is_some_and(|status| status != "COMPLETED") {
        return "pending";
    }
    let conclusion = trimmed(&raw["conclusion"]).or_else(|| trimmed(&raw["state"]));
    match conclusion.map(str::to_ascii_uppercase).as_deref() {
        Some("SUCCESS") => "success",
        Some("ACTION_REQUIRED") => "action-required",
        Some("FAILURE" | "ERROR" | "TIMED_OUT" | "STARTUP_FAILURE") => "failure",
        Some("CANCELLED") => "cancelled",
        Some("SKIPPED") => "skipped",
        Some("PENDING" | "EXPECTED") => "pending",
        _ => "neutral",
    }
}

/// One check per workflow and name, newest first wins, failures first. A newer pull request run
/// of a workflow also supersedes an older run's cancelled checks.
fn checks_of(raw: &[Value]) -> Vec<Check> {
    let run_of = |check: &Value| -> Option<(String, u64)> {
        let run = &check["checkSuite"]["workflowRun"];
        let event = run["event"].as_str()?;
        Some((
            format!("{} {event}", run["workflow"]["id"]),
            run["runNumber"].as_u64()?,
        ))
    };
    let mut newest_run: HashMap<String, u64> = HashMap::new();
    for check in raw {
        let event = check["checkSuite"]["workflowRun"]["event"].as_str();
        let Some((lineage, number)) =
            run_of(check).filter(|_| matches!(event, Some("pull_request" | "pull_request_target")))
        else {
            continue;
        };
        let named = format!("{lineage} {}", trimmed(&check["name"]).unwrap_or_default());
        for key in [lineage, named] {
            let newest = newest_run.entry(key).or_insert(number);
            *newest = (*newest).max(number);
        }
    }

    // (workflow name, time, check), in the order each key first appeared.
    let mut kept: Vec<(String, Option<String>, Check)> = Vec::new();
    for raw in raw {
        let Some(name) = trimmed(&raw["name"]).or_else(|| trimmed(&raw["context"])) else {
            continue;
        };
        let status = status_of(raw);
        if status == "cancelled"
            && let Some((lineage, number)) = run_of(raw)
        {
            // Branch protection names required checks, so only a newer same-name check replaces one.
            let replaced_by = if raw["isRequired"] == true {
                format!("{lineage} {name}")
            } else {
                lineage
            };
            if newest_run
                .get(&replaced_by)
                .is_some_and(|newest| number < *newest)
            {
                continue;
            }
        }
        let workflow = trimmed(&raw["checkSuite"]["workflowRun"]["workflow"]["name"])
            .unwrap_or_default()
            .to_owned();
        let at = if status == "pending" {
            Some("9999-12-31T23:59:59Z".to_owned())
        } else {
            [&raw["completedAt"], &raw["startedAt"]]
                .into_iter()
                .find_map(|at| trimmed(at).filter(|at| *at != "0001-01-01T00:00:00Z"))
                .map(str::to_owned)
        };
        let check = Check {
            name: name.to_owned(),
            status,
            description: trimmed(&raw["description"]).map(str::to_owned),
            required: raw["isRequired"].as_bool(),
            url: trimmed(&raw["detailsUrl"])
                .or_else(|| trimmed(&raw["targetUrl"]))
                .map(str::to_owned),
        };
        match kept
            .iter_mut()
            .find(|(other, _, kept)| *other == workflow && kept.name == check.name)
        {
            // GitHub's timestamps share one format, and a missing one is older than any.
            Some(entry) if at >= entry.1 => *entry = (workflow, at, check),
            Some(_) => {}
            None => kept.push((workflow, at, check)),
        }
    }

    let mut names: HashMap<String, usize> = HashMap::new();
    for (_, _, check) in &kept {
        *names.entry(check.name.clone()).or_default() += 1;
    }
    let mut checks: Vec<Check> = kept
        .into_iter()
        .map(|(workflow, _, mut check)| {
            if !workflow.is_empty() && names[&check.name] > 1 {
                check.name = format!("{workflow} / {}", check.name);
            }
            check
        })
        .collect();
    checks.sort_by_key(|check| !check.failed());
    checks
}

fn select(checks: Vec<Check>, named: Option<&str>, operation: &str) -> Result<Vec<Check>, String> {
    let Some(named) = named else {
        return Ok(checks.into_iter().filter(Check::failed).collect());
    };
    let wanted = named.trim().to_lowercase();
    let all = checks
        .iter()
        .map(|check| check.name.clone())
        .collect::<Vec<_>>()
        .join(", ");
    let matches: Vec<Check> = checks
        .into_iter()
        .filter(|check| check.name.to_lowercase() == wanted)
        .collect();
    if matches.is_empty() {
        let all = if all.is_empty() { "none" } else { &all };
        return Err(failure(
            operation,
            &format!("No check is named {named}. Checks: {all}."),
        ));
    }
    Ok(matches)
}

fn failure(operation: &str, detail: &str) -> String {
    format!("Pull request operation {operation} failed: {detail}")
}

fn job_id(url: &str) -> Option<&str> {
    static NESTED: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"/runs/\d+/jobs?/(\d+)(?:[/?#]|$)").unwrap());
    static CHECK_RUN: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^https://[^/]+/[^/]+/[^/]+/runs/(\d+)(?:[/?#]|$)").unwrap()
    });
    NESTED
        .captures(url)
        .or_else(|| CHECK_RUN.captures(url))
        .and_then(|found| found.get(1))
        .map(|id| id.as_str())
}

/// The last `lines` lines of a log, where a failure usually is, within 32,000 UTF-16 units.
fn tail(text: &str, lines: usize) -> (String, bool) {
    let all: Vec<&str> = text
        .strip_suffix('\n')
        .unwrap_or(text)
        .split('\n')
        .collect();
    let log = all[all.len().saturating_sub(lines)..].join("\n");
    let mut units = 0;
    for (at, character) in log.char_indices().rev() {
        units += character.len_utf16();
        if units > LOG_TAIL_MAX_CHARS {
            return (log[at + character.len_utf8()..].to_owned(), true);
        }
    }
    let truncated = all.len() > lines;
    (log, truncated)
}

/// A job that never started or whose log expired has no log; its check run says why.
fn missing_log(
    rest: &Rest,
    repository: &str,
    id: &str,
    fallback: &str,
) -> Result<String, ApiError> {
    let read = |path: String| match rest("GET", &path) {
        Ok((body, _)) => Ok(serde_json::from_str::<Value>(&body).ok()),
        Err(ApiError::Refused(_)) => Ok(None),
        Err(error) => Err(error),
    };
    let run = read(format!("/repos/{repository}/check-runs/{id}"))?;
    let annotations = read(format!(
        "/repos/{repository}/check-runs/{id}/annotations?per_page=50"
    ))?;
    let (Some(run), Some(annotations)) = (run, annotations) else {
        return Ok(fallback.to_owned());
    };
    let Some(annotations) = annotations.as_array() else {
        return Ok(fallback.to_owned());
    };
    let mut lines = vec![match run["conclusion"].as_str() {
        Some(conclusion) => {
            format!("GitHub returned no log for this job; it concluded {conclusion}.")
        }
        None => "GitHub returned no log for this job.".to_owned(),
    }];
    for key in ["title", "summary"] {
        lines.extend(run["output"][key].as_str().map(str::to_owned));
    }
    lines.extend(annotations.iter().map(|annotation| {
        let message = annotation["message"].as_str().unwrap_or_default();
        match annotation["annotation_level"].as_str() {
            Some(level) => format!("{level}: {message}"),
            None => message.to_owned(),
        }
    }));
    lines.retain(|line| !line.trim().is_empty());
    Ok(lines.join("\n"))
}

fn read_logs(
    rest: &Rest,
    repository: &str,
    checks: &[Check],
    named: bool,
    lines: usize,
) -> Result<Vec<Value>, ApiError> {
    // Many failing checks would flood the agent's context; the rest stay a name away.
    let shown = if named {
        checks.len()
    } else {
        DEFAULT_CHECK_LOGS.min(checks.len())
    };
    let entry = |check: &Check, log: Option<String>, truncated: bool, detail: Option<String>| json!({"name":check.name,"url":check.url,"log":log,"truncated":truncated,"detail":detail});
    let mut logs = Vec::new();
    for check in &checks[..shown] {
        let Some(id) = check.url.as_deref().and_then(job_id) else {
            logs.push(entry(check, None, false, Some(NOT_A_LOG.into())));
            continue;
        };
        logs.push(
            match rest(
                "GET",
                &format!("/repos/{repository}/actions/jobs/{id}/logs"),
            ) {
                Ok((body, cut)) => {
                    let (log, truncated) = tail(&body, lines);
                    let detail =
                        cut.then(|| "The log is too large; this is from its start.".to_owned());
                    entry(check, Some(log), truncated || cut, detail)
                }
                Err(ApiError::Refused(message)) => {
                    let detail = missing_log(rest, repository, id, &message)?;
                    entry(check, None, false, Some(detail))
                }
                Err(error) => return Err(error),
            },
        );
    }
    logs.extend(checks[shown..].iter().map(|check| {
        let detail = "Not read, to keep the reply short. Ask for this check by name.";
        entry(check, None, false, Some(detail.into()))
    }));
    Ok(logs)
}

/// The run's failed job ids, empty when they cannot all be seen.
fn failed_jobs(rest: &Rest, repository: &str, run: u64) -> Result<Vec<String>, ApiError> {
    let path = format!("/repos/{repository}/actions/runs/{run}/jobs?filter=latest&per_page=100");
    let body = match rest("GET", &path) {
        Ok((body, _)) => serde_json::from_str::<Value>(&body).unwrap_or_default(),
        Err(ApiError::Refused(_)) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let jobs = body["jobs"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    if body["total_count"]
        .as_u64()
        .is_none_or(|total| total > jobs.len() as u64)
    {
        return Ok(Vec::new());
    }
    Ok(jobs
        .iter()
        .filter(|job| {
            matches!(
                job["conclusion"].as_str(),
                Some("failure" | "cancelled" | "timed_out" | "startup_failure")
            )
        })
        .map(|job| job["id"].to_string())
        .collect())
}

fn rerun(rest: &Rest, repository: &str, checks: &[Check]) -> Result<Vec<Value>, ApiError> {
    let root = format!("/repos/{repository}/actions");
    // (job id, run id) of each check, or why it cannot be re-run.
    let mut located = Vec::new();
    for check in checks {
        let found = match check.url.as_deref().and_then(job_id) {
            None => Err(NOT_A_JOB.to_owned()),
            Some(id) => match rest("GET", &format!("{root}/jobs/{id}")) {
                Ok((body, _)) => serde_json::from_str::<Value>(&body)
                    .ok()
                    .and_then(|job| job["run_id"].as_u64())
                    .map(|run| (id.to_owned(), run))
                    .ok_or_else(|| NOT_A_JOB.to_owned()),
                Err(ApiError::Refused(message)) => Err(message),
                Err(error) => return Err(error),
            },
        };
        located.push(found);
    }

    // GitHub refuses a second job re-run while the run re-runs, so a run's jobs go together.
    let mut runs: Vec<(u64, Vec<&str>)> = Vec::new();
    for (id, run) in located.iter().flatten() {
        match runs.iter_mut().find(|(other, _)| other == run) {
            Some((_, jobs)) => jobs.push(id),
            None => runs.push((*run, vec![id])),
        }
    }
    let post = |path: String| match rest("POST", &path) {
        Ok(_) => Ok(None),
        Err(ApiError::Refused(message)) => Ok(Some(message)),
        Err(error) => Err(error),
    };
    let mut outcomes: HashMap<&str, Option<String>> = HashMap::new();
    for (run, jobs) in &runs {
        if jobs.len() > 1 {
            // Re-running a run's failed jobs fits only when they are exactly the selection.
            let failed = failed_jobs(rest, repository, *run)?;
            if failed.len() == jobs.len() && jobs.iter().all(|job| failed.iter().any(|f| f == job))
            {
                let outcome = post(format!("{root}/runs/{run}/rerun-failed-jobs"))?;
                outcomes.extend(jobs.iter().map(|job| (*job, outcome.clone())));
                continue;
            }
        }
        outcomes.insert(jobs[0], post(format!("{root}/jobs/{}/rerun", jobs[0]))?);
        outcomes.extend(
            jobs[1..]
                .iter()
                .map(|job| (*job, Some(ONE_JOB_AT_A_TIME.to_owned()))),
        );
    }
    Ok(checks
        .iter()
        .zip(&located)
        .map(|(check, found)| {
            let (rerun, detail) = match found {
                Ok((id, _)) => {
                    let outcome = outcomes.get(id.as_str()).cloned().flatten();
                    (outcome.is_none(), outcome)
                }
                Err(why) => (false, Some(why.clone())),
            };
            json!({"name":check.name,"rerun":rerun,"detail":detail})
        })
        .collect())
}

fn http(host: &str, token: &str, method: &str, path: &str) -> Result<(String, bool), ApiError> {
    let response = http_agent()
        .request(method, &rest_endpoint(host, path))
        .set("Authorization", &format!("Bearer {token}"))
        .set("User-Agent", "t3-code")
        .set("Accept", "application/vnd.github+json")
        .call();
    match response {
        // A log redirects to storage; ureq drops the credential on the way.
        Ok(response) => {
            let mut body = Vec::new();
            response
                .into_reader()
                .take(LOG_MAX_BYTES + 1)
                .read_to_end(&mut body)
                .map_err(|error| ApiError::Failed(error.to_string()))?;
            let cut = body.len() as u64 > LOG_MAX_BYTES;
            body.truncate(LOG_MAX_BYTES as usize);
            Ok((String::from_utf8_lossy(&body).into_owned(), cut))
        }
        Err(ureq::Error::Status(status, response)) => {
            let limited = status == 429 || response.header("x-ratelimit-remaining") == Some("0");
            let body = response.into_string().unwrap_or_default();
            let message = serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|body| body["message"].as_str().map(str::to_owned))
                .unwrap_or(body);
            let message = format!("GitHub HTTP {status}: {message}");
            Err(if status == 401 || limited {
                ApiError::Failed(message)
            } else {
                ApiError::Refused(message)
            })
        }
        Err(error) => Err(ApiError::Failed(error.to_string())),
    }
}

/// The head commit's check contexts and the pull request's head branch.
fn read_pull_request(
    token: &str,
    target: &Target,
    operation: &str,
) -> Result<(Vec<Value>, Value), String> {
    let (owner, name) = target
        .repository
        .split_once('/')
        .ok_or_else(|| failure(operation, "Invalid repository."))?;
    let mut raw = Vec::new();
    let mut after = Value::Null;
    loop {
        let data = github_graphql(
            &target.host,
            token,
            CHECKS_QUERY,
            json!({"owner":owner,"name":name,"number":target.number,"after":after,
                "required":target.host == "github.com"}),
        )
        .map_err(|error| {
            let detail = error["detail"].as_str().unwrap_or("GitHub request failed.");
            failure(operation, detail)
        })?;
        let pull = &data["repository"]["pullRequest"];
        if pull.is_null() {
            let detail = format!("Pull request #{} was not found.", target.number);
            return Err(failure(operation, &detail));
        }
        let contexts = &pull["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["contexts"];
        raw.extend(contexts["nodes"].as_array().into_iter().flatten().cloned());
        after = contexts["pageInfo"]["endCursor"].clone();
        // Bounded so a bad cursor cannot loop.
        if contexts["pageInfo"]["hasNextPage"] != true || after.is_null() || raw.len() >= 1_000 {
            return Ok((raw, pull["headRefName"].clone()));
        }
    }
}

pub(super) const BRANCH_HAS_NONE: &str =
    "This thread's branch has no known PR. Pass number, or open one with pull_request_create.";

/// The head commit's checks in the contract's `PullRequestCheck` shape.
pub(super) fn check_runs(dir: &Path, target: &Target) -> Result<Vec<Value>, String> {
    let token = token(dir, &target.host, "read")?;
    let (raw, _) = read_pull_request(&token, target, "read")?;
    Ok(checks_of(&raw)
        .into_iter()
        .map(|check| {
            let mut shown = json!({"name":check.name,"status":check.status,
                "description":check.description,"url":check.url});
            if let Some(required) = check.required {
                shown["required"] = required.into();
            }
            shown
        })
        .collect())
}

fn token(dir: &Path, host: &str, operation: &str) -> Result<String, String> {
    github_token(dir, host).map_err(|error| {
        let detail = error["requirement"]
            .as_str()
            .or_else(|| error["detail"].as_str())
            .unwrap_or("No GitHub credential.");
        failure(operation, detail)
    })
}

/// Runs `ci_logs` or `ci_rerun` on a resolved pull request. The error is the tool's whole message.
pub(crate) fn call(dir: &Path, tool: &str, args: &Value, target: &Target) -> Result<Value, String> {
    let operation = if tool == "ci_logs" {
        "checkLogs"
    } else {
        "rerunChecks"
    };
    let token = token(dir, &target.host, operation)?;
    let (raw, head) = read_pull_request(&token, target, operation)?;
    if target
        .expect_head
        .as_ref()
        .is_some_and(|expected| *expected != head)
    {
        return Err(BRANCH_HAS_NONE.into());
    }
    let named = args["check"].as_str();
    let checks = select(checks_of(&raw), named, operation)?;
    let rest = |method: &str, path: &str| http(&target.host, &token, method, path);
    let results = if tool == "ci_logs" {
        let lines = args["tailLines"].as_u64().unwrap_or(200) as usize;
        read_logs(&rest, &target.repository, &checks, named.is_some(), lines)
    } else {
        rerun(&rest, &target.repository, &checks)
    }
    .map_err(|error| {
        let (ApiError::Refused(detail) | ApiError::Failed(detail)) = error;
        failure(operation, &detail)
    })?;
    Ok(
        json!({"host":target.host,"repository":target.repository,"number":target.number,
        "url":target.url,"checks":results}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn run(name: &str, conclusion: &str, number: u64, job: u64) -> Value {
        json!({"name":name,"status":"COMPLETED","conclusion":conclusion,
            "completedAt":format!("2026-01-0{number}T00:00:00Z"),
            "detailsUrl":format!("https://github.com/o/r/actions/runs/7/job/{job}"),
            "checkSuite":{"workflowRun":{"event":"pull_request","runNumber":number,
                "workflow":{"id":"w","name":"CI"}}}})
    }

    #[test]
    fn selects_the_checks_node_would() {
        let raw = [
            run("lint", "SUCCESS", 2, 1),
            run("test", "FAILURE", 1, 2),
            run("test", "SUCCESS", 2, 3),
            run("matrix", "CANCELLED", 1, 4),
            json!({"context":"deploy","state":"ERROR","targetUrl":"https://example.test/1"}),
        ];
        let failing = select(checks_of(&raw), None, "checkLogs").unwrap();
        assert_eq!(
            failing.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            ["deploy"]
        );
        assert_eq!(
            select(checks_of(&raw), Some(" LINT "), "checkLogs").unwrap()[0].name,
            "lint"
        );
        assert_eq!(
            select(checks_of(&raw), Some("nope"), "checkLogs").unwrap_err(),
            "Pull request operation checkLogs failed: No check is named nope. Checks: deploy, lint, test."
        );
    }

    #[test]
    fn names_the_workflow_when_two_share_a_check_name() {
        let mut other = run("test", "FAILURE", 1, 2);
        other["checkSuite"]["workflowRun"]["workflow"] = json!({"id":"x","name":"Nightly"});
        let checks = checks_of(&[run("test", "SUCCESS", 1, 1), other]);
        assert_eq!(
            checks.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            ["Nightly / test", "CI / test"]
        );
    }

    #[test]
    fn tails_by_line_and_by_length() {
        assert_eq!(tail("a\nb\nc\n", 2), ("b\nc".to_owned(), true));
        assert_eq!(tail("a\nb", 2), ("a\nb".to_owned(), false));
        let (log, truncated) = tail(&format!("x{}", "𝄞".repeat(16_000)), 5);
        assert_eq!((log.chars().count(), truncated), (16_000, true));
    }

    #[test]
    fn reads_logs_and_explains_a_missing_one() {
        let checks = checks_of(&[run("a", "FAILURE", 1, 11), run("b", "FAILURE", 1, 12)]);
        let rest = |_: &str, path: &str| match path {
            "/repos/o/r/actions/jobs/11/logs" => Ok(("one\ntwo\n".to_owned(), false)),
            "/repos/o/r/actions/jobs/12/logs" => Err(ApiError::Refused("gone".into())),
            "/repos/o/r/check-runs/12" => Ok((
                r#"{"conclusion":"failure","output":{"title":"Billing"}}"#.to_owned(),
                false,
            )),
            _ => Ok((
                r#"[{"annotation_level":"failure","message":"never started"}]"#.to_owned(),
                false,
            )),
        };
        let logs = read_logs(&rest, "o/r", &checks, false, 1).ok().unwrap();
        assert_eq!(logs[0]["log"], "two");
        assert_eq!(logs[0]["truncated"], true);
        assert_eq!(
            logs[1]["detail"],
            "GitHub returned no log for this job; it concluded failure.\nBilling\nfailure: never started"
        );
    }

    #[test]
    fn reruns_a_runs_failed_jobs_together_only_when_they_are_the_selection() {
        let checks = checks_of(&[run("a", "FAILURE", 1, 11), run("b", "FAILURE", 1, 12)]);
        for (total, expected) in [(2, "rerun-failed-jobs"), (101, "jobs/11/rerun")] {
            let posts = RefCell::new(Vec::new());
            let rest = |method: &str, path: &str| {
                if method == "POST" {
                    posts.borrow_mut().push(path.to_owned());
                    return Ok((String::new(), false));
                }
                if path.contains("/runs/7/jobs") {
                    let jobs = json!([{"id":11,"conclusion":"failure"},{"id":12,"conclusion":"timed_out"}]);
                    return Ok((json!({"total_count":total,"jobs":jobs}).to_string(), false));
                }
                Ok((r#"{"run_id":7}"#.to_owned(), false))
            };
            let results = rerun(&rest, "o/r", &checks).ok().unwrap();
            assert_eq!(posts.borrow().len(), 1);
            assert!(posts.borrow()[0].ends_with(expected));
            assert_eq!(results[0]["rerun"], true);
            assert_eq!(results[1]["rerun"], total == 2);
        }
    }
}
