//! `peerLinks.subscribeThread`: a linked environment's thread stream, passed on as it arrives.
use super::super::{Arc, RpcId, Value, failure, json};
use crate::environment_cli::thread::{self, Event};
use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicBool, Ordering},
};
use tokio::sync::mpsc;

/// Tells the thread reading the peer's stream that nobody listens to it any more.
struct Cancel(Arc<AtomicBool>);

impl Drop for Cancel {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

pub(super) struct Relays {
    active: BTreeMap<RpcId, Cancel>,
    tx: mpsc::Sender<(RpcId, Event)>,
    rx: mpsc::Receiver<(RpcId, Event)>,
}

impl Relays {
    pub(super) fn new() -> Self {
        let (tx, rx) = mpsc::channel(64);
        Self { active: BTreeMap::new(), tx, rx }
    }

    pub(super) fn contains(&self, id: &RpcId) -> bool {
        self.active.contains_key(id)
    }

    pub(super) fn start(&mut self, id: &RpcId, dir: &std::path::Path, payload: &Value) -> bool {
        if !thread::subscribable(payload) {
            return false;
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        let (tx, request) = (self.tx.clone(), id.clone());
        thread::subscribe(dir, payload, cancelled.clone(), move |event| {
            tx.blocking_send((request.clone(), event)).is_ok()
        });
        self.active.insert(id.clone(), Cancel(cancelled));
        true
    }

    pub(super) fn interrupt(&mut self, id: &RpcId) -> bool {
        self.active.remove(id).is_some()
    }

    /// The next frame to send; pends while no relayed stream has anything.
    pub(super) async fn next(&mut self) -> Value {
        loop {
            // This holds a sender, so the channel never closes.
            let Some((id, event)) = self.rx.recv().await else {
                return std::future::pending().await;
            };
            if !self.active.contains_key(&id) {
                continue;
            }
            return match event {
                Event::Item(item) => json!({"_tag":"Chunk","requestId":id,"values":[item]}),
                Event::Failed(error) => {
                    self.active.remove(&id);
                    failure(&id, error)
                }
            };
        }
    }
}
