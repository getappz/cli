use serde_json::{Value, json};
use std::sync::Arc;
use tokio::sync::watch;

#[derive(Clone)]
pub(super) struct Lifecycle {
    events: watch::Sender<Arc<Value>>,
}

impl Default for Lifecycle {
    fn default() -> Self {
        Self {
            events: watch::Sender::new(Arc::new(json!([]))),
        }
    }
}

impl Lifecycle {
    pub(super) fn publish(&self, kind: &str, payload: Value) {
        self.events.send_modify(|snapshot| {
            let events = Arc::make_mut(snapshot)
                .as_array_mut()
                .expect("lifecycle event array");
            let sequence = events
                .last()
                .and_then(|event| event["sequence"].as_u64())
                .unwrap_or(0)
                + 1;
            events.retain(|event| event["type"] != kind);
            events.push(
                json!({"version": 1, "sequence": sequence, "type": kind, "payload": payload}),
            );
        });
    }

    pub(super) fn set_activity_publishing(&self, enabled: bool) {
        self.events.send_if_modified(|snapshot| {
            let stale = snapshot.as_array().is_some_and(|events| {
                events.iter().any(|event| {
                    event["payload"]["environment"].is_object()
                        && event["payload"]["environment"]["capabilities"]["agentActivityPublishing"]
                            != enabled
                })
            });
            if stale {
                for event in Arc::make_mut(snapshot)
                    .as_array_mut()
                    .expect("lifecycle event array")
                {
                    if event["payload"]["environment"].is_object() {
                        event["payload"]["environment"]["capabilities"]["agentActivityPublishing"] =
                            enabled.into();
                    }
                }
            }
            stale
        });
    }

    pub(super) fn subscribe(&self) -> watch::Receiver<Arc<Value>> {
        self.events.subscribe()
    }
}
