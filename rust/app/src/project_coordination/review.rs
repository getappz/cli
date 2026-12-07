use super::*;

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
