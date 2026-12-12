//! `peerLinks.subscribeThread`, `peerLinks.threadHistoryPage` and `peerLinks.threadItem`: a
//! linked environment's thread, read over the link this environment holds, as Node's
//! `PeerThreadRelay` does. The peer's side is `serve::link_thread`.
use super::{answering_origin, current_ms, enabled, iso, probe_timeout, rpc, secret_file};
use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::{
    io::{BufRead, Read},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};
use url::Url;

const STREAM: &str = "/api/links/thread/stream";
const HISTORY: &str = "/api/links/thread/history";
const ITEM: &str = "/api/links/thread/item";
/// The linked environment sends a heartbeat every 20 seconds, so a stream this quiet has lost its
/// connection without closing it.
const SILENT_STREAM: Duration = Duration::from_secs(75);
const MAX_BODY: u64 = 32 * 1024 * 1024;
const MAX_LINE: u64 = 32 * 1024 * 1024;

/// Why a linked environment's thread could not be read, as Node's `PeerLinkThreadReadError`.
#[derive(Debug, PartialEq)]
pub(crate) struct ReadError {
    reason: &'static str,
    label: Option<String>,
    message: String,
}

impl ReadError {
    fn new(reason: &'static str, label: Option<&str>, message: impl Into<String>) -> Self {
        Self { reason, label: label.map(str::to_owned), message: message.into() }
    }

    fn unreachable(label: &str) -> Self {
        Self::new("unreachable", Some(label), format!("{label} did not answer."))
    }

    pub(crate) fn wire(&self) -> Value {
        json!({"_tag":"PeerLinkThreadReadError","reason":self.reason,"label":self.label,"message":self.message})
    }
}

/// The linked environment's refusal, as the client that asked hears it.
fn from_status(status: u16, code: Option<&str>, label: &str) -> ReadError {
    match (status, code) {
        (404, Some("thread_not_found")) => ReadError::new(
            "thread_not_found",
            Some(label),
            format!("That thread is no longer on {label}."),
        ),
        // An address that stopped serving the route, as after a downgrade there.
        (404, _) => ReadError::new(
            "incompatible",
            Some(label),
            format!("{label} runs a T3 Code version that does not share its threads over a link. Update it to read its threads from here."),
        ),
        (401 | 403, _) => ReadError::new(
            "rejected",
            Some(label),
            if code == Some("linked_environments_off") {
                format!("{label} has Linked environments turned off. Turn it on in its Settings → Labs.")
            } else {
                format!("{label} refused the read. Its link may have been revoked there; link it again.")
            },
        ),
        _ => ReadError::unreachable(label),
    }
}

struct Opened {
    label: String,
    origin: String,
    token: String,
    timeout: Duration,
}

