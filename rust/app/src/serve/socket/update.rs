use super::{Arc, RpcId, Value, auth, exit, failure, json, scope_denied};
use serde::Deserialize;
use tokio::sync::{Semaphore, mpsc};

const MAINTAIN: &str = "environment:maintain";
static IN_FLIGHT: Semaphore = Semaphore::const_new(1);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Input {
    target_version: String,
    target_database_migration: Option<i64>,
    #[serde(default)]
    stage_only: bool,
}

pub(super) struct Update {
    pub(super) id: RpcId,
    events: mpsc::Receiver<Event>,
    streaming: bool,
    waiting_for_ack: bool,
    finished: bool,
}

pub(super) enum Event {
    Installing,
    Finished(Result<Value, String>),
}

impl Update {
    pub(super) async fn start(
        authority: &Arc<auth::Authority>,
        session: &str,
        id: &RpcId,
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
        // Only a desktop-managed Node server commits app updates; this server is never one.
        if request["tag"] == "server.commitDesktopUpdate" {
            return Err(rejected(
                id,
                "This server cannot commit a desktop app update.",
            ));
        }
        let input: Input = serde_json::from_value(request["payload"].clone())
            .map_err(|_| rejected(id, "Invalid server update request."))?;
        let state_dir = authority.dir().to_owned();
        if !std::env::var_os(crate::service_state::LAUNCHER_ENV).is_some_and(|value| value == "1")
            || state_dir.file_name().is_none_or(|name| name != "userdata")
        {
            return Err(rejected(
                id,
                "Remote updates require the Appz Studio background service. Run `t3 service install` on the server machine.",
            ));
        }
        let version = input.target_version.trim();
        if !crate::service_version::is_exact(version) {
            return Err(rejected(
                id,
                format!("'{version}' is not an exact t3 version."),
            ));
        }
        if !input.stage_only && !crate::service_update::available() {
            return Err(rejected(
                id,
                "To activate an update, run `t3 update` on the server machine.",
            ));
        }
        if busy {
            return Err(rejected(id, "A server update is already in progress."));
        }
        let permit = IN_FLIGHT
            .try_acquire()
            .map_err(|_| rejected(id, "A server update is already in progress."))?;
        let version = version.to_owned();
        let database = state_dir.join("statev2.sqlite");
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
        let streaming = request["tag"] == "server.updateServerWithProgress";
        let (send, events) = mpsc::channel(2);
        tokio::spawn(async move {
            let result = async {
                let version = tokio::task::spawn_blocking(stage)
                    .await
                    .map_err(|_| "Could not prepare the server update.".to_owned())??;
                let mut result = json!({"targetVersion": version, "method": "boot-service"});
                if !input.stage_only {
                    if streaming {
                        let _ = send.try_send(Event::Installing);
                    }
                    let id = crate::service_update::request(&version, &database).await?;
                    result["updateId"] = id.into();
                    // Acceptance schedules this process to stop. Prevent a second update meanwhile.
                    permit.forget();
                }
                Ok(result)
            }
            .await;
            let _ = send.try_send(Event::Finished(result));
        });
        let initial =
            streaming.then(|| chunk(id, json!({"type": "progress", "stage": "downloading"})));
        Ok((
            Self {
                id: id.clone(),
                events,
                streaming,
                waiting_for_ack: streaming,
                finished: false,
            },
            initial,
        ))
    }

    pub(super) fn can_reply(&self) -> bool {
        !self.finished && !self.waiting_for_ack
    }

    pub(super) async fn next(&mut self) -> Option<Event> {
        self.events.recv().await
    }

    pub(super) fn acknowledge(&mut self) -> bool {
        self.waiting_for_ack = false;
        self.finished
    }

    pub(super) fn respond(&mut self, event: Option<Event>) -> (Value, bool) {
        let result = match event {
            Some(Event::Installing) => {
                self.waiting_for_ack = true;
                return (
                    chunk(&self.id, json!({"type": "progress", "stage": "installing"})),
                    false,
                );
            }
            Some(Event::Finished(result)) => result,
            None => Err("Could not prepare the server update.".into()),
        };
        self.finished = true;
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

fn chunk(id: &RpcId, value: Value) -> Value {
    json!({"_tag": "Chunk", "requestId": id, "values": [value]})
}

fn rejected(id: &RpcId, reason: impl Into<String>) -> Value {
    failure(
        id,
        json!({"_tag": "ServerSelfUpdateError", "reason": reason.into()}),
    )
}
