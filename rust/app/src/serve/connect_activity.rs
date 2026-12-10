use super::{Path, Value, json, shell};
use crate::connect_cli::relay::ActivityLink;
use chrono::DateTime;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct Publisher {
    link: Option<ActivityLink>,
    feed: shell::Feed,
    published: HashMap<String, Value>,
    waiting: HashMap<String, Hold>,
}

/// A deferred tombstone or completion, as Node's publishConfirmDeadlines and heldCompletions.
struct Hold {
    deadline: Instant,
    /// The hold covered a completion, so a thread that settles during it still alerts.
    completion: bool,
}

const CONFIRM_WINDOW: Duration = Duration::from_secs(5);

fn epoch(value: &Value) -> Option<i64> {
    Some(
        DateTime::parse_from_rfc3339(value.as_str()?)
            .ok()?
            .timestamp_millis(),
    )
}

fn child_requests(threads: &[Value]) -> HashMap<&str, &Value> {
    let by_id: HashMap<_, _> = threads
        .iter()
        .filter_map(|thread| Some((thread["id"].as_str()?, thread)))
        .collect();
    let mut requests: HashMap<&str, &Value> = HashMap::new();
    for child in threads {
        let request = &child["pendingRuntimeRequest"];
        let Some(kind) = request["kind"].as_str() else {
            continue;
        };
        if child["lineage"]["relationshipToParent"] != "subagent"
            || child["creationSource"] == "provider"
            || child["activityRunStatus"].is_null()
            || request["id"].as_str().is_none()
            || kind == "auth_refresh"
            || (kind == "user_input" && request["userOnly"] != true)
        {
            continue;
        }
        let mut entry = child;
        let mut seen = HashSet::new();
        loop {
            let lineage = &entry["lineage"];
            if lineage["relationshipToParent"] != "subagent" && lineage["sideChat"] != true {
                if let Some(id) = entry["id"].as_str()
                    && requests.get(id).is_none_or(|previous| {
                        epoch(&child["updatedAt"]) > epoch(&previous["updatedAt"])
                    })
                {
                    requests.insert(id, child);
                }
                break;
            }
            let Some(parent) = lineage["parentThreadId"]
                .as_str()
                .filter(|id| seen.insert(*id))
            else {
                break;
            };
            let Some(parent) = by_id.get(parent) else {
                break;
            };
            entry = parent;
        }
    }
    requests
}

