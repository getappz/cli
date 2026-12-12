use super::*;
use serde_json::json;

pub(super) const OUTPUT_BYTES: usize = 8 * 1024;
pub(super) const FEEDBACK_BYTES: usize = 4 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum Outcome {
    Accept,
    RequestChanges,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Decision {
    run_id: String,
    pub(super) feedback: Option<String>,
}

fn ready(main: &Connection, project: &str, task: &Task, has_jobs: bool) -> Result<Option<String>> {
    if !matches!(task.status, TaskStatus::Running) {
        return Ok(None);
    }
    let run = if let Some(worker) = &task.linked_worker {
        worker.completed().map(|result| result.run_id.clone())
    } else if let Some(thread) = task.thread_id.as_deref().filter(|_| has_jobs) {
        match check_thread(main, project, thread) {
            Ok(()) => (),
            Err(StatusCode::NOT_FOUND) => return Ok(None),
            Err(error) => return Err(error),
        }
        dispatch::latest(main, thread)?
            .filter(|(_, status, job)| status == "completed" && job == "completed")
            .map(|(run, _, _)| run)
    } else {
        None
    };
    Ok(run.filter(|run| {
        task.worker_review
            .as_ref()
            .is_none_or(|review| review.run_id != *run)
    }))
}

pub(super) fn output(main: &Connection, thread: &str, run: &str) -> Result<Option<String>> {
    let output: Option<String> = internal(main.query_row(
        "SELECT substr(json_extract(payload_json,'$.text'),1,?3)
         FROM orchestration_v2_projection_turn_items
         WHERE thread_id=?1 AND run_id=?2 AND type='assistant_message' ORDER BY ordinal DESC LIMIT 1",
        params![thread, run, OUTPUT_BYTES as i64],
        |row| row.get::<_, Option<String>>(0),
    ).optional())?.flatten();
    Ok(output.map(|text| dispatch::bounded(&text, OUTPUT_BYTES).to_owned()))
}

pub(super) fn inbox(
    dir: &Path,
    main: &Connection,
    project: &str,
    state: &ProjectState,
) -> Result<Value> {
    let has_jobs = dispatch::has_jobs(main)?;
    let environment = std::fs::read_to_string(dir.join("environment-id")).unwrap_or_default();
    let mut items = Vec::new();
    for task in &state.tasks {
        let Some(run) = ready(main, project, task, has_jobs)? else {
            continue;
        };
        let mut item =
            json!({"taskId": task.id, "text": task.text, "runId": run, "pullRequests": []});
        if let Some(worker) = &task.linked_worker {
            let result = worker
                .completed()
                .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
            let mut evidence = json!({});
            worker.show(&mut evidence)?;
            for field in ["threadId", "threadLink", "pendingReview"] {
                item[field] = evidence[field].take();
            }
            if evidence["pullRequests"].is_array() {
                item["pullRequests"] = evidence["pullRequests"].take();
            }
            item["output"] = json!(result.output);
        } else {
            let thread = task
                .thread_id
                .as_deref()
                .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
            item["threadId"] = json!(thread);
            if !environment.trim().is_empty() {
                item["threadLink"] = json!(format!(
                    "https://app.t3.codes/threads/{}/{thread}",
                    environment.trim()
                ));
            }
            item["output"] = json!(output(main, thread, &run)?);
            snapshot(main, thread)?.show(&mut item)?;
        }
        items.push(item);
    }
    Ok(json!({"revision": state.revision, "items": items}))
}

pub(super) fn decide(
    main: &Connection,
    project: &str,
    task: &mut Task,
    run_id: String,
    outcome: Outcome,
    feedback: Option<String>,
) -> Result<()> {
    if ready(main, project, task, dispatch::has_jobs(main)?)?.as_deref() != Some(run_id.as_str()) {
        return Err(StatusCode::CONFLICT);
    }
    let feedback = match (outcome, feedback) {
        (Outcome::Accept, None) => {
            task.status = TaskStatus::Completed;
            None
        }
        (Outcome::RequestChanges, Some(feedback)) => {
            nonblank(&feedback)?;
            if feedback.len() > FEEDBACK_BYTES {
                return Err(StatusCode::PAYLOAD_TOO_LARGE);
            }
            task.status = TaskStatus::Pending;
            Some(feedback)
        }
        _ => return Err(StatusCode::BAD_REQUEST),
    };
    task.worker_review = Some(Decision { run_id, feedback });
    Ok(())
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Review {
    pending_review: Option<Pending>,
    pull_requests: Option<Vec<Value>>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Pending {
    kind: String,
    created_at: String,
}

impl Review {
    pub(super) fn show(&self, task: &mut Value) -> Result<()> {
        task["pendingReview"] = internal(serde_json::to_value(&self.pending_review))?;
        if let Some(pulls) = &self.pull_requests {
            task["pullRequests"] = internal(serde_json::to_value(pulls))?;
        }
        Ok(())
    }

    pub(super) fn for_peer(mut self) -> Self {
        if let Some(pulls) = &mut self.pull_requests {
            pulls.truncate(8);
            for pull in pulls {
                *pull = serde_json::json!({"url":pull["url"]});
            }
        }
        self
    }
}

pub(super) fn snapshot(main: &Connection, thread: &str) -> Result<Review> {
    let pending_review = internal(main.query_row(
        "SELECT kind, created_at FROM orchestration_v2_projection_runtime_requests
         WHERE thread_id=?1 AND status='pending' ORDER BY (kind='user_input'), created_at DESC LIMIT 1",
        [thread], |r| Ok(Pending { kind:r.get(0)?, created_at:r.get(1)? }),
    ).optional())?;
    let raw: Option<String> = internal(main.query_row(
        "SELECT json_extract(payload_json,'$.pullRequests') FROM orchestration_v2_projection_threads
         WHERE thread_id=?1 AND deleted_at IS NULL", [thread], |row| row.get(0),
    ).optional())?.flatten();
    let pull_requests = raw
        .map(|raw| {
            let value: Value = internal(serde_json::from_str(&raw))?;
            Ok::<_, StatusCode>(
                value
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|pull| {
                        pull["url"]
                            .as_str()
                            .filter(|url| url.len() <= 2048)
                            .and_then(|url| url::Url::parse(url).ok())
                            .is_some_and(|url| {
                                matches!(url.scheme(), "https" | "http")
                                    && url.has_host()
                                    && url.username().is_empty()
                                    && url.password().is_none()
                            })
                    })
                    .cloned()
                    .collect(),
            )
        })
        .transpose()?;
    Ok(Review {
        pending_review,
        pull_requests,
    })
}