/// The link to `id` as a read may use it: the address that answers as that peer, and its token.
fn resolve(dir: &Path, id: &str) -> Result<Opened, ReadError> {
    if !enabled(dir) {
        return Err(ReadError::new(
            "disabled",
            None,
            "Linked environments is off on this machine. Turn it on in Settings → Labs.",
        ));
    }
    let unreadable = |cause: &dyn std::fmt::Display| {
        eprintln!("Peer link storage failed: {cause}");
        ReadError::new("unreachable", None, "This environment could not read its links.")
    };
    let db = rpc::open(dir).map_err(|e| unreadable(&e))?;
    let row: Option<(String, String, String, String)> = db
        .query_row(
            "SELECT label,urls_json,CASE fenced WHEN 1 THEN expires_at ELSE linked_at END,secret_name
             FROM peer_environment_links WHERE environment_id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()
        .map_err(|e| unreadable(&e))?;
    let Some((label, urls, expires, secret)) = row else {
        return Err(ReadError::new(
            "unknown_link",
            None,
            "This environment is no longer linked to the one this thread is on.",
        ));
    };
    let now = iso(current_ms()).map_err(|e| unreadable(&e))?;
    if expires <= now {
        return Err(ReadError::new(
            "expired",
            Some(&label),
            format!("The link to {label} expired. Link it again with a new pairing code from {label}."),
        ));
    }
    let token = secret_file(dir, &secret)
        .ok()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .ok_or_else(|| {
            ReadError::new(
                "unknown_link",
                Some(&label),
                format!("The link to {label} lost its credential. Link it again."),
            )
        })?;
    let urls: Vec<String> = serde_json::from_str(&urls).map_err(|e| unreadable(&e))?;
    let Some((origin, peer)) = answering_origin(&urls, id, |_| true) else {
        return Err(ReadError::new(
            "unreachable",
            Some(&label),
            format!("{label} did not answer at {}.", urls.join(", ")),
        ));
    };
    let capabilities = &peer["capabilities"];
    if capabilities["mcpModeLimitHeader"] != true || capabilities["linkFence"] != true {
        return Err(ReadError::new(
            "incompatible",
            Some(&label),
            format!("{label} runs a T3 Code version that cannot keep a linked agent's limits. Update it, then link again."),
        ));
    }
    // A peer's label follows its machine name, so the link takes the one it answers with.
    let label = match peer["label"].as_str().filter(|answered| *answered != label) {
        Some(answered) => {
            let _ = db.execute(
                "UPDATE peer_environment_links SET label=?1 WHERE environment_id=?2",
                params![answered, id],
            );
            answered.to_owned()
        }
        None => label,
    };
    if capabilities["linkThreadStream"] != true {
        return Err(from_status(404, None, &label));
    }
    let timeout = probe_timeout(&origin);
    Ok(Opened { label, origin, token: token.trim().to_owned(), timeout })
}

fn record_outcome(dir: &Path, id: &str, error: Option<&str>) {
    let recorded = rpc::open(dir).and_then(|db| {
        Ok(match error {
            None => db.execute(
                "UPDATE peer_environment_links SET last_reached_at=?1,last_error=NULL WHERE environment_id=?2",
                params![iso(current_ms())?, id],
            )?,
            Some(error) => db.execute(
                "UPDATE peer_environment_links SET last_error=?1 WHERE environment_id=?2",
                params![error, id],
            )?,
        })
    });
    if let Err(cause) = recorded {
        eprintln!("Peer link outcome was not recorded: {cause}");
    }
}

/// A peer renews a link each time it is used, and says when it now ends.
fn record_expiry(dir: &Path, id: &str, header: &str) {
    let Ok(at) = DateTime::parse_from_rfc3339(header) else {
        return;
    };
    let at = at.with_timezone(&Utc).to_rfc3339_opts(SecondsFormat::Millis, true);
    let recorded = rpc::open(dir).and_then(|db| {
        Ok(db.execute(
            "UPDATE peer_environment_links SET expires_at=?1 WHERE environment_id=?2 AND expires_at<?1",
            params![at, id],
        )?)
    });
    if let Err(cause) = recorded {
        eprintln!("Peer link expiry was not recorded: {cause}");
    }
}

enum Reply {
    Ok(ureq::Response),
    Status(u16, Option<String>),
    Down,
}

fn call(request: ureq::Request) -> Reply {
    match request.call() {
        Ok(response) if response.status() == 200 => Reply::Ok(response),
        Ok(response) | Err(ureq::Error::Status(_, response)) => {
            let status = response.status();
            let code = serde_json::from_reader::<_, Value>(response.into_reader().take(64 * 1024))
                .ok()
                .and_then(|body| body["error"].as_str().map(str::to_owned));
            Reply::Status(status, code)
        }
        Err(_) => Reply::Down,
    }
}

/// Asks the linked environment for `route` of the thread. Its answer is recorded on the link: a
/// refusal is still an answer, except where the link was turned away.
fn send(dir: &Path, id: &str, opened: &Opened, route: &str, query: &[(&str, &str)], stream: bool) -> Result<ureq::Response, ReadError> {
    let label = opened.label.as_str();
    let mut url = Url::parse(&opened.origin).map_err(|_| ReadError::unreachable(label))?;
    url.set_path(route);
    url.query_pairs_mut().extend_pairs(query);
    let agent = ureq::AgentBuilder::new().redirects(0);
    let agent = if stream {
        agent.timeout_connect(opened.timeout).timeout_read(SILENT_STREAM)
    } else {
        agent.timeout(opened.timeout)
    };
    let request = agent
        .build()
        .get(url.as_str())
        .set("Authorization", &format!("Bearer {}", opened.token));
    let reply = if stream {
        // Bounds the headers only: an open stream stays quiet for as long as the thread does.
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(call(request));
        });
        rx.recv_timeout(opened.timeout).unwrap_or(Reply::Down)
    } else {
        call(request)
    };
    match reply {
        // Not recorded: listing checks again whether the peer answers.
        Reply::Down => Err(ReadError::unreachable(label)),
        Reply::Status(status, code) => {
            let failure = from_status(status, code.as_deref(), label);
            record_outcome(dir, id, (failure.reason != "thread_not_found").then_some(failure.message.as_str()));
            Err(failure)
        }
        Reply::Ok(response) => {
            record_outcome(dir, id, None);
            if let Some(expires) = response.header("t3-link-expires-at") {
                record_expiry(dir, id, expires);
            }
            Ok(response)
        }
    }
}

