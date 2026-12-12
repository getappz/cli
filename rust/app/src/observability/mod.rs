//! Local tracing: spans written to `<state>/logs/server.trace.ndjson` in the format the Node
//! server uses, so `t3 trace` and anything else that reads that file work on either server.
//!
//! The sink is global and set once by [`init`]. Until then, or when the file cannot be opened,
//! every span is a no-op: tracing never stops the server.

mod paths;
mod sink;

#[allow(unused_imports)] // Used by the provider event logs, which are a later change.
pub(crate) use paths::provider_logs_dir;
pub(crate) use paths::{logs_dir, server_trace_path};

use serde_json::{Map, Value, json};
use sink::{Settings, Sink};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const ATTRIBUTE_MAX_CHARS: usize = 500;
const TRUNCATION_SUFFIX: &str = "…[truncated]";
/// A span keeps this many events; a long-lived one (a WebSocket) cannot grow without bound.
const MAX_EVENTS: usize = 1_000;

struct Tracer {
    sink: Sink,
    /// `T3CODE_TRACE_MIN_LEVEL` as a rank: spans and events below it are not recorded.
    min_level: u8,
}

static TRACER: OnceLock<Tracer> = OnceLock::new();

#[derive(Clone, Copy)]
pub(crate) enum Level {
    Info,
    Warn,
    Error,
}

impl Level {
    fn rank(self) -> u8 {
        match self {
            Self::Info => 3,
            Self::Warn => 4,
            Self::Error => 5,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Internal,
    Server,
}

pub(crate) enum Exit {
    Success,
    Failure(String),
    Interrupted(String),
}

fn level_rank(name: &str) -> Option<u8> {
    Some(match name.trim().to_ascii_lowercase().as_str() {
        "all" => 0,
        "trace" => 1,
        "debug" => 2,
        "info" => 3,
        "warn" | "warning" => 4,
        "error" => 5,
        "fatal" => 6,
        "none" => 7,
        _ => return None,
    })
}

fn env_number<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(default)
}

/// Starts writing spans for the server whose state lives in `state_dir`. Does nothing, and
/// leaves tracing off, when the file cannot be opened.
pub(crate) fn init(state_dir: &Path) {
    let settings = Settings {
        path: server_trace_path(state_dir),
        max_bytes: env_number("T3CODE_TRACE_MAX_BYTES", 10 * 1024 * 1024),
        max_files: env_number("T3CODE_TRACE_MAX_FILES", 10),
        batch_window: Duration::from_millis(
            env_number("T3CODE_TRACE_BATCH_WINDOW_MS", 1_000).max(1),
        ),
    };
    let min_level = std::env::var("T3CODE_TRACE_MIN_LEVEL")
        .ok()
        .and_then(|name| level_rank(&name))
        .unwrap_or(Level::Info.rank());
    match Sink::open(&settings) {
        Ok(sink) => {
            let _ = TRACER.set(Tracer { sink, min_level });
        }
        Err(error) => eprintln!("Tracing is off: {}: {error}", settings.path.display()),
    }
}

/// Writes what is still buffered. Call once, as the server stops.
pub(crate) fn shutdown() {
    if let Some(tracer) = TRACER.get() {
        tracer.sink.close();
    }
}

pub(crate) fn enabled() -> bool {
    TRACER.get().is_some()
}

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_nanos())
}

/// Ids for when the system source fails: it must not stop the server, so they only need to be
/// distinct. A process-wide counter keeps two calls in one clock tick apart.
fn fallback_bytes(buffer: &mut [u8]) {
    static CALLS: AtomicU64 = AtomicU64::new(0);
    let calls = u128::from(CALLS.fetch_add(1, Ordering::Relaxed));
    let seed = now_nanos()
        .wrapping_add(calls.wrapping_mul(0x9E37_79B9_7F4A_7C15))
        .to_le_bytes();
    buffer
        .iter_mut()
        .zip(seed.iter().cycle())
        .for_each(|(byte, seed)| *byte = *seed);
}

