//! `subscribeWorktreeSetup`: the thread's snapshot, or null, and each one after it.
//! A slow client gets the newest one, as Node's one-slot mailbox does.

use super::super::{
    Arc, READ_SCOPE, RpcId, Value, WebSocket, auth, json, reply_frame, scope_denied,
};
use std::collections::BTreeMap;

pub(super) struct Watch {
    thread: String,
    sent: Option<Value>,
    waiting_for_ack: bool,
}

impl Watch {
    pub(super) fn new(input: &Value) -> Option<Self> {
        Some(Self {
            thread: input["payload"]["threadId"]
                .as_str()
                .filter(|thread| !thread.trim().is_empty())?
                .to_owned(),
            sent: None,
            waiting_for_ack: false,
        })
    }

    pub(super) fn ack(&mut self) {
        self.waiting_for_ack = false;
    }

    pub(super) fn is_new(&self) -> bool {
        self.sent.is_none()
    }

    /// What the client does not hold yet.
    fn next(&mut self) -> Option<Value> {
        if self.waiting_for_ack {
            return None;
        }
        let snapshot = crate::worktree_setup::get(&self.thread);
        if self.sent.as_ref() == Some(&snapshot["sequence"]) {
            return None;
        }
        self.sent = Some(snapshot["sequence"].clone());
        self.waiting_for_ack = true;
        Some(snapshot)
    }
}

pub(super) async fn update(
    watches: &mut BTreeMap<RpcId, Watch>,
    authority: &Arc<auth::Authority>,
    sid: &str,
    socket: &mut WebSocket,
) -> bool {
    let frames: Vec<_> = watches
        .iter_mut()
        .filter_map(|(id, watch)| Some((id.clone(), watch.next()?)))
        .collect();
    if frames.is_empty() {
        return true;
    }
    let (authority, sid) = (authority.clone(), sid.to_owned());
    let allowed = tokio::task::spawn_blocking(move || authority.has_scope(&sid, READ_SCOPE))
        .await
        .unwrap_or(false);
    for (id, snapshot) in frames {
        let frame = if allowed {
            json!({"_tag":"Chunk","requestId":id,"values":[snapshot]})
        } else {
            watches.remove(&id);
            scope_denied(&id, READ_SCOPE)
        };
        if socket.send(reply_frame(frame)).await.is_err() {
            return false;
        }
    }
    true
}
