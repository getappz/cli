//! Node's `PullRequestSyncReactor`: keeps each linked pull request's snapshot and native stack
//! current. GitHub only.
use super::*;
use crate::forge_urls::{self, Forge, Key};
use crate::serve::{pull_request_snapshots, pull_request_stack};
use chrono::{DateTime, SecondsFormat, Utc};
use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

const SWEEP: Duration = Duration::from_secs(60);
const SLOW_MS: i64 = 15 * 60_000;
const QUIET_AFTER_MS: i64 = 30 * 60_000;
const QUIET_MS: i64 = 5 * 60_000;
const CLOSED_FINAL_AFTER_MS: i64 = 24 * 60 * 60_000;
const FAILED_BACKOFF_MS: i64 = 60_000;
const RATE_LIMIT_PAUSE_MS: i64 = 5 * 60_000;
const REPORTED_DEDUPE_MS: i64 = 5 * 60_000;
const SEEN_CAPACITY: usize = 1024;
const BATCH: usize = 50;
const DISMISSED: &str = "stack-dismissed";

/// Pull requests asked for since the last sweep.
static REQUESTED: LazyLock<Mutex<HashSet<Key>>> = LazyLock::new(Default::default);
static WAKE: tokio::sync::Notify = tokio::sync::Notify::const_new();
type Seen = LazyLock<Mutex<HashMap<Key, (Value, i64)>>>;
static REPORTED: Seen = LazyLock::new(Default::default);
static OBSERVED: Seen = LazyLock::new(Default::default);

/// Reads the pull request again at once.
pub(crate) fn request(key: Key) {
    if let Ok(mut requested) = REQUESTED.lock() {
        requested.insert(key);
    }
    WAKE.notify_one();
}

/// Every unmerged link of a thread, as Node does when the thread settles.
pub(super) fn request_unmerged(thread: &Value) {
    for link in thread["pullRequests"].as_array().into_iter().flatten() {
        if link["source"] != DISMISSED
            && matches!(link["snapshot"]["state"].as_str(), Some("open" | "closed"))
        {
            request(key_of(link));
        }
    }
}

/// Whether `value` is news for `key`. A repeat within `ttl` is not.
fn news(seen: &Seen, key: &Key, value: Value, now: i64, ttl: i64) -> Option<bool> {
    let mut seen = seen.lock().ok()?;
    let previous = seen.get(key);
    if previous.is_some_and(|(held, at)| *held == value && now - at < ttl) {
        return None;
    }
    let changed = previous.is_some_and(|(held, _)| *held != value);
    if seen.len() >= SEEN_CAPACITY {
        seen.clear();
    }
    seen.insert(key.clone(), (value, now));
    Some(changed)
}

/// `pullRequests.reportState`: a client saw this state elsewhere.
pub(crate) fn report(key: Key, state: &Value, is_draft: &Value) {
    let value = json!([state, is_draft]);
    if news(
        &REPORTED,
        &key,
        value,
        Utc::now().timestamp_millis(),
        REPORTED_DEDUPE_MS,
    )
    .is_some()
    {
        request(key);
    }
}

/// A detail read: links follow when the state or draft flag it shows has changed.
pub(crate) fn observed(key: Key, state: &Value, is_draft: &Value) {
    let value = json!([state, is_draft]);
    if news(
        &OBSERVED,
        &key,
        value,
        Utc::now().timestamp_millis(),
        i64::MAX,
    ) == Some(true)
    {
        request(key);
    }
}

fn key_of(link: &Value) -> Key {
    forge_urls::normalize(
        link["host"].as_str().unwrap_or_default(),
        link["repository"].as_str().unwrap_or_default(),
        link["number"].as_u64().unwrap_or_default(),
        link["url"].as_str(),
    )
}

struct Entry {
    thread_id: String,
    project_id: String,
    settled: bool,
    /// Every link, dismissed ones too: a dismissed stack layer is never added back.
    linked: Vec<Key>,
    link: Value,
}

