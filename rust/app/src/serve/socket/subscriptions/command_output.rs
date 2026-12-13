//! `orchestration.subscribeCommandOutput`: one command's stored output until it settles. A running
//! command sends what each stored snapshot adds as an `append`, as Node sends a provider's chunks.

use super::super::{
    Arc, READ_SCOPE, RpcId, Value, WebSocket, auth, failure, json, reply_frame, scope_denied,
    thread_detail, thread_id,
};
use std::collections::BTreeMap;

/// The longest tail sent, in UTF-16 code units, as Node's.
const TAIL: usize = 64 * 1024;
/// More than this is sent as the whole tail again, as Node does for a viewer that fell behind.
const APPEND: usize = 16 * 1024;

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

/// What `next` adds to `sent`, when `sent` from one of its line starts still begins it: a full
/// tail drops its oldest lines as new ones arrive.
fn added<'a>(sent: &str, next: &'a str) -> Option<&'a str> {
    std::iter::once(0)
        .chain(sent.match_indices('\n').map(|(at, _)| at + 1))
        .filter(|at| *at < sent.len())
        .find_map(|at| next.strip_prefix(&sent[at..]))
}

/// The frame that takes a viewer holding `sent` to `next`. The final output always replaces.
fn advance(sent: Option<&Value>, next: &Value) -> Value {
    sent.filter(|_| next["running"] == true)
        .and_then(|sent| added(sent["text"].as_str()?, next["text"].as_str()?))
        .filter(|text| text.len() <= APPEND)
        .map_or_else(
            || next.clone(),
            |text| json!({"kind":"append","text":text,"truncated":next["truncated"],"running":true}),
        )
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
                let value = advance(watch.sent.as_ref(), &next);
                frames.push(json!({"_tag":"Chunk","requestId":id,"values":[value]}));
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
    fn a_running_command_appends_what_is_new() {
        let at = |text: &str, running: bool| json!({"kind":"replace","text":text,"truncated":false,"running":running});
        let append =
            |text: &str| json!({"kind":"append","text":text,"truncated":false,"running":true});
        assert_eq!(advance(None, &at("a\n", true)), at("a\n", true));
        assert_eq!(
            advance(Some(&at("a\n", true)), &at("a\nb\n", true)),
            append("b\n")
        );
        // A full tail dropped its first line.
        assert_eq!(
            advance(Some(&at("a\nb\n", true)), &at("b\nc\n", true)),
            append("c\n")
        );
        // Nothing of what was sent is left, and the final output.
        assert_eq!(
            advance(Some(&at("a\n", true)), &at("z\n", true)),
            at("z\n", true)
        );
        assert_eq!(
            advance(Some(&at("a\n", true)), &at("a\nb\n", false)),
            at("a\nb\n", false)
        );
    }

    #[test]
    fn a_long_output_keeps_its_newest_whole_lines() {
        let output = format!("first\n{}\nlast", "x".repeat(TAIL - 6));
        let (text, truncated) = tail(&output);
        assert!(truncated);
        assert_eq!(text, format!("{}\nlast", "x".repeat(TAIL - 6)));
    }
}
