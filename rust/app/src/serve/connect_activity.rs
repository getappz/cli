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
    waiting: HashMap<String, (Value, Instant)>,
}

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
    let awaiting_background = thread["pendingBackgroundTasks"]
        .as_array()
        .is_some_and(|tasks| {
            tasks.iter().any(|task| {
                task["awaited"] == true
                    || matches!(task["kind"].as_str(), Some("subagent" | "background_task"))
            })
        });
    let (phase, headline, detail) = match (pending, run) {
        (Some("user_input"), _) => ("waiting_for_input", "Waiting for input", None),
        (Some(_), _) => ("waiting_for_approval", "Approval needed", None),
        (_, Some("preparing" | "starting")) => ("starting", "Starting agent", None),
        (_, Some("running" | "waiting")) => ("running", "Agent is working", None),
        (_, Some("completed")) if awaiting_background => ("running", "Agent is working", None),
        (_, Some("completed")) => (
            "completed",
            "Agent finished",
            Some("Review the completed task."),
        ),
        (_, Some("failed")) => ("failed", "Agent failed", Some("The agent run failed.")),
        _ => return None,
    };
    if matches!(phase, "completed" | "failed")
        && (thread["settledOverride"] == "settled" || !thread["delegatedFrom"].is_null())
    {
        return None;
    }
    if phase == "completed" {
        if thread["latestRunStopRequested"] == true {
            return None;
        }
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
        let Some(link) = &self.link else {
            return Duration::from_secs(5);
        };
        let Ok(snapshot) = self.feed.read_with_activity(dir, true) else {
            return Duration::from_secs(5);
        };
        let (Some(projects), Some(threads)) = (
            snapshot["projects"].as_array(),
            snapshot["threads"].as_array(),
        ) else {
            return Duration::from_secs(5);
        };
        let projects: HashMap<_, _> = projects
            .iter()
            .filter_map(|project| Some((project["id"].as_str()?, project)))
            .collect();
        let requests = child_requests(threads);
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
        self.waiting
            .retain(|id, _| desired.contains_key(id) || self.published.contains_key(id));
        let clears: Vec<_> = self
            .published
            .keys()
            .filter(|id| !desired.contains_key(*id))
            .cloned()
            .collect();
        let now = Instant::now();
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
            if state.is_null() || state["phase"] == "completed" {
                let (pending, confirm) = self
                    .waiting
                    .entry(id.clone())
                    .or_insert_with(|| (identity.clone(), now + Duration::from_secs(5)));
                if *pending != identity {
                    *pending = identity.clone();
                    *confirm = now + Duration::from_secs(5);
                }
                if now < *confirm {
                    continue;
                }
            }
            if matches!(link.publish(dir, environment, &id, &state), Ok(true)) {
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
        Duration::from_secs(if failed { 5 } else { 1 })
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
}