#[derive(Default)]
struct State {
    last_synced: HashMap<Key, i64>,
    /// Retry time and current backoff.
    failed: HashMap<Key, (i64, i64)>,
    /// The host answered not-found, or this server cannot read it; read on the slow cadence.
    missing: HashSet<Key>,
    requested: HashSet<Key>,
    retry_stacks: HashSet<Key>,
    paused: HashMap<String, i64>,
}

fn millis(value: &Value) -> Option<i64> {
    DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|at| at.timestamp_millis())
}

fn is_due(state: &State, key: &Key, entries: &[Entry], now: i64) -> bool {
    if state.failed.get(key).is_some_and(|(retry, _)| *retry > now) {
        return false;
    }
    if state.requested.contains(key) {
        return true;
    }
    let active: Vec<&Value> = entries
        .iter()
        .filter(|entry| !entry.settled)
        .map(|entry| &entry.link["snapshot"])
        .collect();
    if active.is_empty() {
        return false;
    }
    let since = state.last_synced.get(key).map_or(i64::MAX, |at| now - at);
    if state.missing.contains(key) {
        return since >= SLOW_MS;
    }
    if state.retry_stacks.contains(key) || active.iter().any(|snapshot| snapshot.is_null()) {
        return true;
    }
    // Merged snapshots without mergedAt cannot settle threads; they are reread slowly.
    let is_final = |snapshot: &&Value| match snapshot["state"].as_str() {
        Some("merged") => !snapshot["mergedAt"].is_null(),
        Some("closed") => {
            millis(&snapshot["closedAt"]).is_some_and(|at| now - at >= CLOSED_FINAL_AFTER_MS)
        }
        _ => false,
    };
    if active.iter().all(is_final) {
        return false;
    }
    let mut open = active.iter().filter(|s| s["state"] == "open").peekable();
    if open.peek().is_some() {
        let quiet = open.all(|snapshot| {
            millis(&snapshot["updatedAt"]).is_some_and(|at| now - at >= QUIET_AFTER_MS)
        });
        return !quiet || since >= QUIET_MS;
    }
    since >= SLOW_MS
}

fn groups(dir: &Path) -> Result<HashMap<Key, Vec<Entry>>> {
    let db = open(dir)?;
    let mut statement = db.prepare(
        "SELECT thread.thread_id,thread.project_id,thread.payload_json
         FROM orchestration_v2_projection_threads AS thread
         JOIN projection_projects AS project ON project.project_id=thread.project_id
         WHERE thread.deleted_at IS NULL AND thread.archived_at IS NULL AND project.deleted_at IS NULL
           AND (CASE WHEN json_valid(thread.payload_json)
                THEN json_type(thread.payload_json,'$.pullRequests[0]') END) IS NOT NULL",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    let mut groups: HashMap<Key, Vec<Entry>> = HashMap::new();
    for row in rows {
        let (thread_id, project_id, payload) = row?;
        let thread: Value = serde_json::from_str(&payload)?;
        let links = thread["pullRequests"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let settled = thread["settledOverride"] == "settled" || !thread["settledAt"].is_null();
        let linked: Vec<Key> = links.iter().map(key_of).collect();
        for link in links.into_iter().filter(|link| link["source"] != DISMISSED) {
            groups.entry(key_of(&link)).or_default().push(Entry {
                thread_id: thread_id.clone(),
                project_id: project_id.clone(),
                settled,
                linked: linked.clone(),
                link,
            });
        }
    }
    Ok(groups)
}

/// The host reads, so tests can answer them.
trait Host {
    fn summaries(&self, host: &str, keys: &[Key])
    -> std::result::Result<Vec<Option<Value>>, Value>;
    fn stack(&self, project_id: &str, key: &Key) -> std::result::Result<Value, Value>;
}

struct GitHub<'a>(&'a Path);

impl Host for GitHub<'_> {
    fn summaries(
        &self,
        host: &str,
        keys: &[Key],
    ) -> std::result::Result<Vec<Option<Value>>, Value> {
        pull_request_snapshots::read(self.0, host, keys)
    }
    fn stack(&self, project_id: &str, key: &Key) -> std::result::Result<Value, Value> {
        pull_request_stack(
            self.0,
            &json!({"projectId":project_id,"host":key.host,"repository":key.repository,"number":key.number}),
        )
    }
}