fn random_hex(bytes: usize) -> String {
    let mut buffer = vec![0u8; bytes];
    if getrandom::fill(&mut buffer).is_err() {
        fallback_bytes(&mut buffer);
    }
    buffer.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn truncate_string(text: &str) -> String {
    // Node counts UTF-16 units and never splits a surrogate pair.
    let mut units = 0;
    let mut end = text.len();
    for (index, character) in text.char_indices() {
        units += character.len_utf16();
        if units > ATTRIBUTE_MAX_CHARS {
            end = index;
            break;
        }
    }
    if end == text.len() {
        return text.to_owned();
    }
    format!("{}{TRUNCATION_SUFFIX}", &text[..end])
}

fn truncate(value: Value) -> Value {
    match value {
        Value::String(text) => Value::String(truncate_string(&text)),
        Value::Array(items) => Value::Array(items.into_iter().map(truncate).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .into_iter()
                .map(|(key, value)| (key, truncate(value)))
                .collect(),
        ),
        other => other,
    }
}

fn truncate_attributes(attributes: &Map<String, Value>) -> Value {
    truncate(Value::Object(attributes.clone()))
}

struct Body {
    attributes: Map<String, Value>,
    events: Vec<Value>,
    links: Vec<Value>,
}

struct Live {
    name: String,
    trace_id: String,
    span_id: String,
    kind: Kind,
    start_nanos: u128,
    /// `None` once the span has ended.
    body: Mutex<Option<Body>>,
}

/// One unit of traced work. Ends with [`Span::finish`]; a span dropped without finishing ends as
/// interrupted, which is what cancelled work looks like. A disabled span ignores everything.
#[derive(Default)]
pub(crate) struct Span(Option<Live>);

impl Span {
    pub(crate) fn none() -> Self {
        Self::default()
    }

    /// A root span: it starts a trace of its own. `link` names a span, usually a long-lived
    /// connection, that this one belongs to without being its child.
    pub(crate) fn start(name: &str, kind: Kind, attributes: Value, link: Option<&Span>) -> Self {
        if !TRACER
            .get()
            .is_some_and(|tracer| tracer.min_level <= Level::Info.rank())
        {
            return Self::none();
        }
        let Value::Object(attributes) = attributes else {
            return Self::none();
        };
        let links = link
            .and_then(|span| span.0.as_ref())
            .map(|linked| {
                vec![
                    json!({"traceId": linked.trace_id, "spanId": linked.span_id, "attributes": {}}),
                ]
            })
            .unwrap_or_default();
        Self(Some(Live {
            name: name.to_owned(),
            trace_id: random_hex(16),
            span_id: random_hex(8),
            kind,
            start_nanos: now_nanos(),
            body: Mutex::new(Some(Body {
                attributes,
                events: Vec::new(),
                links,
            })),
        }))
    }

    /// Runs `edit` on the span's data unless it has ended.
    fn edit(&self, edit: impl FnOnce(&mut Body)) {
        if let Some(live) = &self.0
            && let Ok(mut body) = live.body.lock()
            && let Some(body) = body.as_mut()
        {
            edit(body);
        }
    }

    pub(crate) fn set_attribute(&self, key: &str, value: impl Into<Value>) {
        self.edit(|body| {
            body.attributes.insert(key.to_owned(), value.into());
        });
    }

    /// A log line on the span, as Node records `Effect.logWarning(message, details)`: the event
    /// is named by the pretty-printed `[message, details]` and carries its level.
    pub(crate) fn log(&self, level: Level, message: &str, details: Value) {
        if !TRACER
            .get()
            .is_some_and(|tracer| level.rank() >= tracer.min_level)
        {
            return;
        }
        let entries = if details.is_null() {
            json!([message])
        } else {
            json!([message, details])
        };
        let event = json!({
            "name": truncate_string(&serde_json::to_string_pretty(&truncate(entries)).unwrap_or_default()),
            "timeUnixNano": now_nanos().to_string(),
            "attributes": {"effect.logLevel": level.label()},
        });
        self.edit(|body| {
            if body.events.len() < MAX_EVENTS {
                body.events.push(event);
            }
        });
    }

    /// Ends the span and queues its record. Ending twice does nothing.
    pub(crate) fn finish(&self, exit: Exit) {
        let (Some(live), Some(tracer)) = (&self.0, TRACER.get()) else {
            return;
        };
        let end = now_nanos();
        let Some(body) = live.body.lock().ok().and_then(|mut body| body.take()) else {
            return;
        };
        tracer.sink.push(&record(live, body, end, exit));
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        self.finish(Exit::Interrupted("Interrupted".into()));
    }
}

/// The span as Node's `spanToTraceRecord` writes it, key for key.
fn record(live: &Live, body: Body, end: u128, exit: Exit) -> Value {
    let elapsed = end.saturating_sub(live.start_nanos) as f64 / 1e6;
    let duration = if elapsed.fract() == 0.0 {
        json!(elapsed as u64)
    } else {
        json!(elapsed)
    };
    let exit = match exit {
        Exit::Success => json!({"_tag": "Success"}),
        Exit::Failure(cause) => json!({"_tag": "Failure", "cause": truncate_string(&cause)}),
        Exit::Interrupted(cause) => {
            json!({"_tag": "Interrupted", "cause": truncate_string(&cause)})
        }
    };
    json!({
        "type": "effect-span",
        "name": live.name,
        "traceId": live.trace_id,
        "spanId": live.span_id,
        "sampled": true,
        "kind": match live.kind { Kind::Internal => "internal", Kind::Server => "server" },
        "startTimeUnixNano": live.start_nanos.to_string(),
        "endTimeUnixNano": end.to_string(),
        "durationMs": duration,
        "attributes": truncate_attributes(&body.attributes),
        "events": body.events,
        "links": body.links,
        "exit": exit,
    })
}

/// A span handed from the code that opened it to the code that finishes it, here from the HTTP
/// handler to the WebSocket task that outlives it. Whoever takes it owns the ending.
#[derive(Clone)]
pub(crate) struct Handoff(std::sync::Arc<Mutex<Option<Span>>>);

impl Handoff {
    pub(crate) fn new(span: Span) -> Self {
        Self(std::sync::Arc::new(Mutex::new(Some(span))))
    }

    pub(crate) fn take(&self) -> Span {
        self.0
            .lock()
            .ok()
            .and_then(|mut span| span.take())
            .unwrap_or_else(Span::none)
    }
}

/// `ws.rpc.*` spans are not written for these, as in Node.
const UNTRACED_RPC: [&str; 5] = [
    "server.getTraceDiagnostics",
    "server.manageVault",
    "server.getProcessDiagnostics",
    "server.getProcessResourceHistory",
    "server.signalProcess",
];

/// The span of one RPC call: a root, linked to the `GET /ws` span of its connection.
pub(crate) fn rpc_span(method: &str, connection: &Span) -> Span {
    if UNTRACED_RPC.contains(&method) {
        return Span::none();
    }
    Span::start(
        &format!("ws.rpc.{method}"),
        Kind::Internal,
        json!({
            "rpc.transport": "websocket",
            "rpc.system": "effect-rpc",
            "rpc.method": method,
            "rpc.aggregate": rpc_aggregate(method),
        }),
        Some(connection),
    )
}

/// Node's table is per method; the prefix gives the same answer for the groups below, and the
/// prefix itself otherwise.
fn rpc_aggregate(method: &str) -> &str {
    let group = method.split('.').next().unwrap_or(method);
    match group {
        "pullRequests" => "pull-requests",
        "issueTrackers" => "issues",
        "sourceControl" | "project" => "source-control",
        "guestShare" => "guest-share",
        "mcpApps" | "chatGpt" | "providers" => "provider",
        "projects" | "threads" | "assets" => "orchestration",
        "filesystem" | "agentSessions" | "attachments" | "shell" => "workspace",
        "git" | "worktreeSetup" => "vcs",
        group if group.starts_with("subscribe") => "server",
        group => group,
    }
}

/// The exit of an RPC reply frame `{"_tag":"Exit","exit":…}`: typed failures and defects are
/// failures of the span, with the message the client sees.
pub(crate) fn reply_exit(reply: &Value) -> Exit {
    let exit = &reply["exit"];
    if exit["_tag"] != "Failure" {
        return Exit::Success;
    }
    let causes = exit["cause"].as_array().map_or_else(Vec::new, |causes| {
        causes
            .iter()
            .map(|cause| match cause["_tag"].as_str() {
                Some("Fail") => {
                    let error = &cause["error"];
                    match (error["_tag"].as_str(), error["message"].as_str()) {
                        (Some(tag), Some(message)) => format!("{tag}: {message}"),
                        (Some(tag @ "ServerSettingsError"), None) => {
                            match error["operation"].as_str() {
                                Some(
                                    operation @ ("normalize"
                                    | "read-file"
                                    | "write-file"
                                    | "write-managed-setting"),
                                ) => {
                                    format!("{tag}: {operation}")
                                }
                                _ => tag.to_owned(),
                            }
                        }
                        (Some(tag), None) => tag.to_owned(),
                        _ => error.to_string(),
                    }
                }
                Some("Die") => format!("Die: {}", cause["defect"].as_str().unwrap_or("defect")),
                Some(tag) => tag.to_owned(),
                None => cause.to_string(),
            })
            .collect()
    });
    if causes.iter().all(|cause| cause == "Interrupt") && !causes.is_empty() {
        Exit::Interrupted(causes.join("\n"))
    } else {
        Exit::Failure(causes.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn live(name: &str) -> Live {
        Live {
            name: name.into(),
            trace_id: "a".repeat(32),
            span_id: "b".repeat(16),
            kind: Kind::Internal,
            start_nanos: 1_000_000_000,
            body: Mutex::new(None),
        }
    }

    fn body(attributes: Value) -> Body {
        let Value::Object(attributes) = attributes else {
            panic!("attributes")
        };
        Body {
            attributes,
            events: Vec::new(),
            links: Vec::new(),
        }
    }

    #[test]
    fn a_record_has_the_keys_of_a_node_span_in_order() {
        let value = record(
            &live("work"),
            body(json!({"a": 1})),
            1_061_000_000,
            Exit::Success,
        );
        let keys: Vec<_> = value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            [
                "type",
                "name",
                "traceId",
                "spanId",
                "sampled",
                "kind",
                "startTimeUnixNano",
                "endTimeUnixNano",
                "durationMs",
                "attributes",
                "events",
                "links",
                "exit"
            ]
        );
        assert_eq!(value["startTimeUnixNano"], "1000000000");
        assert_eq!(value["endTimeUnixNano"], "1061000000");
        assert_eq!(value["durationMs"], 61);
        assert_eq!(value["exit"], json!({"_tag": "Success"}));
        assert_eq!(
            serde_json::to_string(&record(
                &live("w"),
                body(json!({})),
                1_000_061_000,
                Exit::Failure("x".into())
            ))
            .unwrap()
            .matches("\"durationMs\":0.061")
            .count(),
            1
        );
    }

    #[test]
    fn long_causes_are_cut_and_credentials_in_them_are_redacted() {
        let cause = format!("GET /ws?wsTicket=secret failed: {}", "x".repeat(2_000));
        let value = record(&live("w"), body(json!({})), 2, Exit::Failure(cause));
        let text = serde_json::to_string(&value).unwrap();
        assert!(text.len() < 1_200, "{}", text.len());
        assert!(text.contains("…[truncated]"));
        let redacted = sink::redact(&text);
        assert!(redacted.contains("wsTicket=<redacted>") && !redacted.contains("secret"));
    }

    #[test]
    fn fallback_ids_differ_between_calls() {
        let (mut a, mut b) = ([0u8; 8], [0u8; 8]);
        fallback_bytes(&mut a);
        fallback_bytes(&mut b);
        assert_ne!(a, b);
    }

    #[test]
    fn exits_carry_their_cause() {
        let failure = record(&live("w"), body(json!({})), 2, Exit::Failure("boom".into()));
        assert_eq!(failure["exit"], json!({"_tag": "Failure", "cause": "boom"}));
        let interrupted = record(
            &live("w"),
            body(json!({})),
            2,
            Exit::Interrupted("Interrupted".into()),
        );
        assert_eq!(interrupted["exit"]["_tag"], "Interrupted");
    }

    #[test]
    fn long_strings_are_cut_at_500_units_at_any_depth() {
        let long = "x".repeat(600);
        let value = truncate_attributes(
            &body(json!({"a": long, "nested": {"list": [long, "short"]}, "n": 7})).attributes,
        );
        let expected = format!("{}…[truncated]", "x".repeat(500));
        assert_eq!(value["a"], expected);
        assert_eq!(value["nested"]["list"][0], expected);
        assert_eq!(value["nested"]["list"][1], "short");
        assert_eq!(value["n"], 7);
        let exact = "y".repeat(500);
        assert_eq!(truncate_string(&exact), exact);
        // 499 units then an astral character (2 units): the pair is not split.
        let astral = format!("{}😀tail", "z".repeat(499));
        assert_eq!(
            truncate_string(&astral),
            format!("{}…[truncated]", "z".repeat(499))
        );
    }

    #[test]
    fn a_log_event_is_the_pretty_message_with_its_level() {
        let tracer = Tracer {
            sink: Sink::open(&Settings {
                path: std::env::temp_dir()
                    .join(format!("t3-trace-test-{}", random_hex(4)))
                    .join("t.ndjson"),
                max_bytes: 1 << 20,
                max_files: 1,
                batch_window: Duration::from_secs(60),
            })
            .unwrap(),
            min_level: 3,
        };
        let _ = TRACER.set(tracer);
        let span = Span::start("work", Kind::Internal, json!({}), None);
        span.log(Level::Warn, "careful", json!({"id": 4}));
        span.log(Level::Info, "plain", Value::Null);
        let live = span.0.as_ref().unwrap();
        let body = live.body.lock().unwrap();
        let events = &body.as_ref().unwrap().events;
        assert_eq!(
            events[0]["name"],
            "[\n  \"careful\",\n  {\n    \"id\": 4\n  }\n]"
        );
        assert_eq!(events[0]["attributes"], json!({"effect.logLevel": "WARN"}));
        assert_eq!(events[1]["name"], "[\n  \"plain\"\n]");
        let keys: Vec<_> = events[0]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, ["name", "timeUnixNano", "attributes"]);
    }

    #[test]
    fn rpc_replies_map_to_exits() {
        let ok = json!({"_tag": "Exit", "exit": {"_tag": "Success", "value": 1}});
        assert!(matches!(reply_exit(&ok), Exit::Success));
        let denied = json!({"_tag": "Exit", "exit": {"_tag": "Failure", "cause": [
            {"_tag": "Fail", "error": {"_tag": "EnvironmentAuthorizationError", "message": "no scope"}}]}});
        assert!(
            matches!(reply_exit(&denied), Exit::Failure(cause) if cause == "EnvironmentAuthorizationError: no scope")
        );
        let settings = json!({"exit": {"_tag": "Failure", "cause": [
            {"_tag": "Fail", "error": {"_tag": "ServerSettingsError",
                "operation": "normalize", "settingsPath": "/private/settings.json"}}]}});
        assert!(
            matches!(reply_exit(&settings), Exit::Failure(cause) if cause == "ServerSettingsError: normalize")
        );
        let died = json!({"exit": {"_tag": "Failure", "cause": [{"_tag": "Die", "defect": "RPC unavailable"}]}});
        assert!(
            matches!(reply_exit(&died), Exit::Failure(cause) if cause == "Die: RPC unavailable")
        );
        let interrupted =
            json!({"exit": {"_tag": "Failure", "cause": [{"_tag": "Interrupt", "fiberId": null}]}});
        assert!(matches!(reply_exit(&interrupted), Exit::Interrupted(_)));
    }

    #[test]
    fn aggregates_follow_node_for_the_common_groups() {
        assert_eq!(rpc_aggregate("server.getConfig"), "server");
        assert_eq!(rpc_aggregate("server.refreshProviders"), "server");
        assert_eq!(rpc_aggregate("pullRequests.list"), "pull-requests");
        assert_eq!(
            rpc_aggregate("orchestration.dispatchCommand"),
            "orchestration"
        );
        assert_eq!(rpc_aggregate("subscribeServerConfig"), "server");
        assert!(matches!(
            rpc_span("server.signalProcess", &Span::none()).0,
            None
        ));
    }
}