fn state(
    environment: &str,
    project: &Value,
    thread: &Value,
    child: Option<&Value>,
) -> Option<Value> {
    if thread["lineage"]["relationshipToParent"] == "subagent"
        || thread["lineage"]["sideChat"] == true
        || thread["lineage"]["workflowStep"] == true
    {
        return None;
    }
    let run = thread["activityRunStatus"]
        .as_str()
        .or_else(|| thread["status"].as_str());
    let pending = thread["pendingRuntimeRequest"]["kind"]
        .as_str()
        .filter(|kind| *kind != "auth_refresh")
        .or_else(|| child.and_then(|child| child["pendingRuntimeRequest"]["kind"].as_str()));
    let tasks = thread["pendingBackgroundTasks"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    // Node's backgroundWorkHoldsCompletion: commands and monitors hold only when awaited.
    let background_holds = tasks.iter().any(|task| {
        task["awaited"] == true
            || matches!(task["kind"].as_str(), Some("subagent" | "background_task"))
    });
    // Node's monitorHoldsWakeCompletion: a monitor's progress wake run waits for the monitor.
    let monitor_holds = thread["latestRunBackgroundWake"] == true
        && tasks.iter().any(|task| {
            task["kind"] == "monitor"
                && !task["taskId"]
                    .as_str()
                    .is_some_and(|id| id.starts_with("pull-request-watch:"))
        });
    let (phase, headline, detail) = match (pending, run) {
        (Some("user_input"), _) => ("waiting_for_input", "Waiting for input", None),
        (Some(_), _) => ("waiting_for_approval", "Approval needed", None),
        (_, Some("preparing" | "starting")) => ("starting", "Starting agent", None),
        (_, Some("running" | "waiting")) => ("running", "Agent is working", None),
        (_, Some("completed")) if background_holds || monitor_holds => {
            ("running", "Agent is working", None)
        }
        (_, Some("completed")) => (
            "completed",
            "Agent finished",
            Some("Review the completed task."),
        ),
        (_, Some("failed")) => ("failed", "Agent failed", Some("The agent run failed.")),
        _ => return None,
    };
    if phase == "completed" && thread["latestRunStopRequested"] == true {
        return None;
    }
    if matches!(phase, "completed" | "failed") && !thread["delegatedFrom"].is_null() {
        return None;
    }
    // Resolved after the phase so live or waiting work stays visible after settlement.
    if thread["settledOverride"] == "settled"
        && (matches!(phase, "completed" | "failed")
            || (phase == "running" && run == Some("completed")))
        && !background_holds
    {
        return None;
    }
    if phase == "completed" {
        if let (Some(completed), Some(until)) = (
            epoch(&thread["latestRunCompletedAt"]),
            epoch(&thread["snoozedUntil"]),
        ) && completed < until
            && epoch(&thread["snoozedAt"]).is_none_or(|start| start <= completed)
        {
            return None;
        }
    }
    let id = thread["id"].as_str()?;
    let project_title = project["title"].as_str()?.trim();
    let thread_title = thread["title"].as_str()?.trim();
    let model = thread["modelSelection"]["model"].as_str()?.trim();
    if [id, project_title, thread_title, model]
        .iter()
        .any(|part| part.is_empty())
    {
        return None;
    }
    let segment =
        |value: &str| url::form_urlencoded::byte_serialize(value.as_bytes()).collect::<String>();
    let updated = child.map_or(&thread["updatedAt"], |child| {
        if epoch(&child["updatedAt"]) > epoch(&thread["updatedAt"]) {
            &child["updatedAt"]
        } else {
            &thread["updatedAt"]
        }
    });
    let mut state = json!({
        "environmentId": environment, "threadId": id, "projectTitle": project_title,
        "threadTitle": thread_title, "phase": phase, "headline": headline, "modelTitle": model,
        "updatedAt": updated.as_str()?,
        "deepLink": format!("/threads/{}/{}", segment(environment), segment(id)),
    });
    if let Some(detail) = detail {
        state["detail"] = detail.into();
    }
    Some(state)
}

fn identity(value: &Value) -> Value {
    let mut value = value.clone();
    if let Some(fields) = value.as_object_mut() {
        fields.remove("updatedAt");
    }
    value
}

impl Publisher {
    fn update(
        &mut self,
        dir: &Path,
        environment: &str,
        started: i64,
        cancel: &CancellationToken,
    ) -> Duration {
        let link = ActivityLink::load(dir).ok().flatten();
        if self.link != link {
            self.published.clear();
            self.waiting.clear();
            self.link = link;
        }
        if self.link.is_none() {
            return Duration::from_secs(5);
        }
        let Ok(snapshot) = self.feed.read_with_activity(dir, true) else {
            return Duration::from_secs(5);
        };
        let link = self.link.take();
        let outcome = link.as_ref().and_then(|link| {
            self.reconcile(
                environment,
                started,
                &snapshot,
                Instant::now(),
                cancel,
                &mut |id, state| matches!(link.publish(dir, environment, id, state), Ok(true)),
            )
        });
        self.link = link;
        match outcome {
            Some(true) => Duration::from_secs(1),
            _ => Duration::from_secs(5),
        }
    }

    /// Publishes the snapshot's changes; `None` when the snapshot is unreadable, else whether
    /// every due publish landed.
    fn reconcile(
        &mut self,
        environment: &str,
        started: i64,
        snapshot: &Value,
        now: Instant,
        cancel: &CancellationToken,
        publish: &mut dyn FnMut(&str, &Value) -> bool,
    ) -> Option<bool> {
        let (Some(projects), Some(threads)) = (
            snapshot["projects"].as_array(),
            snapshot["threads"].as_array(),
        ) else {
            return None;
        };
        let projects: HashMap<_, _> = projects
            .iter()
            .filter_map(|project| Some((project["id"].as_str()?, project)))
            .collect();
        let requests = child_requests(threads);
        let by_id: HashMap<_, _> = threads
            .iter()
            .filter_map(|thread| Some((thread["id"].as_str()?, thread)))
            .collect();
        let desired: HashMap<String, (Value, Option<&Value>)> = threads
            .iter()
            .filter_map(|thread| {
                let id = thread["id"].as_str()?;
                let project = projects.get(thread["projectId"].as_str()?)?;
                let child = requests.get(id).copied();
                let state = state(environment, project, thread, child)?;
                let child_request = child
                    .filter(|_| {
                        thread["pendingRuntimeRequest"]["kind"]
                            .as_str()
                            .is_none_or(|kind| kind == "auth_refresh")
                    })
                    .map(|child| &child["pendingRuntimeRequest"]["id"]);
                if matches!(state["phase"].as_str(), Some("completed" | "failed"))
                    && !self.published.contains_key(id)
                    && epoch(&thread["latestRunCompletedAt"]).is_none_or(|at| at <= started)
                {
                    return None;
                }
                Some((id.to_owned(), (state, child_request)))
            })
            .collect();
        self.waiting.retain(|id, hold| {
            hold.completion || desired.contains_key(id) || self.published.contains_key(id)
        });
        let mut clears: Vec<_> = self
            .published
            .keys()
            .chain(self.waiting.keys())
            .filter(|id| !desired.contains_key(*id))
            .cloned()
            .collect();
        clears.sort();
        clears.dedup();
        let mut failed = false;
        for (id, (state, child_request)) in desired
            .into_iter()
            .chain(clears.into_iter().map(|id| (id, (Value::Null, None))))
        {
            if cancel.is_cancelled() {
                break;
            }
            let identity = identity(&state);
            let identity = child_request
                .map_or_else(|| identity.clone(), |request| json!([identity, request]));
            if self.published.get(&id) == Some(&identity) {
                self.waiting.remove(&id);
                continue;
            }
            // Confirm tombstones and completions: a run can end moments before its continuation
            // starts. Like Node, the window opens once and does not restart while it is held.
            if state.is_null() || state["phase"] == "completed" {
                let hold = self.waiting.entry(id.clone()).or_insert(Hold {
                    deadline: now + CONFIRM_WINDOW,
                    completion: false,
                });
                hold.completion |= !state.is_null();
                if now < hold.deadline {
                    continue;
                }
                // Settled during the hold, not resumed: alert the completion, then clear the card
                // on a new window. Only settlement may hide it.
                if state.is_null()
                    && hold.completion
                    && let Some(completion) = by_id
                        .get(id.as_str())
                        .filter(|thread| thread["settledOverride"] == "settled")
                        .and_then(|thread| {
                            let project = projects.get(thread["projectId"].as_str()?)?;
                            let mut thread = (*thread).clone();
                            thread["settledOverride"] = Value::Null;
                            self::state(environment, project, &thread, None)
                        })
                        .filter(|state| state["phase"] == "completed")
                {
                    if publish(&id, &completion) {
                        self.published
                            .insert(id.clone(), self::identity(&completion));
                        self.waiting.insert(
                            id,
                            Hold {
                                deadline: now + CONFIRM_WINDOW,
                                completion: false,
                            },
                        );
                    } else {
                        failed = true;
                    }
                    continue;
                }
            } else {
                self.waiting.remove(&id);
            }
            if publish(&id, &state) {
                self.waiting.remove(&id);
                if state.is_null() {
                    self.published.remove(&id);
                } else {
                    self.published.insert(id, identity);
                }
            } else {
                failed = true;
            }
        }
        Some(!failed)
    }
}

pub(super) async fn run(dir: &Path, environment: &str) {
    let started =
        chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now()).timestamp_millis();
    let dir = Arc::new(dir.to_owned());
    let environment: Arc<str> = Arc::from(environment);
    let cancel = CancellationToken::new();
    let _cancel_on_stop = cancel.clone().drop_guard();
    let mut publisher = Publisher::default();
    loop {
        let folder = dir.clone();
        let id = environment.clone();
        let cancel = cancel.clone();
        match tokio::task::spawn_blocking(move || {
            let delay = publisher.update(&folder, &id, started, &cancel);
            (publisher, delay)
        })
        .await
        {
            Ok((previous, delay)) => {
                publisher = previous;
                tokio::time::sleep(delay).await;
            }
            Err(_) => {
                publisher = Publisher::default();
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projects_public_activity_without_transcript_or_child_titles() {
        let project = json!({"title":"Project"});
        let mut thread = json!({
            "id":"thread", "title":"Task", "modelSelection":{"model":"fixture"},
            "updatedAt":"2026-12-10T00:00:00.000Z", "status":"running",
            "latestVisibleMessage":"private transcript", "error":"private failure",
        });
        let running = state("env", &project, &thread, None).unwrap();
        assert_eq!(running["phase"], "running");
        assert_eq!(running["deepLink"], "/threads/env/thread");
        assert!(!running.to_string().contains("private"));
        thread["updatedAt"] = "2026-12-10T00:00:01.000Z".into();
        assert_eq!(
            identity(&running),
            identity(&state("env", &project, &thread, None).unwrap())
        );
        thread["pendingRuntimeRequest"] = json!({"kind":"user_input"});
        assert_eq!(
            state("env", &project, &thread, None).unwrap()["phase"],
            "waiting_for_input"
        );
        thread["lineage"] = json!({"relationshipToParent":"subagent"});
        assert!(state("env", &project, &thread, None).is_none());
        thread["lineage"] = Value::Null;
        thread["pendingRuntimeRequest"] = Value::Null;
        thread["status"] = "failed".into();
        assert_eq!(
            state("env", &project, &thread, None).unwrap()["detail"],
            "The agent run failed."
        );
        thread["settledOverride"] = "settled".into();
        assert!(state("env", &project, &thread, None).is_none());
    }

    fn phase(thread: &Value) -> Option<String> {
        state("env", &json!({"title":"Project"}), thread, None)
            .map(|state| state["phase"].as_str().unwrap().to_owned())
    }

    #[test]
    fn background_work_and_monitor_wakes_hold_completion_like_node() {
        let mut thread = json!({
            "id":"thread", "title":"Task", "modelSelection":{"model":"fixture"},
            "updatedAt":"2026-12-10T00:00:00.000Z", "status":"completed",
            "pendingBackgroundTasks":[{"taskId":"tool-1","kind":"background_task"}],
        });
        assert_eq!(phase(&thread).as_deref(), Some("running"));
        // Settlement does not hide work that still holds completion.
        thread["settledOverride"] = "settled".into();
        assert_eq!(phase(&thread).as_deref(), Some("running"));

        // A monitor holds only its own progress wake run, and settlement hides that run.
        thread["pendingBackgroundTasks"] = json!([{"taskId":"cmd-1","kind":"monitor"}]);
        thread["settledOverride"] = Value::Null;
        assert_eq!(phase(&thread).as_deref(), Some("completed"));
        thread["latestRunBackgroundWake"] = true.into();
        assert_eq!(phase(&thread).as_deref(), Some("running"));
        thread["settledOverride"] = "settled".into();
        assert_eq!(phase(&thread), None);

        // A pull request watch never holds a wake run.
        thread["settledOverride"] = Value::Null;
        thread["pendingBackgroundTasks"] =
            json!([{"taskId":"pull-request-watch:github.com/o/r#1","kind":"monitor"}]);
        assert_eq!(phase(&thread).as_deref(), Some("completed"));

        // A failed run with held work stays visible after settlement.
        thread["status"] = "failed".into();
        thread["settledOverride"] = "settled".into();
        thread["pendingBackgroundTasks"] = json!([{"taskId":"s","kind":"subagent"}]);
        assert_eq!(phase(&thread).as_deref(), Some("failed"));

        thread["status"] = "completed".into();
        thread["pendingBackgroundTasks"] = Value::Null;
        thread["settledOverride"] = Value::Null;
        thread["latestRunStopRequested"] = true.into();
        assert_eq!(phase(&thread), None);
    }

    #[test]
    fn completion_that_settles_during_confirmation_still_alerts_then_clears() {
        let mut snapshot = json!({
            "projects":[{"id":"p","title":"Project"}],
            "threads":[{
                "id":"thread", "projectId":"p", "title":"Task", "modelSelection":{"model":"m"},
                "updatedAt":"2026-12-10T00:00:00.000Z", "status":"completed",
                "latestRunCompletedAt":"2026-12-10T00:00:00.000Z",
            }],
        });
        let mut publisher = Publisher::default();
        let cancel = CancellationToken::new();
        let start = Instant::now();
        let tick = |publisher: &mut Publisher, snapshot: &Value, seconds: u64| {
            let mut sent = Vec::new();
            let outcome = publisher.reconcile(
                "env",
                0,
                snapshot,
                start + Duration::from_secs(seconds),
                &cancel,
                &mut |_, state| {
                    sent.push(state["phase"].clone());
                    true
                },
            );
            assert_eq!(outcome, Some(true));
            sent
        };
        assert!(tick(&mut publisher, &snapshot, 0).is_empty());
        snapshot["threads"][0]["settledOverride"] = "settled".into();
        assert!(tick(&mut publisher, &snapshot, 2).is_empty());
        assert_eq!(tick(&mut publisher, &snapshot, 5), [json!("completed")]);
        assert!(tick(&mut publisher, &snapshot, 6).is_empty());
        assert_eq!(tick(&mut publisher, &snapshot, 10), [Value::Null]);
        assert!(tick(&mut publisher, &snapshot, 20).is_empty());
        assert!(publisher.waiting.is_empty() && publisher.published.is_empty());
    }

    #[test]
    fn confirmation_window_does_not_restart_and_resumed_work_cancels_it() {
        let mut snapshot = json!({
            "projects":[{"id":"p","title":"Project"}],
            "threads":[{
                "id":"thread", "projectId":"p", "title":"Task", "modelSelection":{"model":"m"},
                "updatedAt":"2026-12-10T00:00:00.000Z", "status":"running",
            }],
        });
        let mut publisher = Publisher::default();
        let cancel = CancellationToken::new();
        let start = Instant::now();
        let tick = |publisher: &mut Publisher, snapshot: &Value, seconds: u64| {
            let mut sent = Vec::new();
            publisher.reconcile(
                "env",
                0,
                snapshot,
                start + Duration::from_secs(seconds),
                &cancel,
                &mut |_, state| {
                    sent.push(state["phase"].clone());
                    true
                },
            );
            sent
        };
        assert_eq!(tick(&mut publisher, &snapshot, 0), [json!("running")]);
        let thread = &mut snapshot["threads"][0];
        thread["status"] = "completed".into();
        thread["latestRunCompletedAt"] = "2026-12-10T00:00:01.000Z".into();
        assert!(tick(&mut publisher, &snapshot, 1).is_empty());
        // A continuation resumes inside the window: nothing is sent and the hold ends.
        snapshot["threads"][0]["status"] = "running".into();
        assert!(tick(&mut publisher, &snapshot, 2).is_empty());
        assert!(publisher.waiting.is_empty());
        // A new completion opens a new window that a later change does not restart.
        snapshot["threads"][0]["status"] = "completed".into();
        assert!(tick(&mut publisher, &snapshot, 3).is_empty());
        snapshot["threads"][0]["updatedAt"] = "2026-12-10T00:00:05.000Z".into();
        snapshot["threads"][0]["title"] = "Renamed".into();
        assert!(tick(&mut publisher, &snapshot, 7).is_empty());
        assert_eq!(tick(&mut publisher, &snapshot, 8), [json!("completed")]);
    }
}
