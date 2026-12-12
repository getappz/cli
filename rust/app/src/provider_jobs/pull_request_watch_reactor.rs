//! `watch_pull_request` and Node's `PullRequestWatchReactor`: a watched pull request is read
//! every two minutes and its news wakes the thread. GitHub only.
use super::pull_request_links::{self, key_of, visible};
use super::pull_request_watch::{self as watching, NO_CHECKS_MS, Wake, Watch};
use super::*;
use crate::forge_urls::{self, Key};
use crate::serve::pull_request_handle;
use chrono::{DateTime, SecondsFormat, Utc};
use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

const SWEEP: Duration = Duration::from_secs(120);
const READ_FAILURE_LIMIT: u32 = 8;
/// Reread a quiet pull request at least this often, to catch edits.
const QUIET_REREAD_MS: i64 = 10 * 60_000;

/// Threads whose agent just ran a merge or close command.
static AGENT_ENDED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);
static WAKE: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// The agent needs no wake for a merge or close it made itself.
pub(super) fn agent_ran_close(thread_id: &str) {
    if let Ok(mut ended) = AGENT_ENDED.lock() {
        ended.insert(thread_id.to_owned());
    }
    WAKE.notify_one();
}

/// The host reads, so tests can answer them.
trait Host {
    fn read(&self, tag: &str, payload: &Value) -> std::result::Result<Value, Value>;
}

struct GitHub<'a>(&'a Path);

impl Host for GitHub<'_> {
    fn read(&self, tag: &str, payload: &Value) -> std::result::Result<Value, Value> {
        pull_request_handle(self.0, tag, payload)
    }
}

fn reference(project_id: &str, key: &Key) -> Value {
    json!({"projectId":project_id,"host":key.host,"repository":key.repository,"number":key.number,
        "allowStale":false})
}

fn now_iso(now: i64) -> String {
    DateTime::from_timestamp_millis(now)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn saved_watch(link: &Value) -> Option<Watch> {
    serde_json::from_value(link["watch"].clone()).ok()
}

fn links_mut(thread: &mut Value) -> impl Iterator<Item = &mut Value> {
    thread["pullRequests"].as_array_mut().into_iter().flatten()
}

fn end_watch(link: &mut Value, last: Option<&Watch>) {
    let Some(link) = link.as_object_mut() else {
        return;
    };
    let Some(mut ended) = link.remove("watch") else {
        return;
    };
    if let Some(last) = last {
        ended = json!(last);
    }
    link.insert("endedWatch".into(), ended);
}

fn checks_state(detail: &Value) -> Option<&'static str> {
    let checks = detail["checks"].as_array()?;
    let any = |statuses: &[&str]| {
        checks
            .iter()
            .any(|check| statuses.contains(&check["status"].as_str().unwrap_or_default()))
    };
    if checks.is_empty() {
        None
    } else if any(&["failure", "cancelled"]) {
        Some("failing")
    } else if any(&["pending", "action-required"]) {
        Some("pending")
    } else {
        Some("passing")
    }
}

pub(super) struct SetWatching {
    pub watching: bool,
    pub was_watching: bool,
    /// Set when the pull request already ended, so nothing is watched.
    pub state: Option<&'static str>,
    pub checks_state: Option<&'static str>,
}

/// `PullRequestWatchService.setWatching`. The pull request is linked already when watching
/// stops; a start links it.
pub(super) fn set_watching(
    dir: &Path,
    thread_id: &str,
    key: &Key,
    url: &str,
    watch: bool,
    until: Option<&str>,
) -> Result<SetWatching> {
    set_watching_from(dir, &GitHub(dir), thread_id, key, url, watch, until)
}