/// The saved snapshot with `syncedAt` dropped and avatar tokens ignored.
fn comparable(snapshot: &Value) -> Value {
    let mut out = snapshot.clone();
    if let Some(fields) = out.as_object_mut() {
        fields.remove("syncedAt");
        fields.remove("url");
        fields.retain(|_, value| !value.is_null());
    }
    // Rotating ghe.com avatar tokens must not make identical snapshots differ.
    if let Some(avatar) = out["author"]["avatarUrl"].as_str()
        && let Ok(url) = url::Url::parse(avatar)
        && url
            .host_str()
            .is_some_and(|host| host == "ghe.com" || host.ends_with(".ghe.com"))
    {
        out["author"]["avatarUrl"] = url.path().into();
    }
    out
}

/// GitHub briefly answers unknown after a base push, so a known answer is kept.
fn with_known_mergeability(previous: &Value, mut fields: Value) -> Value {
    if fields["state"] == "open"
        && fields["mergeability"] == "unknown"
        && previous["state"] == "open"
        && previous["updatedAt"] == fields["updatedAt"]
        && matches!(
            previous["mergeability"].as_str(),
            Some("mergeable" | "conflicting")
        )
    {
        fields["mergeability"] = previous["mergeability"].clone();
    }
    fields
}

/// `thread.pull-request-link.sync`. It does not move the thread's `updatedAt`.
fn save(
    dir: &Path,
    thread_id: &str,
    key: &Key,
    url: Option<&str>,
    snapshot: &Value,
    stack: &Value,
    at: &str,
) -> Result<()> {
    let mut db = open(dir)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut thread = organize::read_thread(&tx, thread_id)?;
    let Some(link) = thread["pullRequests"]
        .as_array_mut()
        .and_then(|links| links.iter_mut().find(|link| key_of(link) == *key))
    else {
        return Ok(());
    };
    if let Some(url) = url {
        link["url"] = url.into();
    }
    link["snapshot"] = snapshot.clone();
    link["stack"] = stack.clone();
    organize::save_thread(&tx, thread_id, "thread.pull-request-synced", &thread, at)?;
    tx.commit()?;
    super::worker::notify();
    publish_projection(thread_id);
    Ok(())
}

