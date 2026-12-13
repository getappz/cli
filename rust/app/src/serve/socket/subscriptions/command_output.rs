//! `orchestration.subscribeCommandOutput`: one command's stored output until it settles,
//! as Node serves a provider that only records snapshots.

use super::super::{
    Arc, READ_SCOPE, RpcId, Value, WebSocket, auth, failure, json, reply_frame, scope_denied,
    thread_detail, thread_id,
};
use std::collections::BTreeMap;

/// The longest tail sent, in UTF-16 code units, as Node's.
const TAIL: usize = 64 * 1024;

pub(super) struct Watch {
    thread: String,
    item: String,
    sent: Option<Value>,
    waiting_for_ack: bool,
}

/// The newest tail of `output`, cut at a line start where one is left, and whether any was cut.
fn tail(output: &str) -> (&str, bool) {
    let mut units = 0;
    let Some((start, _)) = output.char_indices().rev().find(|(_, c)| {
        units += c.len_utf16();
        units > TAIL
    }) else {
        return (output, false);
    };
    let start = start + output[start..].chars().next().map_or(0, char::len_utf8);
    let rest = &output[start..];
    let line = rest
        .find('\n')
        .map(|at| &rest[at + 1..])
        .filter(|line| !line.is_empty());
    (line.unwrap_or(rest), true)
}

/// The frame a stored turn item makes, or `None` when it is not a command.
fn frame(item: &Value) -> Option<Value> {
    if item["type"] != "command_execution" {
        return None;
    }
    let running = matches!(
        item["status"].as_str(),
        Some("pending" | "running" | "waiting")
    );
    let (text, truncated) = tail(item["output"].as_str().unwrap_or_default());
    Some(json!({"kind":"replace","text":text,"truncated":truncated,"running":running}))
}

fn error(thread: &str, message: &str) -> Value {
    json!({"_tag":"OrchestrationV2CommandOutputError","threadId":thread,"message":message})
}

impl Watch {
    pub(super) fn new(input: &Value) -> Option<Self> {
        Some(Self {
            thread: thread_id(input)?.to_owned(),
            item: input["payload"]["itemId"]
                .as_str()
                .filter(|item| !item.is_empty())?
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
}

pub(super) async fn update(
    watches: &mut BTreeMap<RpcId, Watch>,
    authority: &Arc<auth::Authority>,
    sid: &str,
    socket: &mut WebSocket,
) -> bool {
    let wanted: Vec<_> = watches
        .iter()
        .filter(|(_, watch)| !watch.waiting_for_ack)
        .map(|(id, watch)| (id.clone(), watch.thread.clone(), watch.item.clone()))
        .collect();
    if wanted.is_empty() {
        return true;
    }
    let (authority, sid) = (authority.clone(), sid.to_owned());
    let Ok(read) = tokio::task::spawn_blocking(move || {
        let allowed = authority.has_scope(&sid, READ_SCOPE);
        wanted
            .into_iter()
            .map(|(id, thread, item)| {
                let found = allowed.then(|| {
                    thread_detail::stored_item(authority.dir(), &thread, &item)
                        .ok()
                        .flatten()
                        .as_ref()
                        .and_then(frame)
                });
                (id, thread, found)
            })
            .collect::<Vec<_>>()
    })
    .await
    else {
        return true;
    };
    for (id, thread, found) in read {
        let mut frames = Vec::new();
        match found {
            None => {
                watches.remove(&id);
                frames.push(scope_denied(&id, READ_SCOPE));
            }
            Some(None) => {
                watches.remove(&id);
                frames.push(failure(&id, error(&thread, "No such command.")));
            }
            Some(Some(next)) => {
                let Some(watch) = watches.get_mut(&id) else {
                    continue;
                };
                if watch.sent.as_ref() == Some(&next) {
                    continue;
                }
                let running = next["running"] == true;
                frames.push(json!({"_tag":"Chunk","requestId":id,"values":[next]}));
                if running {
                    watch.sent = Some(next);
                    watch.waiting_for_ack = true;
                } else {
                    watches.remove(&id);
                    frames.push(json!({"_tag":"Exit","requestId":id,"exit":{"_tag":"Success","value":null}}));
                }
            }
        }
        for frame in frames {
            if socket.send(reply_frame(frame)).await.is_err() {
                return false;
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_follows_the_stored_item() {
        let item =
            |status: &str| json!({"type":"command_execution","status":status,"output":"a\n"});
        assert_eq!(
            frame(&item("running")),
            Some(json!({"kind":"replace","text":"a\n","truncated":false,"running":true}))
        );
        assert_eq!(frame(&item("completed")).unwrap()["running"], false);
        assert_eq!(frame(&json!({"type":"reasoning","status":"running"})), None);
    }

    #[test]
    fn a_long_output_keeps_its_newest_whole_lines() {
        let output = format!("first\n{}\nlast", "x".repeat(TAIL - 6));
        let (text, truncated) = tail(&output);
        assert!(truncated);
        assert_eq!(text, format!("{}\nlast", "x".repeat(TAIL - 6)));
    }
}