#[allow(clippy::too_many_arguments)]
fn set_watching_from(
    dir: &Path,
    host: &impl Host,
    thread_id: &str,
    key: &Key,
    url: &str,
    watch: bool,
    until: Option<&str>,
) -> Result<SetWatching> {
    let thread = organize::read_thread(&open(dir)?.unchecked_transaction()?, thread_id)?;
    if watch && thread["lineage"]["relationshipToParent"] == "subagent" {
        return Err("This thread is a subagent, so it cannot watch pull requests. Its parent thread owns the pull request: finish your task and report back instead.".into());
    }
    let find = |thread: &Value| {
        thread["pullRequests"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|link| visible(link) && key_of(link) == *key)
            .cloned()
    };
    let before = find(&thread).unwrap_or_default();
    let was_watching = !before["watch"].is_null();
    let ended = |state| {
        Ok(SetWatching {
            watching: false,
            was_watching,
            state: Some(state),
            checks_state: None,
        })
    };
    if watch && before["snapshot"]["state"] == "merged" {
        return ended("merged");
    }
    let mut checks = None;
    let mut checks_pending = None;
    if watch && !was_watching {
        let project = thread["projectId"].as_str().unwrap_or_default();
        // A failed read leaves the seed to the link's last sync.
        if let Ok(detail) = host.read("pullRequests.detail", &reference(project, key)) {
            match detail["state"].as_str() {
                Some("merged") => return ended("merged"),
                Some("closed") => return ended("closed"),
                _ => {}
            }
            checks = checks_state(&detail);
            checks_pending = Some(checks == Some("pending"));
        }
    }
    if watch && before.is_null() {
        pull_request_links::dispatch(
            dir,
            &json!({"type":"thread.pull-request.link","commandId":format!("server:mcp-pr-watch:{thread_id}:{}", id()),
                "threadId":thread_id,"host":key.host,"repository":key.repository,"number":key.number,
                "url":url,"source":"agent"}),
            || true,
        )?;
    }
    let mut db = open(dir)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut thread = organize::read_thread(&tx, thread_id)?;
    let at = now_iso(Utc::now().timestamp_millis());
    let mut watched = false;
    let mut changed = false;
    if let Some(link) = links_mut(&mut thread).find(|link| visible(link) && key_of(link) == *key) {
        let existing = saved_watch(link);
        if !watch {
            changed = existing.is_some();
            end_watch(link, None);
        } else if existing.is_none()
            // Stopped while the start read was in flight.
            && !before.is_null()
            && link["endedWatch"]["startedAt"] != before["endedWatch"]["startedAt"]
        {
        } else {
            let previous: Option<Watch> = serde_json::from_value(link["endedWatch"].clone()).ok();
            let mut next = existing
                .clone()
                .unwrap_or_else(|| started(&at, previous, checks_pending, &link["snapshot"]));
            match until {
                Some("merged") => next.until = Some("merged".into()),
                Some(_) => next.until = None,
                None => {}
            }
            changed = existing.as_ref() != Some(&next);
            link["watch"] = json!(next);
            if let Some(link) = link.as_object_mut() {
                link.remove("endedWatch");
            }
            watched = true;
        }
    }
    if changed {
        thread["updatedAt"] = at.as_str().into();
        organize::save_thread(&tx, thread_id, "thread.pull-request-synced", &thread, &at)?;
        tx.commit()?;
        super::worker::notify();
        publish_projection(thread_id);
        WAKE.notify_one();
    }
    Ok(SetWatching {
        watching: watched,
        was_watching,
        state: None,
        checks_state: checks,
    })
}

/// A new watch. Watching again must not repeat check or conflict news the last watch told.
fn started(at: &str, previous: Option<Watch>, pending: Option<bool>, snapshot: &Value) -> Watch {
    let previous_pending = previous.as_ref().and_then(|watch| watch.checks_pending);
    let pending =
        pending.unwrap_or(snapshot["checksState"] == "pending" || previous_pending == Some(true));
    let resumed = previous.map(|previous| Watch {
        until: None,
        ..previous
    });
    Watch {
        started_at: at.to_owned(),
        remarks_through: at.to_owned(),
        remark_ids: Vec::new(),
        wakes: 0,
        checks_pending: pending.then_some(true),
        ..resumed.unwrap_or_else(|| Watch {
            awaiting_baseline: Some("all".into()),
            ..Watch::default()
        })
    }
}