/// Links the other layers of a stack to an unsettled thread.
fn link_layers(
    dir: &Path,
    entry: &Entry,
    key: &Key,
    url: &str,
    stack: &Value,
    done: &mut HashSet<(String, Key)>,
) {
    let Some(parsed) = forge_urls::parse_change_request_url(url) else {
        return;
    };
    for number in stack["layers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| l["number"].as_u64())
    {
        let layer = Key {
            number,
            ..key.clone()
        };
        if entry.linked.contains(&layer) || !done.insert((entry.thread_id.clone(), layer.clone())) {
            continue;
        }
        let Some(layer_url) = forge_urls::change_request_url(
            Forge::GitHub,
            &layer.host,
            &parsed.repository,
            number,
            None,
        ) else {
            continue;
        };
        let linked = pull_request_links::dispatch(
            dir,
            &json!({"type":"thread.pull-request.link",
                "commandId":format!("server:pr-stack-link:{}:{}", entry.thread_id, id()),
                "threadId":entry.thread_id,"host":layer.host,"repository":layer.repository,
                "number":number,"url":layer_url,"source":"stack"}),
            || true,
        );
        if let Err(error) = linked {
            eprintln!("Pull request stack link skipped: {error}");
        }
    }
}

fn layer_numbers(stack: &Value) -> Vec<Option<u64>> {
    stack["layers"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|layer| layer["number"].as_u64())
        .collect()
}

/// New upper layers leave older members' fields unchanged, so members holding another layer list
/// for the same stack are flagged for a stack read. `read` holds this sweep's answers, which
/// replace what was saved.
fn flag_stale_siblings(
    state: &mut State,
    groups: &HashMap<Key, Vec<Entry>>,
    read: &HashMap<Key, Value>,
    key: &Key,
    fetched: &Value,
) {
    for (sibling, entries) in groups {
        if sibling == key || sibling.host != key.host || sibling.repository != key.repository {
            continue;
        }
        let stale = entries.iter().any(|entry| {
            let stack = read.get(sibling).unwrap_or(&entry.link["stack"]);
            stack["id"] == fetched["id"] && layer_numbers(stack) != layer_numbers(fetched)
        });
        if stale {
            state.retry_stacks.insert(sibling.clone());
        }
    }
}

/// `scope_all` is the minute sweep; otherwise only requested pull requests are read.
fn sweep(dir: &Path, state: &mut State, host: &impl Host, scope_all: bool, now: i64) -> Result<()> {
    let pending: HashSet<Key> = REQUESTED
        .lock()
        .map(|mut requested| std::mem::take(&mut *requested))
        .unwrap_or_default();
    let groups = groups(dir)?;
    for key in pending.into_iter().filter(|key| groups.contains_key(key)) {
        // A new request reads at once; a failure after it backs off further, not from the start.
        if let Some((retry, _)) = state.failed.get_mut(&key) {
            *retry = now;
        }
        state.requested.insert(key);
    }
    state.last_synced.retain(|key, _| groups.contains_key(key));
    state.failed.retain(|key, _| groups.contains_key(key));
    state.missing.retain(|key| groups.contains_key(key));
    state.requested.retain(|key| groups.contains_key(key));
    state.retry_stacks.retain(|key| groups.contains_key(key));

    let mut by_host: HashMap<&str, Vec<&Key>> = HashMap::new();
    for (key, entries) in &groups {
        if forge_urls::forge_for_host(&key.host, None) != Some(Forge::GitHub)
            || !(scope_all || state.requested.contains(key))
            || state
                .paused
                .get(&key.host)
                .is_some_and(|until| *until > now)
            || !is_due(state, key, entries, now)
        {
            continue;
        }
        by_host.entry(&key.host).or_default().push(key);
    }

    let at = DateTime::<Utc>::from_timestamp_millis(now)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Millis, true);
    let mut linked = HashSet::new();
    let mut stacks_read = HashMap::new();
    for (name, keys) in by_host {
        for batch in keys.chunks(BATCH) {
            let owned: Vec<Key> = batch.iter().map(|key| (*key).clone()).collect();
            let answers = match host.summaries(name, &owned) {
                Ok(answers) => answers,
                Err(error) => {
                    let detail = error["detail"].as_str().unwrap_or_default().to_owned();
                    eprintln!("Pull request sync skipped for {name}: {error}");
                    if detail.to_ascii_lowercase().contains("rate limit") {
                        state
                            .paused
                            .insert(name.to_owned(), now + RATE_LIMIT_PAUSE_MS);
                        break;
                    }
                    for key in owned {
                        if error["_tag"] == "PullRequestUnavailableError" {
                            state.requested.remove(&key);
                            state.last_synced.insert(key.clone(), now);
                            state.missing.insert(key);
                        } else {
                            let backoff = state
                                .failed
                                .get(&key)
                                .map_or(FAILED_BACKOFF_MS, |(_, held)| (held * 2).min(SLOW_MS));
                            state.failed.insert(key, (now + backoff, backoff));
                        }
                    }
                    continue;
                }
            };
            for (key, answer) in owned.iter().zip(answers) {
                let Some(fields) = answer else {
                    state.missing.insert(key.clone());
                    state.last_synced.insert(key.clone(), now);
                    state.requested.remove(key);
                    continue;
                };
                state.missing.remove(key);
                let entries = &groups[key];
                let needs_stack = state.requested.contains(key)
                    || state.retry_stacks.contains(key)
                    || entries.iter().any(|entry| {
                        let previous = &entry.link["snapshot"];
                        previous.is_null()
                            || comparable(previous)
                                != comparable(&with_known_mergeability(previous, fields.clone()))
                    });
                let mut fetched = None;
                if needs_stack {
                    match host.stack(&entries[0].project_id, key) {
                        Ok(mut stack) => {
                            if !stack.is_null() {
                                stack["kind"] = "native".into();
                            }
                            state.retry_stacks.remove(key);
                            stacks_read.insert(key.clone(), stack.clone());
                            if !stack.is_null() {
                                flag_stale_siblings(state, &groups, &stacks_read, key, &stack);
                            }
                            fetched = Some(stack);
                        }
                        Err(error) => {
                            eprintln!("Pull request stack lookup failed: {error}");
                            state.retry_stacks.insert(key.clone());
                            continue;
                        }
                    }
                }
                state.last_synced.insert(key.clone(), now);
                state.failed.remove(key);
                state.requested.remove(key);
                for entry in entries {
                    let previous = &entry.link["snapshot"];
                    let mut snapshot = with_known_mergeability(previous, fields.clone());
                    let stack = fetched.as_ref().unwrap_or(&entry.link["stack"]);
                    // The host's address, when it differs from the one the link was given.
                    let url = snapshot
                        .as_object_mut()
                        .and_then(|fields| fields.remove("url"))
                        .and_then(|url| url.as_str().map(str::to_owned))
                        .filter(|url| {
                            entry.link["url"] != url.as_str()
                                && forge_urls::parse_change_request_url(url)
                                    .is_some_and(|parsed| parsed.number == key.number)
                        });
                    let changed = url.is_some()
                        || previous.is_null()
                        || comparable(previous) != comparable(&snapshot)
                        || *stack != entry.link["stack"];
                    if !entry.settled {
                        let address = url
                            .as_deref()
                            .or(entry.link["url"].as_str())
                            .unwrap_or_default();
                        link_layers(dir, entry, key, address, stack, &mut linked);
                    }
                    if !changed {
                        continue;
                    }
                    snapshot["syncedAt"] = at.clone().into();
                    if let Err(error) = save(
                        dir,
                        &entry.thread_id,
                        key,
                        url.as_deref(),
                        &snapshot,
                        stack,
                        &at,
                    ) {
                        eprintln!(
                            "Pull request sync skipped for thread {}: {error}",
                            entry.thread_id
                        );
                        state.retry_stacks.insert(key.clone());
                    }
                }
            }
        }
    }
    Ok(())
}

