use super::{Arc, Value, auth, exit, failure, json, scope_denied};
use serde::Deserialize;
use tokio::task::JoinHandle;

const MAINTAIN: &str = "environment:maintain";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Input {
    target_version: String,
    target_database_migration: Option<i64>,
    #[serde(default)]
    stage_only: bool,
}

pub(super) struct Update {
    pub(super) id: String,
    pub(super) task: Option<JoinHandle<Result<Value, String>>>,
    streaming: bool,
    waiting_for_ack: bool,
}

impl Update {
    pub(super) async fn start(
        authority: &Arc<auth::Authority>,
        session: &str,
        id: &str,
        request: &Value,
        busy: bool,
    ) -> Result<(Self, Option<Value>), Value> {
        let owner = authority.clone();
        let session = session.to_owned();
        if !tokio::task::spawn_blocking(move || owner.has_scope(&session, MAINTAIN))
            .await
            .unwrap_or(false)
        {
            return Err(scope_denied(id, MAINTAIN));
        }
        let input: Input = serde_json::from_value(request["payload"].clone())
            .map_err(|_| rejected(id, "Invalid server update request."))?;
        let state_dir = authority.dir().to_owned();
        if !std::env::var_os(crate::service_state::LAUNCHER_ENV).is_some_and(|value| value == "1")
            || state_dir.file_name().is_none_or(|name| name != "userdata")
        {
            return Err(rejected(
                id,
                "Remote updates require the T3 Code background service. Run `t3 service install` on the server machine.",
            ));
        }
        let version = input.target_version.trim();
        if !crate::service_version::is_exact(version) {
            return Err(rejected(
                id,
                format!("'{version}' is not an exact t3 version."),
            ));
        }
        if !input.stage_only {
            return Err(rejected(
                id,
                "To activate an update, run `t3 update` on the server machine.",
            ));
        }
        if busy {
            return Err(rejected(id, "A server update is already in progress."));
        }
        let version = version.to_owned();
        let stage = tokio::task::spawn_blocking(move || {
            crate::install_cli::prepare_service_update(
                state_dir,
                version,
                input.target_database_migration,
            )
        })
        .await
        .map_err(|_| rejected(id, "Could not prepare the server update."))?
        .map_err(|reason| rejected(id, reason))?;
        let task = tokio::task::spawn_blocking(move || {
            let version = stage()?;
            Ok(json!({"targetVersion": version, "method": "boot-service"}))
        });
        let streaming = request["tag"] == "server.updateServerWithProgress";
        let initial =
            streaming.then(|| chunk(id, json!({"type": "progress", "stage": "downloading"})));
        Ok((
            Self {
                id: id.into(),
                task: Some(task),
                streaming,
                waiting_for_ack: streaming,
            },
            initial,
        ))
    }

    pub(super) fn can_reply(&self) -> bool {
        self.task.is_some() && !self.waiting_for_ack
    }

    pub(super) fn acknowledge(&mut self) -> bool {
        self.waiting_for_ack = false;
        self.task.is_none()
    }

    pub(super) fn completed(&mut self, result: Result<Value, String>) -> (Value, bool) {
        self.task = None;
        match result {
            Ok(value) if self.streaming => {
                self.waiting_for_ack = true;
                (
                    chunk(&self.id, json!({"type": "complete", "result": value})),
                    false,
                )
            }
            Ok(value) => (exit(&self.id, Some(value)), true),
            Err(reason) => (rejected(&self.id, reason), true),
        }
    }
}

fn chunk(id: &str, value: Value) -> Value {
    json!({"_tag": "Chunk", "requestId": id, "values": [value]})
}

fn rejected(id: &str, reason: impl Into<String>) -> Value {
    failure(
        id,
        json!({"_tag": "ServerSelfUpdateError", "reason": reason.into()}),
    )
}