#[derive(Clone)]
struct Target {
    thread_id: String,
    project_id: String,
    link: Value,
    watch: Watch,
    /// Why the watch ends without a read.
    ends: bool,
    departing: bool,
}

fn targets(dir: &Path) -> Result<Vec<Target>> {
    let db = open(dir)?;
    let mut statement = db.prepare(
        "SELECT thread.thread_id,thread.project_id,thread.payload_json
         FROM orchestration_v2_projection_threads AS thread
         JOIN projection_projects AS project ON project.project_id=thread.project_id
         WHERE thread.deleted_at IS NULL AND thread.archived_at IS NULL AND project.deleted_at IS NULL
           AND instr(thread.payload_json,'\"watch\":') > 0",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    let mut targets = Vec::new();
    for row in rows {
        let (thread_id, project_id, payload) = row?;
        let thread: Value = serde_json::from_str(&payload)?;
        let ends = thread["handoff"]["state"] == "departed"
            || thread["settledOverride"] == "settled"
            || !thread["settledAt"].is_null()
            || thread["lineage"]["relationshipToParent"] == "subagent";
        let departing = thread["handoff"]["state"] == "departing";
        for link in thread["pullRequests"].as_array().into_iter().flatten() {
            if let Some(watch) = saved_watch(link).filter(|_| visible(link)) {
                targets.push(Target {
                    thread_id: thread_id.clone(),
                    project_id: project_id.clone(),
                    link: link.clone(),
                    watch,
                    ends,
                    departing,
                });
            }
        }
    }
    Ok(targets)
}

/// A change to one watch, with the wake it causes.
struct Outcome {
    target: Target,
    /// `None` ends the watch.
    next: Option<Watch>,
    ended_as: Option<Watch>,
    wake: Option<Wake>,
    includes_remarks: bool,
}

impl Outcome {
    fn silent(target: &Target, next: Option<Watch>) -> Self {
        Self {
            target: target.clone(),
            next,
            ended_as: None,
            wake: None,
            includes_remarks: false,
        }
    }
}

/// Applies one thread's outcomes and queues one wake for them all. A watch that stopped or
/// restarted during the read keeps what it has now.
fn record(dir: &Path, thread_id: &str, outcomes: &[Outcome]) -> Result<()> {
    let mut db = open(dir)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut thread = organize::read_thread(&tx, thread_id)?;
    let inactive = thread["settledOverride"] == "settled"
        || !thread["settledAt"].is_null()
        || matches!(
            thread["handoff"]["state"].as_str(),
            Some("departing" | "departed")
        )
        || thread["lineage"]["relationshipToParent"] == "subagent";
    let mut wakes = Vec::new();
    let mut stamps = Vec::new();
    let mut changed = false;
    for outcome in outcomes {
        let key = key_of(&outcome.target.link);
        let Some(link) = links_mut(&mut thread).find(|link| {
            visible(link)
                && key_of(link) == key
                && link["watch"]["startedAt"] == outcome.target.watch.started_at.as_str()
        }) else {
            continue;
        };
        if outcome.wake.is_some() && inactive {
            continue;
        }
        match &outcome.next {
            None => end_watch(link, outcome.ended_as.as_ref()),
            Some(next) => {
                // Only the agent sets `until`, so a read in flight keeps what the watch has now.
                let until = link["watch"]["until"].as_str().map(str::to_owned);
                link["watch"] = json!(Watch {
                    until,
                    ..next.clone()
                });
            }
        }
        changed = true;
        if let Some(wake) = &outcome.wake {
            let head = outcome
                .next
                .as_ref()
                .filter(|_| !outcome.includes_remarks)
                .and_then(|next| next.head_sha.clone());
            let mut stamp = json!({"host":key.host,"repository":key.repository,"number":key.number,
                "watchStartedAt":outcome.target.watch.started_at,"headSha":head});
            if outcome.next.is_none() {
                stamp["watchEnded"] = true.into();
            }
            stamps.push(stamp);
            wakes.push(wake.clone());
        }
    }
    if !changed {
        return Ok(());
    }
    let at = now_iso(Utc::now().timestamp_millis());
    organize::save_thread(&tx, thread_id, "thread.pull-request-synced", &thread, &at)?;
    if !wakes.is_empty() {
        let wake = watching::combine(&wakes);
        let mut source = json!({"kind":"monitor","pullRequest":stamps[0]});
        if stamps.len() > 1 {
            source["otherPullRequests"] = stamps[1..].to_vec().into();
        }
        let uuid = id();
        super::link_request::queue_wake(
            &tx,
            dir,
            thread_id,
            &format!("server:pr-watch:{thread_id}:{uuid}"),
            &format!("message:pr-watch:{uuid}"),
            &wake.text,
            &wake.notification(source),
        )?;
    }
    tx.commit()?;
    super::worker::notify();
    publish_projection(thread_id);
    Ok(())
}

struct LastRead {
    at: i64,
    fingerprint: String,
    in_flight: bool,
    remarks_complete: bool,
    watches: HashSet<String>,
}

#[derive(Default)]
struct State {
    last: HashMap<(String, Key), LastRead>,
    failures: HashMap<(String, Key), u32>,
}

fn watch_id(target: &Target) -> String {
    format!("{} {}", target.thread_id, target.watch.started_at)
}

fn fingerprint(targets: &[Target]) -> String {
    let mut seen: Vec<String> = targets
        .iter()
        .map(|target| {
            let snapshot = &target.link["snapshot"];
            [
                "state",
                "updatedAt",
                "checksState",
                "mergeability",
                "reviewDecision",
                "isDraft",
            ]
            .map(|field| snapshot[field].to_string())
            .join(" ")
        })
        .collect();
    seen.sort();
    seen.dedup();
    seen.join("\n")
}

/// Whether to read the detail, and whether to read the comments too.
fn plan(targets: &[Target], last: Option<&LastRead>, now: i64) -> (bool, bool) {
    let Some(last) = last else {
        return (true, true);
    };
    if targets
        .iter()
        .any(|target| !last.watches.contains(&watch_id(target)))
    {
        return (true, true);
    }
    // Nothing on the host changes when the no-checks deadline passes, so it alone prompts a read.
    let checks_due = targets.iter().any(|target| {
        target.watch.checks_pending.is_none()
            || target
                .watch
                .checks_awaited_since
                .as_deref()
                .and_then(|since| DateTime::parse_from_rfc3339(since).ok())
                .is_some_and(|since| now - since.timestamp_millis() >= NO_CHECKS_MS)
    });
    let read = last.in_flight
        || !last.remarks_complete
        || last.fingerprint != fingerprint(targets)
        || now - last.at >= QUIET_REREAD_MS;
    (read || checks_due, read)
}

/// Every comment, or `None` when some could not be listed.
fn remarks(host: &impl Host, reference: &Value, activity: &Value) -> Option<Vec<Value>> {
    if activity["commentsTruncated"] == true && activity["reviewThreadsTruncated"] != false {
        return None;
    }
    let mut remarks = activity["comments"].as_array().cloned().unwrap_or_default();
    for thread in activity["reviewThreads"].as_array().into_iter().flatten() {
        let mut cursor = thread["nextCommentsCursor"].as_str().map(str::to_owned);
        let mut cursors = HashSet::new();
        while let Some(at) = cursor {
            if !cursors.insert(at.clone()) {
                return None;
            }
            let mut payload = reference.clone();
            payload["threadId"] = thread["id"].clone();
            payload["cursor"] = at.into();
            let page = host.read("pullRequests.threadComments", &payload).ok()?;
            for comment in page["comments"].as_array().into_iter().flatten() {
                let mut comment = comment.clone();
                comment["path"] = thread["path"].clone();
                remarks.push(comment);
            }
            cursor = page["nextCursor"].as_str().map(str::to_owned);
        }
    }
    Some(remarks)
}

fn ended_wake(target: &Target, detail: &Value, by_agent: bool) -> Outcome {
    let mut outcome = Outcome::silent(target, None);
    if !by_agent {
        outcome.wake = Some(watching::end_message(
            target.link["number"].as_u64().unwrap_or_default(),
            target.link["url"].as_str().unwrap_or_default(),
            detail,
        ));
    }
    outcome
}

fn gave_up(target: &Target, error: &Value) -> Outcome {
    let number = target.link["number"].as_u64().unwrap_or_default();
    let url = target.link["url"].as_str().unwrap_or_default();
    let unusable = error["_tag"] == "PullRequestUnavailableError";
    let mut outcome = Outcome::silent(target, None);
    outcome.wake = Some(Wake {
        text: if unusable {
            let why = error["requirement"]
                .as_str()
                .unwrap_or("The host is not set up on the server.");
            format!(
                "T3 Code stopped watching pull request #{number} ({url}) because the T3 Code server cannot use the host: {why} Fix that on the server, then call watch_pull_request only if it is still open."
            )
        } else {
            format!(
                "T3 Code stopped watching pull request #{number} ({url}) because it failed to read it from the host {READ_FAILURE_LIMIT} times in a row. Check it yourself, and call watch_pull_request only if it is still open."
            )
        },
        outcome: "failed",
        summary: format!(
            "#{number}: stopped watching, {}",
            if unusable {
                "host not set up on the server"
            } else {
                "could not read it"
            }
        ),
    });
    outcome
}

/// Reads one pull request for every thread watching it through one project.
fn read_group(
    host: &impl Host,
    state: &mut State,
    group: (String, Key),
    targets: &[Target],
    agent_ended: &HashSet<String>,
    now: i64,
) -> Vec<Outcome> {
    let forced = targets
        .iter()
        .any(|target| agent_ended.contains(&target.thread_id));
    let (detail_due, activity_due) = plan(targets, state.last.get(&group), now);
    if !detail_due && !forced {
        return Vec::new();
    }
    let reference = reference(&group.0, &group.1);
    let detail = match host.read("pullRequests.detail", &reference) {
        Ok(detail) => detail,
        Err(error) => {
            state.last.remove(&group);
            eprintln!("Pull request watch read failed: {error}");
            // A merged pull request's watch holds its thread from settling, so it must not wait
            // out the host.
            let (merged, open): (Vec<&Target>, Vec<&Target>) = targets
                .iter()
                .partition(|target| target.link["snapshot"]["state"] == "merged");
            let mut outcomes: Vec<Outcome> = merged
                .into_iter()
                .map(|target| {
                    ended_wake(
                        target,
                        &target.link["snapshot"],
                        agent_ended.contains(&target.thread_id),
                    )
                })
                .collect();
            let detail = error["detail"]
                .as_str()
                .unwrap_or_default()
                .to_ascii_lowercase();
            if !open.is_empty() && !detail.contains("rate limit") {
                let failures = state.failures.entry(group.clone()).or_default();
                *failures += 1;
                if *failures >= READ_FAILURE_LIMIT {
                    state.failures.remove(&group);
                    outcomes.extend(open.into_iter().map(|target| gave_up(target, &error)));
                }
            }
            return outcomes;
        }
    };
    state.failures.remove(&group);
    if detail["state"] != "open" {
        state.last.remove(&group);
        return targets
            .iter()
            .map(|target| ended_wake(target, &detail, agent_ended.contains(&target.thread_id)))
            .collect();
    }
    // Never advance the remark watermark past comments an incomplete read could have missed.
    let read = if activity_due {
        host.read("pullRequests.activity", &reference)
            .ok()
            .and_then(|activity| remarks(host, &reference, &activity))
    } else {
        None
    };
    let complete = if activity_due {
        read.is_some()
    } else {
        state
            .last
            .get(&group)
            .is_some_and(|last| last.remarks_complete)
    };
    let at = match state.last.get(&group) {
        Some(last) if !activity_due => last.at,
        _ => now,
    };
    state.last.insert(
        group,
        LastRead {
            at,
            fingerprint: fingerprint(targets),
            in_flight: detail["mergeability"] == "unknown"
                || detail["checks"]
                    .as_array()
                    .is_some_and(|checks| checks.iter().any(|c| c["status"] == "pending")),
            remarks_complete: complete,
            watches: targets.iter().map(watch_id).collect(),
        },
    );
    targets
        .iter()
        .filter_map(|target| {
            let report = watching::evaluate(&target.watch, &detail, read.as_deref(), now);
            if report.changes.is_empty() {
                return (report.next != target.watch)
                    .then(|| Outcome::silent(target, Some(report.next)));
            }
            let wake = watching::message(
                target.link["number"].as_u64().unwrap_or_default(),
                target.link["url"].as_str().unwrap_or_default(),
                detail["baseBranch"].as_str().unwrap_or("its base branch"),
                &report,
            );
            let includes_remarks = report
                .changes
                .iter()
                .any(|change| matches!(change, watching::Change::Remarks(_)));
            // An ending watch keeps what this pass saw, so watching again starts from it.
            let exhausted = report.exhausted;
            Some(Outcome {
                target: target.clone(),
                next: (!exhausted).then(|| report.next.clone()),
                ended_as: exhausted.then_some(report.next),
                wake: Some(wake),
                includes_remarks,
            })
        })
        .collect()
}

fn sweep(dir: &Path, state: &mut State, host: &impl Host, now: i64) -> Result<()> {
    let agent_ended = AGENT_ENDED
        .lock()
        .map(|mut ended| std::mem::take(&mut *ended))
        .unwrap_or_default();
    let mut outcomes = Vec::new();
    let mut groups: HashMap<(String, Key), Vec<Target>> = HashMap::new();
    for target in targets(dir)? {
        if target.ends {
            outcomes.push(Outcome::silent(&target, None));
        // The watch must survive a failed handoff, but cannot wake the source during the move.
        } else if !target.departing {
            let key = forge_urls::normalize(
                target.link["host"].as_str().unwrap_or_default(),
                target.link["repository"].as_str().unwrap_or_default(),
                target.link["number"].as_u64().unwrap_or_default(),
                target.link["url"].as_str(),
            );
            // Grouped by project because checkout access differs.
            groups
                .entry((target.project_id.clone(), key))
                .or_default()
                .push(target);
        }
    }
    state.last.retain(|key, _| groups.contains_key(key));
    state.failures.retain(|key, _| groups.contains_key(key));
    for (group, targets) in groups {
        outcomes.extend(read_group(host, state, group, &targets, &agent_ended, now));
    }
    // One wake per thread for everything the pass found.
    let mut threads: HashMap<String, Vec<Outcome>> = HashMap::new();
    for outcome in outcomes {
        threads
            .entry(outcome.target.thread_id.clone())
            .or_default()
            .push(outcome);
    }
    for (thread_id, outcomes) in threads {
        if let Err(error) = record(dir, &thread_id, &outcomes) {
            // The next pass reads again.
            state.last.clear();
            eprintln!("Pull request watch update failed for {thread_id}: {error}");
        }
    }
    Ok(())
}

pub(super) async fn run(dir: PathBuf) {
    let mut state = State::default();
    let mut tick = tokio::time::interval(SWEEP);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            () = WAKE.notified() => {}
        }
        let dir = dir.clone();
        let swept = tokio::task::spawn_blocking(move || {
            let now = Utc::now().timestamp_millis();
            if let Err(error) = sweep(&dir, &mut state, &GitHub(&dir), now) {
                eprintln!("Pull request watch sweep failed: {error}");
            }
            state
        })
        .await;
        state = swept.unwrap_or_default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct Fake(RefCell<(&'static str, &'static str)>);

    impl Host for Fake {
        fn read(&self, tag: &str, _: &Value) -> std::result::Result<Value, Value> {
            let (state, check) = *self.0.borrow();
            Ok(match tag {
                "pullRequests.detail" => {
                    json!({"state":state,"headSha":"abc1234","baseBranch":"main",
                    "mergeability":"mergeable","viewer":"me",
                    "checks":[{"name":"ci","status":check,"url":null,"required":false}]})
                }
                _ => json!({"comments":[],"reviewThreads":[]}),
            })
        }
    }

    fn stored(dir: &Path, table: &str) -> Vec<Value> {
        let db = open(dir).unwrap();
        let mut statement = db
            .prepare(&format!("SELECT payload_json FROM {table} ORDER BY rowid"))
            .unwrap();
        statement
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(|raw| serde_json::from_str(&raw.unwrap()).unwrap())
            .collect()
    }

    #[test]
    fn a_watch_wakes_on_news_ends_on_merge_and_can_be_stopped() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        crate::migrations::startup::standalone(&dir.join("statev2.sqlite"), |_| Ok(())).unwrap();
        std::fs::write(dir.join("environment-id"), "env-here").unwrap();
        std::fs::write(
            dir.join("settings.json"),
            r#"{"providerInstances":{"codex":{"driver":"codex","enabled":true}}}"#,
        )
        .unwrap();
        let _workers = worker::prepare(dir, None).unwrap();
        let mut db = open(dir).unwrap();
        let at = "2026-01-01T00:00:00.000Z";
        let tx = db.transaction().unwrap();
        tx.execute("INSERT INTO projection_projects(project_id,title,workspace_root,scripts_json,created_at,updated_at,tracked_folders_json)
            VALUES('project','Project',?1,'[]',?2,?2,'[]')", params![dir.to_str(), at]).unwrap();
        projection::create_thread(
            &tx,
            "thread",
            "project",
            "Thread",
            &json!({"instanceId":"codex","model":"gpt-5"}),
            "codex",
            "full-access",
            "default",
            "web",
            None,
            None,
            None,
            None,
            at,
        )
        .unwrap();
        tx.commit().unwrap();
        let key = forge_urls::normalize("github.com", "o/watched", 1, None);
        let url = "https://github.com/o/watched/pull/1";
        let host = Fake(RefCell::new(("open", "pending")));
        let threads = || stored(dir, "orchestration_v2_projection_threads");
        let watch = || set_watching_from(dir, &host, "thread", &key, url, true, None).unwrap();

        let set = watch();
        assert!(set.watching && !set.was_watching);
        assert_eq!(set.checks_state, Some("pending"));
        let mut state = State::default();
        let now = Utc::now().timestamp_millis();
        sweep(dir, &mut state, &host, now).unwrap();
        assert!(stored(dir, "orchestration_v2_projection_messages").is_empty());

        *host.0.borrow_mut() = ("open", "failure");
        // Unchanged snapshot, but CI was in flight, so it reads again.
        sweep(dir, &mut state, &host, now + 1).unwrap();
        let messages = stored(dir, "orchestration_v2_projection_messages");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["notification"]["summary"], "#1: checks failed");

        let stopped = set_watching_from(dir, &host, "thread", &key, url, false, None).unwrap();
        assert!(!stopped.watching && stopped.was_watching);
        assert!(threads()[0]["pullRequests"][0]["watch"].is_null());
        assert!(watch().watching);

        *host.0.borrow_mut() = ("merged", "success");
        let mut state = State::default();
        sweep(dir, &mut state, &host, now + 2).unwrap();
        assert!(threads()[0]["pullRequests"][0]["watch"].is_null());
        let messages = stored(dir, "orchestration_v2_projection_messages");
        assert_eq!(messages.len(), 2);
        assert_eq!(
            messages[1]["notification"]["summary"],
            "#1: merged, stopped watching"
        );
        assert_eq!(watch().state, Some("merged"));
    }
}