/// Threads that ran a close command, with the commands already read for.
type CloseCommands = HashMap<String, HashSet<String>>;

/// Reads a thread's unmerged links fresh, as Node's `refreshUnmergedLinks` does.
fn refresh_unmerged(db: &Connection, thread_id: &str) -> Result<()> {
    let payload: Option<String> = db
        .query_row(
            "SELECT payload_json FROM orchestration_v2_projection_threads
             WHERE thread_id=?1 AND deleted_at IS NULL AND archived_at IS NULL",
            [thread_id],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(payload) = payload {
        request_unmerged(&serde_json::from_str(&payload)?);
    }
    Ok(())
}

/// A shell command that opened a pull request links it, and one that merged or closed one rereads
/// the thread's links: once when it ends and again when the run ends, since `merge --auto` returns
/// before it merges.
fn react(dir: &Path, after: &mut i64, closed: &mut CloseCommands) -> Result<()> {
    let db = open(dir)?;
    let mut statement = db.prepare_cached(
        "SELECT sequence,stream_id,event_type,payload_json FROM orchestration_events
         WHERE sequence>?1 AND +aggregate_kind='thread'
           AND +event_type IN ('turn-item.updated','run.updated') ORDER BY sequence",
    )?;
    let events = statement
        .query_map([*after], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for (sequence, thread_id, kind, payload) in events {
        *after = sequence;
        let payload: Value = serde_json::from_str(&payload)?;
        let status = payload["status"].as_str().unwrap_or_default();
        if kind == "run.updated" {
            if matches!(
                status,
                "completed" | "failed" | "cancelled" | "interrupted" | "rolled_back"
            ) && closed.remove(&thread_id).is_some()
            {
                refresh_unmerged(&db, &thread_id)?;
            }
            continue;
        }
        if payload["type"] != "command_execution"
            || matches!(status, "pending" | "running" | "waiting")
        {
            continue;
        }
        let item = payload["id"].as_str().unwrap_or_default();
        let input = payload["input"].as_str().unwrap_or_default();
        let output = payload["output"].as_str().unwrap_or_default();
        for (key, url) in pull_request_commands::created(input, output) {
            // Stable per command, so a repeated settlement cannot relink one the user unlinked.
            let command_id = format!(
                "server:pr-created-link:{thread_id}:{item}:{}/{}#{}",
                key.host, key.repository, key.number
            );
            let linked = pull_request_links::dispatch(
                dir,
                &json!({"type":"thread.pull-request.link","commandId":command_id,
                    "threadId":thread_id,"host":key.host,"repository":key.repository,
                    "number":key.number,"url":url,"source":"created"}),
                || true,
            );
            if let Err(error) = linked {
                eprintln!("Linking a pull request a command created failed: {error}");
            }
        }
        if status == "completed" && pull_request_commands::closes(input) {
            super::pull_request_watch_reactor::agent_ran_close(&thread_id);
        }
        if pull_request_commands::closes(input)
            && closed
                .entry(thread_id.clone())
                .or_default()
                .insert(item.to_owned())
        {
            refresh_unmerged(&db, &thread_id)?;
        }
    }
    Ok(())
}

/// Follows thread events from this start on.
async fn reactions(dir: PathBuf) {
    let mut commits = projection_commits();
    let latest = |dir: &Path| -> Result<i64> {
        Ok(open(dir)?.query_row(
            "SELECT coalesce(max(sequence),0) FROM orchestration_events",
            [],
            |row| row.get(0),
        )?)
    };
    let mut after = latest(&dir).unwrap_or(i64::MAX);
    let mut closed = CloseCommands::default();
    loop {
        if matches!(
            commits.recv().await,
            Err(tokio::sync::broadcast::error::RecvError::Closed)
        ) {
            return;
        }
        // One read covers every commit so far.
        while commits.try_recv().is_ok() {}
        let dir = dir.clone();
        let done = tokio::task::spawn_blocking(move || {
            if let Err(error) = react(&dir, &mut after, &mut closed) {
                eprintln!("Pull request reaction failed: {error}");
            }
            (after, closed)
        })
        .await;
        let Ok(held) = done else { return };
        (after, closed) = held;
    }
}

pub(crate) async fn run(dir: PathBuf) {
    tokio::join!(
        sweeps(dir.clone()),
        reactions(dir.clone()),
        super::pull_request_watch_reactor::run(dir)
    );
}

async fn sweeps(dir: PathBuf) {
    let mut state = State::default();
    let mut tick = tokio::time::interval(SWEEP);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let scope_all = tokio::select! {
            _ = tick.tick() => true,
            () = WAKE.notified() => false,
        };
        let dir = dir.clone();
        let swept = tokio::task::spawn_blocking(move || {
            let now = Utc::now().timestamp_millis();
            if let Err(error) = sweep(&dir, &mut state, &GitHub(&dir), scope_all, now) {
                eprintln!("Pull request sync sweep failed: {error}");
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

    struct Fake {
        summaries: RefCell<Vec<usize>>,
        state: &'static str,
    }

    impl Host for Fake {
        fn summaries(
            &self,
            _: &str,
            keys: &[Key],
        ) -> std::result::Result<Vec<Option<Value>>, Value> {
            self.summaries.borrow_mut().push(keys.len());
            Ok(keys
                .iter()
                .map(|key| {
                    Some(
                        json!({"url":format!("https://github.com/o/r/pull/{}", key.number),
                        "state":self.state,"title":"T","updatedAt":"2020-01-01T00:00:00Z",
                        "mergedAt":null,"mergeability":"mergeable"}),
                    )
                })
                .collect())
        }
        fn stack(&self, _: &str, _: &Key) -> std::result::Result<Value, Value> {
            Ok(json!({"id":"9","number":9,"layers":[{"number":1},{"number":2}]}))
        }
    }

    fn links(dir: &Path) -> Vec<Value> {
        let raw: String = open(dir)
            .unwrap()
            .query_row(
                "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id='thread'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        serde_json::from_str::<Value>(&raw).unwrap()["pullRequests"]
            .as_array()
            .unwrap()
            .clone()
    }

    #[test]
    fn a_grown_stack_flags_the_members_that_hold_the_old_layers() {
        let key = |number| Key {
            host: "github.com".into(),
            repository: "o/r".into(),
            number,
        };
        let stack = |layers: &[u64]| json!({"id":"9","layers":layers.iter().map(|n| json!({"number":n})).collect::<Vec<_>>()});
        let entry = |stack: Value| {
            vec![Entry {
                thread_id: "thread".into(),
                project_id: "project".into(),
                settled: false,
                linked: Vec::new(),
                link: json!({ "stack": stack }),
            }]
        };
        let groups = HashMap::from([
            (key(1), entry(stack(&[1]))),
            (key(2), entry(stack(&[1, 2]))),
            (key(3), entry(Value::Null)),
        ]);
        let mut state = State::default();
        flag_stale_siblings(
            &mut state,
            &groups,
            &HashMap::new(),
            &key(2),
            &stack(&[1, 2]),
        );
        assert_eq!(state.retry_stacks, HashSet::from([key(1)]));
    }

    #[test]
    fn syncs_snapshots_links_stack_layers_and_keeps_to_the_cadence() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        crate::migrations::startup::standalone(&dir.join("statev2.sqlite"), |_| Ok(())).unwrap();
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
        pull_request_links::dispatch(
            dir,
            &json!({"type":"thread.pull-request.link","commandId":"c1",
            "threadId":"thread","host":"github.com","repository":"o/r","number":1,
            "url":"https://github.com/o/r/pull/1","source":"manual"}),
            || true,
        )
        .unwrap();

        let host = Fake {
            summaries: RefCell::default(),
            state: "open",
        };
        let mut state = State::default();
        let now = millis(&json!("2026-01-01T00:00:00Z")).unwrap();
        sweep(dir, &mut state, &host, true, now).unwrap();
        let synced = links(dir);
        assert_eq!(synced[0]["snapshot"]["state"], "open");
        assert_eq!(
            synced[0]["snapshot"]["syncedAt"],
            "2026-01-01T00:00:00.000Z"
        );
        assert_eq!(synced[0]["stack"]["kind"], "native");
        assert_eq!(
            (synced[1]["number"].as_u64(), synced[1]["source"].as_str()),
            (Some(2), Some("stack"))
        );

        // The new layer has no snapshot yet; then both are quiet and wait five minutes.
        sweep(dir, &mut state, &host, true, now + 60_000).unwrap();
        sweep(dir, &mut state, &host, true, now + 120_000).unwrap();
        assert_eq!(*host.summaries.borrow(), [1, 1]);
        sweep(dir, &mut state, &host, true, now + 60_000 + QUIET_MS).unwrap();
        assert_eq!(*host.summaries.borrow(), [1, 1, 2]);

        // A command that opened a pull request links it, once.
        let mut db = open(dir).unwrap();
        let tx = db.transaction().unwrap();
        let item = json!({"id":"item","type":"command_execution","status":"completed",
            "input":"gh pr create --fill","output":"https://github.com/o/r/pull/3\n"});
        projection::event(&tx, "thread", None, "turn-item.updated", &item, at).unwrap();
        tx.commit().unwrap();
        let mut closed = CloseCommands::default();
        react(dir, &mut 0, &mut closed).unwrap();
        assert_eq!(links(dir)[2]["source"], "created");
        pull_request_links::dispatch(
            dir,
            &json!({"type":"thread.pull-request.unlink","commandId":"c2",
            "threadId":"thread","host":"github.com","repository":"o/r","number":3}),
            || true,
        )
        .unwrap();
        react(dir, &mut 0, &mut closed).unwrap();
        assert_eq!(links(dir).len(), 2);
    }
}