fn text<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input[key].as_str().filter(|s| !s.is_empty() && s.trim() == *s)
}

/// `None` for a payload Node's schema would refuse before the call.
fn read(dir: &Path, input: &Value, route: &str, key: &str, field: &str) -> rpc::Reply {
    let (id, thread, extra) = (text(input, "environmentId")?, text(input, "threadId")?, text(input, field)?);
    let read = || -> Result<Value, ReadError> {
        let opened = resolve(dir, id)?;
        let response = send(dir, id, &opened, route, &[("thread", thread), (key, extra)], false)?;
        let mut body = Vec::new();
        response
            .into_reader()
            .take(MAX_BODY)
            .read_to_end(&mut body)
            .map_err(|_| ReadError::unreachable(&opened.label))?;
        serde_json::from_slice(&body).map_err(|_| ReadError::unreachable(&opened.label))
    };
    Some(read().map_err(|error| error.wire()))
}

pub(crate) fn history(dir: &Path, input: &Value) -> rpc::Reply {
    read(dir, input, HISTORY, "cursor", "cursor")
}

pub(crate) fn item(dir: &Path, input: &Value) -> rpc::Reply {
    if input.get("revision").is_some_and(|revision| !revision.is_string()) {
        return None;
    }
    read(dir, input, ITEM, "item", "itemId")
}

/// What a relayed stream hands the client that asked.
pub(crate) enum Event {
    Item(Value),
    Failed(Value),
}

/// Whether `input` is a thread subscription Node's schema would accept.
pub(crate) fn subscribable(input: &Value) -> bool {
    text(input, "environmentId").is_some() && text(input, "threadId").is_some()
}

/// The linked environment's own thread subscription, passed on item by item until `cancelled` or
/// until `emit` says nobody listens. It ends with an `unreachable` failure when the peer closes
/// the stream, so the client hears it and asks again.
pub(crate) fn subscribe(dir: &Path, input: &Value, cancelled: Arc<AtomicBool>, mut emit: impl FnMut(Event) -> bool + Send + 'static) {
    let (Some(id), Some(thread)) = (text(input, "environmentId"), text(input, "threadId")) else {
        return;
    };
    let (dir, id, thread) = (dir.to_owned(), id.to_owned(), thread.to_owned());
    std::thread::spawn(move || {
        let failure = relay(&dir, &id, &thread, &cancelled, &mut emit);
        if !cancelled.load(Ordering::Acquire) {
            emit(Event::Failed(failure.wire()));
        }
    });
}

/// Passes the stream on; returns why it ended.
fn relay(dir: &Path, id: &str, thread: &str, cancelled: &AtomicBool, emit: &mut impl FnMut(Event) -> bool) -> ReadError {
    let opened = match resolve(dir, id) {
        Ok(opened) => opened,
        Err(error) => return error,
    };
    let response = match send(dir, id, &opened, STREAM, &[("thread", thread)], true) {
        Ok(response) => response,
        Err(error) => return error,
    };
    let mut reader = std::io::BufReader::new(response.into_reader());
    let mut data = String::new();
    loop {
        let mut line = String::new();
        // A read error, an oversized line, or a stream silent past its timeout ends it.
        if (&mut reader).take(MAX_LINE).read_line(&mut line).is_err() || !line.ends_with('\n') || cancelled.load(Ordering::Acquire) {
            break;
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            let event = std::mem::take(&mut data);
            // An item this version cannot read is skipped, as the owner's own client skips it. That
            // includes an event type from a newer peer.
            let item = serde_json::from_str::<Value>(&event)
                .ok()
                .filter(|item| item["kind"].as_str().is_some_and(|kind| kind != "unknown-event"));
            if let Some(item) = item
                && !emit(Event::Item(item))
            {
                break;
            }
        } else if let Some(value) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(value.strip_prefix(' ').unwrap_or(value));
            if data.len() as u64 > MAX_LINE {
                break;
            }
        }
    }
    ReadError::unreachable(&opened.label)
}

#[cfg(test)]
mod tests;
