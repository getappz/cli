//! Automations that run when a URL receives a request, as Node's `ScheduledTaskService` does:
//! `triggerWebhook` (token, signature, filters, dedupe, rate and queue limits, the delivery log),
//! the windows that coalesce requests, and `rotateWebhookToken`, `listWebhookDeliveries` and
//! `getWebhookDelivery`. The tables are shared with Node, so each write keeps its guards.
//!
//! Not ported: the cloud relay (its delivery proof, `relayDeliveryId` claims and held-request
//! receive times) and workflow hooks.

use super::runner::{self, Context, Skipped, WebhookRun};
use super::schedule::iso;
use super::template::{
    Filter, WebhookRequest, describe_failed_filter, failed_filter, headers_json, redact_headers,
    redact_query, render,
};
use super::{
    Result, TaskError, URI_COMPONENT, WEBHOOK_ROUTE_PREFIX, read_tasks, webhook_policy_block,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use percent_encoding::utf8_percent_encode;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
    sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError},
};

/// The relay enforces the same cap.
pub(in crate::serve) const MAX_BODY_BYTES: usize = 1024 * 1024;
const DELIVERY_RETENTION: usize = 50;
const DEDUPE_DELIVERY_RETENTION: usize = 20;
const FILTERED_DELIVERY_RETENTION: usize = 20;
const DEDUPE_LOG_PER_MINUTE: usize = 10;
const FILTERED_LOG_PER_MINUTE: usize = 10;
const LOG_BODY_LIMIT: usize = 64 * 1024;
const LOG_PROMPT_LIMIT: usize = 64 * 1024;
const MAX_QUEUED_PER_TASK: usize = 20;
/// Node enforces the relay's per-task/minute limit here too; tunnel hostnames are public.
const RATE_LIMIT_PER_MINUTE: usize = 60;
const MINUTE_MS: i64 = 60_000;
const REPLAY_KEY_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;
const DEFAULT_COALESCE_WINDOW_SECONDS: i64 = 120;
/// Node's `PROVIDER_SEND_TURN_MAX_INPUT_CHARS`.
const MAX_PROMPT_CHARS: usize = 120_000;
const PROMPT_TOO_LONG: &str = "The filled-in prompt is too long.";
/// What clients that decode a closed list of outcomes can be shown.
const LEGACY_OUTCOMES: [&str; 6] = [
    "accepted",
    "dispatch_failed",
    "rejected_signature",
    "disabled",
    "rate_limited",
    "expired",
];

/// A request to a hook URL, as the route hands it over.
pub(super) struct Incoming {
    pub(super) hook_id: String,
    pub(super) token: String,
    pub(super) request: WebhookRequest,
    pub(super) body: Vec<u8>,
    /// When the relay received the request, if it held it; the route never sets it.
    pub(super) received_at: Option<DateTime<Utc>>,
}

/// What a request to a hook URL came to: Node's `WebhookTriggerResult`.
#[derive(Debug, PartialEq)]
pub(in crate::serve) enum Reply {
    Accepted {
        delivery_id: String,
        outcome: &'static str,
    },
    NotFound,
    RejectedSignature,
    Disabled,
    BlockedByPolicy,
    RateLimited(&'static str),
    Expired,
}

/// An accepted delivery that runs now, as Node forks it.
pub(super) struct Launch {
    /// The task as the delivery saw it.
    pub(super) task: Value,
    pub(super) delivery_id: String,
    pub(super) prompt: String,
    queue_key: String,
}

// ---- in-memory limits ----

#[derive(Default)]
struct RateWindow {
    /// Reservation ids with the time each was taken.
    accepted: Vec<(u64, i64)>,
    rejected_logged: bool,
}

#[derive(PartialEq)]
enum Slot {
    Allowed,
    FirstRejected,
    Rejected,
}

/// The counters Node keeps in memory per task.
#[derive(Default)]
pub(super) struct Limits {
    runs: HashMap<String, RateWindow>,
    rejected: HashMap<String, RateWindow>,
    dedupe_log: HashMap<String, Vec<i64>>,
    filtered_log: HashMap<String, Vec<i64>>,
    /// Deliveries a task holds, keyed by its id and creation time so a late delivery cannot
    /// decrement a recreated task's count.
    queued: HashMap<String, usize>,
    reservations: u64,
}

impl Limits {
    fn reservation(&mut self) -> u64 {
        self.reservations += 1;
        self.reservations
    }

    /// Sliding one-minute window for deliveries that can start work.
    fn take_slot(
        windows: &mut HashMap<String, RateWindow>,
        id: &str,
        now: i64,
        reservation: u64,
    ) -> Slot {
        let window = windows.entry(id.to_owned()).or_default();
        window.accepted.retain(|(_, at)| now - at < MINUTE_MS);
        if window.accepted.len() >= RATE_LIMIT_PER_MINUTE {
            let first = !window.rejected_logged;
            window.rejected_logged = true;
            return if first {
                Slot::FirstRejected
            } else {
                Slot::Rejected
            };
        }
        window.accepted.push((reservation, now));
        window.rejected_logged = false;
        Slot::Allowed
    }

    fn take_log_slot(
        windows: &mut HashMap<String, Vec<i64>>,
        id: &str,
        now: i64,
        limit: usize,
    ) -> bool {
        let recent = windows.entry(id.to_owned()).or_default();
        recent.retain(|at| now - at < MINUTE_MS);
        if recent.len() >= limit {
            return false;
        }
        recent.push(now);
        true
    }

    fn forget(&mut self, id: &str) {
        self.runs.remove(id);
        self.rejected.remove(id);
        self.dedupe_log.remove(id);
        self.filtered_log.remove(id);
    }
}

static LIMITS: LazyLock<Mutex<Limits>> = LazyLock::new(Mutex::default);
/// One delivery at a time runs per task. Waiting for the turn parks a task, not a thread, and
/// turns are given in the order they were asked for.
static PERMITS: Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<()>>>> = Mutex::new(BTreeMap::new());

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn permit(task_id: &str) -> Arc<tokio::sync::Mutex<()>> {
    locked(&PERMITS)
        .entry(task_id.to_owned())
        .or_default()
        .clone()
}

/// Node's `forgetWebhookTask`, for a deleted task.
pub(super) fn forget_task(id: &str) {
    locked(&LIMITS).forget(id);
    locked(&PERMITS).remove(id);
}

/// A delivery's place in its task's queue, given back when dropped: after its run, after a panic,
/// and when the run never starts.
struct QueueSlot(String);

impl Drop for QueueSlot {
    fn drop(&mut self) {
        release_queue(&LIMITS, &self.0);
    }
}

fn release_queue(limits: &Mutex<Limits>, key: &str) {
    let mut limits = locked(limits);
    let count = limits
        .queued
        .get(key)
        .copied()
        .unwrap_or(1)
        .saturating_sub(1);
    if count == 0 {
        limits.queued.remove(key);
    } else {
        limits.queued.insert(key.to_owned(), count);
    }
}

// ---- verification ----

/// Compares hashes so the comparison does not leak either string's length.
pub(super) fn constant_time_equals(a: &str, b: &str) -> bool {
    let (left, right) = (Sha256::digest(a.as_bytes()), Sha256::digest(b.as_bytes()));
    left.iter()
        .zip(right.iter())
        .fold(0u8, |difference, (l, r)| difference | (l ^ r))
        == 0
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2)
        || !text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).ok())
        .collect()
}

/// `text.slice(units)` for a prefix counted in UTF-16 code units.
fn after_units(text: &str, units: usize) -> &str {
    let mut seen = 0;
    for (at, c) in text.char_indices() {
        if seen >= units {
            return &text[at..];
        }
        seen += c.len_utf16();
    }
    ""
}

/// Whether the request carries the HMAC-SHA256 of its body in the configured header.
pub(super) fn verify_signature(
    signature: &Value,
    secret: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> bool {
    let (Some(header), Some(encoding), Some(prefix)) = (
        signature["header"].as_str(),
        signature["encoding"].as_str(),
        signature["prefix"].as_str(),
    ) else {
        return false;
    };
    let header = header.to_lowercase();
    let Some((_, received)) = headers.iter().find(|(name, _)| *name == header) else {
        return false;
    };
    let value = received.trim();
    if !prefix.is_empty() && !value.to_lowercase().starts_with(&prefix.to_lowercase()) {
        return false;
    }
    let candidate = after_units(value, prefix.encode_utf16().count());
    let tag = if encoding == "hex" {
        hex_decode(&candidate.to_lowercase())
    } else {
        STANDARD.decode(candidate).ok()
    };
    let Some(tag) = tag else { return false };
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(body);
    mac.verify_slice(&tag).is_ok()
}

// ---- delivery log ----

/// The request body as the log keeps it: cut at the byte limit without ending on half a character.
const BYTE_ORDER_MARK: &[u8] = &[0xef, 0xbb, 0xbf];

/// What `new TextDecoder().decode(body)` gives: a leading byte order mark is dropped. Signatures
/// are checked over the raw bytes, so only the text a task reads loses it.
fn decode_body(body: &[u8]) -> String {
    String::from_utf8_lossy(body.strip_prefix(BYTE_ORDER_MARK).unwrap_or(body)).into_owned()
}

fn logged_body(body: &[u8], text: &str) -> (bool, String) {
    if body.len() <= LOG_BODY_LIMIT {
        return (false, text.to_owned());
    }
    let mut kept = String::new();
    let cut = &body[..LOG_BODY_LIMIT];
    let chunks = cut
        .strip_prefix(BYTE_ORDER_MARK)
        .unwrap_or(cut)
        .utf8_chunks();
    let mut chunks = chunks.peekable();
    while let Some(chunk) = chunks.next() {
        kept.push_str(chunk.valid());
        let invalid = chunk.invalid();
        if invalid.is_empty() {
            continue;
        }
        // A sequence the limit split is dropped, not shown as a replacement character.
        if chunks.peek().is_none() && is_incomplete(invalid) {
            continue;
        }
        kept.push('\u{fffd}');
    }
    (true, kept)
}

/// Whether `bytes` is the start of a character that needs more bytes.
fn is_incomplete(bytes: &[u8]) -> bool {
    let needed = match bytes.first() {
        Some(0xc2..=0xdf) => 2,
        Some(0xe0..=0xef) => 3,
        Some(0xf0..=0xf4) => 4,
        _ => return false,
    };
    bytes.len() < needed && bytes[1..].iter().all(|b| b & 0xc0 == 0x80)
}

/// The rendered prompt as the log keeps it: cut at the limit, in UTF-16 units, whole characters only.
fn logged_prompt(prompt: &str) -> &str {
    let mut units = 0;
    for (at, c) in prompt.char_indices() {
        units += c.len_utf16();
        if units > LOG_PROMPT_LIMIT {
            return &prompt[..at];
        }
    }
    prompt
}

/// Each suppression bucket retains its own rows, never real run history.
fn delivery_bucket(outcome: &str, error: Option<&str>) -> &'static str {
    if outcome == "filtered" {
        "filtered"
    } else if matches!(outcome, "duplicate" | "coalesced" | "rate_limited")
        || error == Some(PROMPT_TOO_LONG)
    {
        "dedupe"
    } else {
        "main"
    }
}

const ROW_BUCKET: &str = "CASE WHEN outcome = 'filtered' THEN 'filtered'
    WHEN outcome IN ('duplicate', 'coalesced', 'rate_limited') OR error = 'The filled-in prompt is too long.' THEN 'dedupe'
    ELSE 'main' END";

fn prune_deliveries(db: &Connection, task_id: &str, bucket: &str) -> Result<()> {
    let keep = match bucket {
        "main" => DELIVERY_RETENTION,
        "filtered" => FILTERED_DELIVERY_RETENTION,
        _ => DEDUPE_DELIVERY_RETENTION,
    };
    db.execute(
        &format!(
            "DELETE FROM scheduled_task_webhook_deliveries
             WHERE task_id=?1 AND {ROW_BUCKET}=?2
               AND delivery_id NOT IN (
                 SELECT delivery_id FROM scheduled_task_webhook_deliveries
                 WHERE task_id=?1 AND {ROW_BUCKET}=?2
                 ORDER BY received_at DESC, rowid DESC LIMIT ?3)"
        ),
        params![task_id, bucket, keep as i64],
    )?;
    Ok(())
}

/// Runs `work` in a transaction if none is open, else as part of the open one.
fn atomically<T>(db: &Connection, work: impl FnOnce() -> Result<T>) -> Result<T> {
    db.execute_batch("SAVEPOINT webhook_work")?;
    match work() {
        Ok(value) => {
            db.execute_batch("RELEASE webhook_work")?;
            Ok(value)
        }
        Err(error) => {
            let _ = db.execute_batch("ROLLBACK TO webhook_work; RELEASE webhook_work");
            Err(error)
        }
    }
}

struct Logged<'a> {
    id: &'a str,
    task_id: &'a str,
    received_at: &'a str,
    request: &'a WebhookRequest,
    body: &'a [u8],
    outcome: &'a str,
    signature_verified: bool,
    missing: &'a [String],
    rendered_prompt: Option<&'a str>,
    error: Option<&'a str>,
}

fn record_delivery(db: &Connection, entry: &Logged) -> Result<()> {
    let (truncated, body) = logged_body(entry.body, &entry.request.body_text);
    atomically(db, || {
        // Requires the task to exist, so deletes cannot leave deliveries for a recreated task.
        db.execute(
            "INSERT INTO scheduled_task_webhook_deliveries (
                delivery_id, task_id, received_at, method, query, headers_json, body,
                body_bytes, body_truncated, outcome, signature_verified,
                missing_fields_json, rendered_prompt, error)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14
             WHERE EXISTS (SELECT 1 FROM scheduled_tasks WHERE task_id = ?2)
             ON CONFLICT (delivery_id) DO UPDATE SET
                outcome = excluded.outcome,
                signature_verified = excluded.signature_verified,
                missing_fields_json = excluded.missing_fields_json,
                rendered_prompt = excluded.rendered_prompt,
                error = excluded.error",
            params![
                entry.id,
                entry.task_id,
                entry.received_at,
                entry.request.method,
                redact_query(&entry.request.query),
                headers_json(&redact_headers(&entry.request.headers)).to_string(),
                body,
                entry.body.len() as i64,
                truncated,
                entry.outcome,
                entry.signature_verified,
                json!(entry.missing).to_string(),
                entry.rendered_prompt.map(logged_prompt),
                entry.error,
            ],
        )?;
        prune_deliveries(
            db,
            entry.task_id,
            delivery_bucket(entry.outcome, entry.error),
        )
    })
}

/// A coalesced request replaces what its window's owner logged.
fn replace_delivery_request(
    db: &Connection,
    owner: &str,
    request: &WebhookRequest,
    body: &[u8],
) -> Result<()> {
    let (truncated, text) = logged_body(body, &request.body_text);
    db.execute(
        "UPDATE scheduled_task_webhook_deliveries SET method=?1, query=?2, headers_json=?3, body=?4,
            body_bytes=?5, body_truncated=?6 WHERE delivery_id=?7",
        params![
            request.method,
            redact_query(&request.query),
            headers_json(&redact_headers(&request.headers)).to_string(),
            text,
            body.len() as i64,
            truncated,
            owner,
        ],
    )?;
    Ok(())
}

/// Marks a delivery whose run never started. Best effort, as in Node.
pub(super) fn mark_delivery_failed(db: &Connection, delivery_id: &str, message: &str) {
    let result = atomically(db, || {
        let task: Option<String> = db
            .query_row(
                "UPDATE scheduled_task_webhook_deliveries SET outcome='dispatch_failed', error=?1
                 WHERE delivery_id=?2 RETURNING task_id",
                params![message, delivery_id],
                |row| row.get(0),
            )
            .optional()?;
        // An oversized prompt moves the row into the suppression bucket.
        match task {
            Some(task) => {
                prune_deliveries(db, &task, delivery_bucket("dispatch_failed", Some(message)))
            }
            None => Ok(()),
        }
    });
    if let Err(error) = result {
        eprintln!("Could not mark webhook delivery {delivery_id} failed: {error}");
    }
}

fn release_replay(db: &Connection, delivery_id: &str) -> Result<()> {
    db.execute(
        "DELETE FROM scheduled_task_webhook_replay_keys WHERE delivery_id=?1",
        [delivery_id],
    )?;
    Ok(())
}

/// A delivery that did not run gives back its replay key and the relay claims of its window.
pub(super) fn release_failed_delivery(db: &Connection, delivery_id: &str) {
    let result = atomically(db, || {
        release_replay(db, delivery_id)?;
        db.execute(
            "DELETE FROM scheduled_task_webhook_relay_deliveries WHERE relay_delivery_id IN (
                SELECT substr(value, ?2) FROM scheduled_task_webhook_pending, json_each(delivery_ids_json)
                WHERE delivery_id=?1 AND value LIKE 'delivery:relay:%')",
            params![delivery_id, "delivery:relay:".len() as i64 + 1],
        )?;
        if let Some(relay) = delivery_id.strip_prefix("delivery:relay:") {
            db.execute(
                "DELETE FROM scheduled_task_webhook_relay_deliveries WHERE relay_delivery_id=?1",
                [relay],
            )?;
        }
        Ok(())
    });
    if let Err(error) = result {
        eprintln!("Could not release failed webhook delivery {delivery_id}: {error}");
    }
}

/// A delivery whose run did not start: logged as failed, its replay key given back.
fn fail_delivery(db: &Connection, delivery_id: &str, message: &str) {
    mark_delivery_failed(db, delivery_id, message);
    release_failed_delivery(db, delivery_id);
}

// ---- dedupe ----

/// A template's value for the request, as a digest; empty when it names nothing the request has.
fn dedupe_key(template: Option<&str>, request: &WebhookRequest) -> String {
    let Some(template) = template else {
        return String::new();
    };
    let rendered = render(template, request, "", true);
    if !rendered.missing.is_empty() || rendered.prompt.is_empty() {
        return String::new();
    }
    format!("{:x}", Sha256::digest(rendered.prompt.as_bytes()))
}

fn has_replay_key(db: &Connection, task_id: &str, key: &str, now: i64) -> Result<bool> {
    if key.is_empty() {
        return Ok(false);
    }
    Ok(db
        .query_row(
            "SELECT 1 FROM scheduled_task_webhook_replay_keys WHERE task_id=?1 AND replay_key=?2 AND expires_at>?3",
            params![task_id, key, now],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

fn claim_replay_key(
    db: &Connection,
    task_id: &str,
    key: &str,
    delivery_id: &str,
    now: i64,
) -> Result<()> {
    if key.is_empty() {
        return Ok(());
    }
    db.execute(
        "DELETE FROM scheduled_task_webhook_replay_keys WHERE expires_at<=?1",
        [now],
    )?;
    db.execute(
        "INSERT INTO scheduled_task_webhook_replay_keys (task_id, replay_key, delivery_id, expires_at)
         VALUES (?1, ?2, ?3, ?4)",
        params![task_id, key, delivery_id, now + REPLAY_KEY_TTL_MS],
    )?;
    Ok(())
}

/// Why admitting a delivery stopped.
enum Stop {
    /// The delivery is over its limits; its writes are rolled back.
    Rejected {
        outcome: &'static str,
        log: bool,
    },
    Failed(Box<dyn std::error::Error + Send + Sync>),
}

impl From<rusqlite::Error> for Stop {
    fn from(error: rusqlite::Error) -> Self {
        Self::Failed(error.into())
    }
}

impl From<Box<dyn std::error::Error + Send + Sync>> for Stop {
    fn from(error: Box<dyn std::error::Error + Send + Sync>) -> Self {
        Self::Failed(error)
    }
}

enum Admitted<T> {
    Done(T),
    Rejected { outcome: &'static str, log: bool },
}

/// Node's `admit`: the work and its writes are one transaction, and a limit hit undoes them.
fn admit<T>(
    db: &mut Connection,
    work: impl FnOnce(&Connection) -> std::result::Result<T, Stop>,
) -> Result<Admitted<T>> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    match work(&tx) {
        Ok(value) => {
            tx.commit()?;
            Ok(Admitted::Done(value))
        }
        Err(Stop::Rejected { outcome, log }) => Ok(Admitted::Rejected { outcome, log }),
        Err(Stop::Failed(error)) => Err(error),
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Dedupe {
    Run,
    Duplicate,
    Coalesced,
    CoalescedUnlogged,
    Pending,
}

/// What a task's limits and bookkeeping answer for one delivery while it is admitted.
struct Admission<'a> {
    limits: &'a Mutex<Limits>,
    now: i64,
    task_id: &'a str,
    queue_key: &'a str,
    /// Set once the delivery holds a queue slot.
    queue_reserved: &'a std::cell::Cell<bool>,
}

impl Admission<'_> {
    /// A slot in the minute's run budget.
    fn reserve(&self) -> std::result::Result<(), Stop> {
        let mut limits = locked(self.limits);
        let reservation = limits.reservation();
        match Limits::take_slot(&mut limits.runs, self.task_id, self.now, reservation) {
            Slot::Allowed => Ok(()),
            slot => Err(Stop::Rejected {
                outcome: "rate_limited",
                log: slot == Slot::FirstRejected,
            }),
        }
    }

    fn check_capacity(&self, db: &Connection) -> std::result::Result<(), Stop> {
        let waiting: i64 = db.query_row(
            "SELECT COUNT(*) FROM scheduled_task_webhook_pending
             WHERE task_id=?1 AND state IN ('pending', 'dispatching', 'running')",
            [self.task_id],
            |row| row.get(0),
        )?;
        let held = locked(self.limits)
            .queued
            .get(self.queue_key)
            .copied()
            .unwrap_or(0);
        if waiting as usize + held >= MAX_QUEUED_PER_TASK {
            return Err(Stop::Rejected {
                outcome: "queue_full",
                log: false,
            });
        }
        Ok(())
    }

    /// Serializes immediate reservations with persisted window admission.
    fn reserve_immediate(&self, db: &Connection) -> std::result::Result<(), Stop> {
        self.check_capacity(db)?;
        self.reserve()?;
        *locked(self.limits)
            .queued
            .entry(self.queue_key.to_owned())
            .or_default() += 1;
        self.queue_reserved.set(true);
        Ok(())
    }

    fn take_dedupe_log_slot(&self) -> bool {
        Limits::take_log_slot(
            &mut locked(self.limits).dedupe_log,
            self.task_id,
            self.now,
            DEDUPE_LOG_PER_MINUTE,
        )
    }
}

/// Node's `acceptWebhookDedupe`: a replayed request is a duplicate, one that shares a coalesce key
/// with a waiting window joins it, and the first of its key opens a window.
fn accept_webhook_dedupe(
    db: &Connection,
    admission: &Admission,
    task_json: &str,
    dedupe: &Value,
    incoming: &Incoming,
    delivery_id: &str,
) -> std::result::Result<Dedupe, Stop> {
    let (task_id, now) = (admission.task_id, admission.now);
    let request = &incoming.request;
    let replay_key = dedupe_key(dedupe["replayKey"].as_str(), request);
    if has_replay_key(db, task_id, &replay_key, now)? {
        return Ok(Dedupe::Duplicate);
    }
    let coalesce_key = dedupe_key(dedupe["coalesceKey"].as_str(), request);
    if coalesce_key.is_empty() {
        return Ok(Dedupe::Run);
    }
    let waiting: Option<String> = db
        .query_row(
            "SELECT delivery_id FROM scheduled_task_webhook_pending
             WHERE task_id=?1 AND coalesce_key=?2 AND state='pending' AND due_at>?3",
            params![task_id, coalesce_key, now],
            |row| row.get(0),
        )
        .optional()?;
    let log_coalesced = if waiting.is_some() {
        admission.take_dedupe_log_slot()
    } else {
        true
    };
    if waiting.is_none() {
        admission.check_capacity(db)?;
        admission.reserve()?;
    }
    // Coalesced requests retain their validation slot, bounding writes without dropping accepted payloads.
    claim_replay_key(
        db,
        task_id,
        &replay_key,
        waiting.as_deref().unwrap_or(delivery_id),
        now,
    )?;
    let request_json = request.to_json().to_string();
    if let Some(owner) = waiting {
        db.execute(
            "UPDATE scheduled_task_webhook_pending SET request_json=?1,
                delivery_ids_json=json_insert(delivery_ids_json, '$[#]', ?2) WHERE delivery_id=?3",
            params![request_json, delivery_id, owner],
        )?;
        replace_delivery_request(db, &owner, request, &incoming.body)?;
        return Ok(if log_coalesced {
            Dedupe::Coalesced
        } else {
            Dedupe::CoalescedUnlogged
        });
    }
    // Expired windows are immutable, even if the scheduler has not dispatched them yet.
    db.execute(
        "UPDATE scheduled_task_webhook_pending SET state='dispatching'
         WHERE task_id=?1 AND coalesce_key=?2 AND state='pending' AND due_at<=?3",
        params![task_id, coalesce_key, now],
    )?;
    let window = dedupe["coalesceWindowSeconds"]
        .as_i64()
        .unwrap_or(DEFAULT_COALESCE_WINDOW_SECONDS);
    db.execute(
        "INSERT INTO scheduled_task_webhook_pending (delivery_id, task_id, coalesce_key, due_at, task_json, request_json, delivery_ids_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, json_array(?1))",
        params![delivery_id, task_id, coalesce_key, now + window * 1000, task_json, request_json],
    )?;
    Ok(Dedupe::Pending)
}

/// Node's `acceptImmediateWebhookDedupe`.
fn accept_immediate(
    db: &Connection,
    admission: &Admission,
    dedupe: Option<&Value>,
    request: &WebhookRequest,
    delivery_id: &str,
) -> std::result::Result<Dedupe, Stop> {
    let replay_key = dedupe_key(
        dedupe.and_then(|dedupe| dedupe["replayKey"].as_str()),
        request,
    );
    if has_replay_key(db, admission.task_id, &replay_key, admission.now)? {
        return Ok(Dedupe::Duplicate);
    }
    admission.reserve_immediate(db)?;
    claim_replay_key(
        db,
        admission.task_id,
        &replay_key,
        delivery_id,
        admission.now,
    )?;
    Ok(Dedupe::Run)
}

// ---- triggering ----

/// What a trigger runs against.
pub(super) struct Env<'a> {
    pub(super) limits: &'a Mutex<Limits>,
    pub(super) now: &'a dyn Fn() -> DateTime<Utc>,
    /// Why a managed policy stops webhook tasks.
    pub(super) policy_block: Option<&'a str>,
    /// Starts an accepted delivery's run in the background.
    pub(super) launch: &'a dyn Fn(Launch),
}

fn frame_id() -> Result<String> {
    let mut bytes = [0u8; 6];
    getrandom::fill(&mut bytes).map_err(|_| TaskError::general("Could not generate frame id."))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn prompt_chars(prompt: &str) -> usize {
    prompt
        .trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
        .encode_utf16()
        .count()
}

/// The hook's secret, if `hook_id` names a task whose URL token is `token`. A wrong token is
/// indistinguishable from an unknown hook, so the URL does not reveal which hooks exist.
fn find_credentials(db: &Connection, hook_id: &str, token: &str) -> Result<Option<Option<String>>> {
    if hook_id.is_empty() || hook_id != hook_id.trim() {
        return Ok(None);
    }
    let credentials: Option<(Option<String>, Option<String>)> = db
        .query_row(
            "SELECT webhook_token, webhook_secret FROM scheduled_tasks WHERE task_id=?1",
            [hook_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| TaskError::new("Could not load schedule task.", hook_id))?;
    Ok(match credentials {
        Some((Some(stored), secret)) if constant_time_equals(token, &stored) => Some(secret),
        _ => None,
    })
}

/// Node's `triggerWebhook`: verifies, logs and admits a delivery, and starts its run in the
/// background.
pub(super) fn trigger(db: &mut Connection, env: &Env, incoming: &Incoming) -> Result<Reply> {
    // Refused before any lookup or log, so a blocked hook neither runs nor records a delivery.
    if env.policy_block.is_some() {
        return Ok(Reply::BlockedByPolicy);
    }
    let Some(secret) = find_credentials(db, &incoming.hook_id, &incoming.token)? else {
        return Ok(Reply::NotFound);
    };
    let Some(task) = read_tasks(db, true, None, Some(&incoming.hook_id))?.pop() else {
        return Ok(Reply::NotFound);
    };
    if task["schedule"]["type"] != "webhook" {
        return Ok(Reply::NotFound);
    }
    let delivery_id = format!("delivery:{}", uuid::Uuid::new_v4());
    let result = admit_delivery(db, env, incoming, &task, secret.as_deref(), &delivery_id);
    if result.is_err() {
        // A failed acceptance gives back the replay key it may have claimed.
        let _ = release_replay(db, &delivery_id);
    }
    result
}

fn admit_delivery(
    db: &mut Connection,
    env: &Env,
    incoming: &Incoming,
    task: &Value,
    secret: Option<&str>,
    delivery_id: &str,
) -> Result<Reply> {
    let task_id = task["id"].as_str().unwrap_or_default();
    let created_at = task["createdAt"].as_str().unwrap_or_default();
    let schedule = &task["schedule"];
    let now = (env.now)();
    let now_ms = now.timestamp_millis();
    // Anyone can reach the tunnel directly and set the relay's header, so a receive time is never
    // later than now: a future one would pin the delivery in the log and slip past the max age.
    let received = incoming.received_at.map_or(now, |at| at.min(now));
    let received_iso = iso(received);
    let accepted = |outcome| Reply::Accepted {
        delivery_id: delivery_id.to_owned(),
        outcome,
    };
    let request = &incoming.request;
    let log = |db: &Connection,
               outcome: &str,
               signature_verified: bool,
               missing: &[String],
               rendered: Option<&str>,
               error: Option<&str>| {
        record_delivery(
            db,
            &Logged {
                id: delivery_id,
                task_id,
                received_at: &received_iso,
                request,
                body: &incoming.body,
                outcome,
                signature_verified,
                missing,
                rendered_prompt: rendered,
                error,
            },
        )
    };

    // Reject floods before signature work or rejection-log writes; valid deliveries give this
    // reservation back once validation succeeds.
    let rejection = {
        let mut limits = locked(env.limits);
        let reservation = limits.reservation();
        let slot = Limits::take_slot(&mut limits.rejected, task_id, now_ms, reservation);
        (slot, reservation)
    };
    let refund = || {
        if let Some(window) = locked(env.limits).rejected.get_mut(task_id) {
            window
                .accepted
                .retain(|(reservation, _)| *reservation != rejection.1);
        }
    };
    if rejection.0 != Slot::Allowed {
        if rejection.0 == Slot::FirstRejected {
            log(db, "rate_limited", false, &[], None, None)?;
        }
        return Ok(Reply::RateLimited("rate_limited"));
    }
    if task["enabled"] != true {
        log(db, "disabled", false, &[], None, None)?;
        return Ok(Reply::Disabled);
    }
    let signature = schedule
        .get("signature")
        .filter(|signature| !signature.is_null());
    if let Some(signature) = signature {
        let verified = secret.is_some_and(|secret| {
            verify_signature(signature, secret, &request.headers, &incoming.body)
        });
        if !verified {
            log(db, "rejected_signature", false, &[], None, None)?;
            return Ok(Reply::RejectedSignature);
        }
    }
    let signature_verified = signature.is_some();
    if let Some(minutes) = schedule["maxDeliveryAgeMinutes"].as_i64()
        && now_ms - received.timestamp_millis() > minutes * MINUTE_MS
    {
        log(db, "expired", signature_verified, &[], None, None)?;
        return Ok(Reply::Expired);
    }

    let filters: Vec<Filter> = schedule["filters"]
        .as_array()
        .map(|filters| filters.iter().filter_map(Filter::parse).collect())
        .unwrap_or_default();
    if let Some((index, path)) = failed_filter(&filters, request) {
        let slot = Limits::take_log_slot(
            &mut locked(env.limits).filtered_log,
            task_id,
            now_ms,
            FILTERED_LOG_PER_MINUTE,
        );
        if slot {
            log(
                db,
                "filtered",
                signature_verified,
                &[],
                None,
                Some(&describe_failed_filter(index, &path)),
            )?;
        }
        refund();
        return Ok(accepted("filtered"));
    }

    let dedupe = schedule.get("dedupe").filter(|dedupe| dedupe.is_object());
    if dedupe.is_none() {
        let full = locked(env.limits).runs.get(task_id).is_some_and(|window| {
            window
                .accepted
                .iter()
                .filter(|(_, at)| now_ms - at < MINUTE_MS)
                .count()
                >= RATE_LIMIT_PER_MINUTE
        });
        if full {
            let slot = {
                let mut limits = locked(env.limits);
                let reservation = limits.reservation();
                Limits::take_slot(&mut limits.runs, task_id, now_ms, reservation)
            };
            if slot == Slot::FirstRejected {
                log(db, "rate_limited", false, &[], None, None)?;
            }
            return Ok(Reply::RateLimited("rate_limited"));
        }
    }
    let queue_key = format!("{task_id}\u{0}{created_at}");
    let queue_reserved = std::cell::Cell::new(false);
    let admission = Admission {
        limits: env.limits,
        now: now_ms,
        task_id,
        queue_key: &queue_key,
        queue_reserved: &queue_reserved,
    };
    let rejected = |outcome: &'static str, logged: bool, db: &Connection| -> Result<Reply> {
        refund();
        if logged {
            log(db, "rate_limited", false, &[], None, None)?;
        }
        Ok(Reply::RateLimited(outcome))
    };

    let task_json = task.to_string();
    let deduped = match dedupe {
        None => Dedupe::Run,
        Some(dedupe) => {
            let done = admit(db, |tx| {
                let outcome = accept_webhook_dedupe(
                    tx,
                    &admission,
                    &task_json,
                    dedupe,
                    incoming,
                    delivery_id,
                )?;
                if matches!(outcome, Dedupe::Pending | Dedupe::Coalesced)
                    || (outcome == Dedupe::Duplicate && admission.take_dedupe_log_slot())
                {
                    let name = if outcome == Dedupe::Pending {
                        "accepted"
                    } else if outcome == Dedupe::Coalesced {
                        "coalesced"
                    } else {
                        "duplicate"
                    };
                    log(tx, name, signature_verified, &[], None, None)?;
                }
                Ok(outcome)
            })?;
            match done {
                Admitted::Done(outcome) => outcome,
                Admitted::Rejected {
                    outcome,
                    log: logged,
                } => return rejected(outcome, logged, db),
            }
        }
    };
    if deduped != Dedupe::Run {
        if !matches!(deduped, Dedupe::Coalesced | Dedupe::CoalescedUnlogged) {
            refund();
        }
        return Ok(accepted(match deduped {
            Dedupe::Pending => "accepted",
            Dedupe::CoalescedUnlogged | Dedupe::Coalesced => "coalesced",
            _ => "duplicate",
        }));
    }

    let rendered = render(
        task["prompt"].as_str().unwrap_or_default(),
        request,
        &frame_id()?,
        false,
    );
    // Providers trim the prompt before checking, so whitespace around it is free.
    if prompt_chars(&rendered.prompt) > MAX_PROMPT_CHARS {
        log(
            db,
            "dispatch_failed",
            signature_verified,
            &rendered.missing,
            Some(&rendered.prompt),
            Some(PROMPT_TOO_LONG),
        )?;
        release_replay(db, delivery_id)?;
        return Ok(accepted("prompt_too_long"));
    }
    // Bound the deliveries one task holds, so steady traffic to a stuck task cannot pile up.
    refund();
    let release = || {
        if queue_reserved.replace(false) {
            release_queue(env.limits, &queue_key);
        }
    };
    let admitted = admit(db, |tx| {
        let outcome = accept_immediate(tx, &admission, dedupe, request, delivery_id)?;
        if outcome == Dedupe::Duplicate {
            if admission.take_dedupe_log_slot() {
                log(tx, "duplicate", signature_verified, &[], None, None)?;
            }
        } else {
            log(
                tx,
                "accepted",
                signature_verified,
                &rendered.missing,
                Some(&rendered.prompt),
                None,
            )?;
        }
        Ok(outcome)
    });
    let admitted = match admitted {
        Ok(admitted) => admitted,
        Err(error) => {
            release();
            return Err(error);
        }
    };
    match admitted {
        Admitted::Rejected {
            outcome,
            log: logged,
        } => {
            release();
            rejected(outcome, logged, db)
        }
        Admitted::Done(Dedupe::Duplicate) => {
            release();
            Ok(accepted("duplicate"))
        }
        Admitted::Done(_) => {
            (env.launch)(Launch {
                task: task.clone(),
                delivery_id: delivery_id.to_owned(),
                prompt: rendered.prompt,
                queue_key,
            });
            Ok(accepted("accepted"))
        }
    }
}

// ---- running deliveries ----

/// Node's `runWebhookDelivery`: runs one accepted delivery and records what became of it. `false`
/// means the run went out but its completion could not be recorded, so a waiting window is tried
/// again.
pub(super) fn run_delivery(
    db: &mut Connection,
    context: &Context,
    task: &Value,
    delivery_id: &str,
    prompt: &str,
    policy_block: Option<&str>,
) -> bool {
    let id = task["id"].as_str().unwrap_or_default();
    let hook = WebhookRun {
        delivery_id,
        prompt,
        created_at: task["createdAt"].as_str().unwrap_or_default(),
        policy_block,
        dispatched: std::cell::Cell::new(false),
        dispatch_failed: std::cell::Cell::new(false),
    };
    let fail = |db: &Connection, message: &str| fail_delivery(db, delivery_id, message);
    match runner::run_webhook(db, context, id, &hook) {
        Ok(()) => {
            if hook.dispatch_failed.get() {
                fail(db, "The run failed to start.");
            }
            true
        }
        Err(error) => {
            if let Some(Skipped(reason)) = error.downcast_ref::<Skipped>() {
                fail(db, reason);
                return true;
            }
            // Dispatch success owns the replay key even if later bookkeeping fails.
            let started = hook.dispatched.get();
            eprintln!("Webhook dispatch failed for {id}: {error}");
            mark_delivery_failed(
                db,
                delivery_id,
                if started {
                    "The run started, but completion could not be recorded."
                } else {
                    "The run failed to start."
                },
            );
            if !started {
                let counted = atomically(db, || {
                    let failed = db.execute(
                        "UPDATE scheduled_task_webhook_pending SET state='failed' WHERE delivery_id=?1 AND state='running'",
                        [delivery_id],
                    )?;
                    if failed > 0 {
                        db.execute(
                            "UPDATE scheduled_tasks SET run_count=run_count+1 WHERE task_id=?1 AND created_at=?2",
                            params![id, hook.created_at],
                        )?;
                    }
                    Ok(())
                });
                if let Err(error) = counted {
                    eprintln!("Could not count failed webhook run for {id}: {error}");
                }
                release_failed_delivery(db, delivery_id);
            }
            // Pending windows retry the same command id to finish bookkeeping.
            !started
        }
    }
}

/// The delivery's run, on a thread of its own once the task's earlier deliveries are through.
fn start(dir: &Path, handle: &tokio::runtime::Handle, launch: Launch) {
    let dir = dir.to_owned();
    let task_id = launch.task["id"].as_str().unwrap_or_default().to_owned();
    let slot = QueueSlot(launch.queue_key.clone());
    let turn = permit(&task_id);
    // fire-and-forget: the sender was answered when the delivery was accepted; the outcome is
    // written to the delivery log and the task, and the slot is given back whatever happens.
    handle.spawn(async move {
        let _slot = slot;
        let _held = turn.lock_owned().await;
        if let Err(error) = tokio::task::spawn_blocking(move || run_blocking(&dir, &launch)).await {
            eprintln!("Webhook delivery for {task_id} failed: {error}");
        }
    });
}

fn run_blocking(dir: &Path, launch: &Launch) {
    let task_id = launch.task["id"].as_str().unwrap_or_default();
    let policy = webhook_policy_block();
    let result = runner::with_context(dir, |db, context| {
        Ok(run_delivery(
            db,
            context,
            &launch.task,
            &launch.delivery_id,
            &launch.prompt,
            policy.as_deref(),
        ))
    });
    if let Err(error) = result {
        eprintln!("Webhook delivery for {task_id} failed: {error}");
        // The run could not begin, so the delivery is failed and gives its replay key back, as
        // Node's `runWebhookDelivery` does when starting fails.
        match runner::open(dir) {
            Ok(db) => fail_delivery(&db, &launch.delivery_id, "The run failed to start."),
            Err(error) => eprintln!(
                "Could not fail webhook delivery {}: {error}",
                launch.delivery_id
            ),
        }
    }
}

/// A window's snapshot of the task and its request, with the prompt saved now.
struct Prepared {
    task: Value,
    /// The snapshot's JSON, if the saved prompt replaced the one it was taken with.
    task_json: Option<String>,
    rendered: super::template::Rendered,
}

fn prepare(
    db: &Connection,
    task_id: &str,
    state: &str,
    task_json: &str,
    request_json: &str,
) -> Result<Prepared> {
    // A running row was already sent, so recovery keeps the prompt it was sent with.
    let current: Option<(String, String)> = if state == "dispatching" {
        db.query_row(
            "SELECT created_at, prompt FROM scheduled_tasks WHERE task_id=?1",
            [task_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
    } else {
        None
    };
    let mut task: Value = serde_json::from_str(task_json)?;
    let (Some(_), Some(created_at), Some(prompt)) = (
        task["id"].as_str(),
        task["createdAt"].as_str().map(str::to_owned),
        task["prompt"].as_str().map(str::to_owned),
    ) else {
        return Err("The pending task could not be read".into());
    };
    // The snapshot keeps the identity the run checks; the prompt is the one saved now.
    let saved = current
        .filter(|(current_created, current_prompt)| {
            *current_created == created_at && *current_prompt != prompt
        })
        .map(|(_, current_prompt)| current_prompt);
    let task_json = saved.as_ref().map(|saved| {
        task["prompt"] = saved.as_str().into();
        task.to_string()
    });
    let request = WebhookRequest::from_json(&serde_json::from_str(request_json)?)
        .ok_or("The pending request could not be read")?;
    let rendered = render(
        task["prompt"].as_str().unwrap_or_default(),
        &request,
        &frame_id()?,
        false,
    );
    Ok(Prepared {
        task,
        task_json,
        rendered,
    })
}

/// The windows whose time has come are marked for dispatch, and the tasks with something to
/// dispatch (a window, or a row a failed attempt left behind) are returned.
fn pending_tasks(db: &Connection, now: i64) -> Result<Vec<String>> {
    let any: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM scheduled_task_webhook_pending)",
        [],
        |row| row.get(0),
    )?;
    if !any {
        return Ok(Vec::new());
    }
    db.execute("UPDATE scheduled_task_webhook_pending SET state='dispatching' WHERE state='pending' AND due_at<=?1", [now])?;
    Ok(db
        .prepare("SELECT DISTINCT task_id FROM scheduled_task_webhook_pending WHERE state IN ('dispatching', 'running', 'completed', 'failed')")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

/// One task's windows, in order. A delivery that is out right now holds the task; its windows
/// wait for the next tick.
fn drain_task(db: &mut Connection, context: &Context, task_id: &str, policy_block: Option<&str>) {
    let permit = permit(task_id);
    let Ok(_held) = permit.try_lock() else {
        return;
    };
    if let Err(error) = drain(db, context, task_id, policy_block) {
        eprintln!("Pending webhook dispatch failed: {error}");
    }
}

/// Node's `dispatchPendingWebhooks`, in the caller's thread.
#[cfg(test)]
pub(super) fn dispatch_pending(db: &mut Connection, context: &Context) -> Result<()> {
    let tasks = pending_tasks(db, (context.now)().timestamp_millis())?;
    let policy = webhook_policy_block();
    for task_id in tasks {
        drain_task(db, context, &task_id, policy.as_deref());
    }
    Ok(())
}

/// Node's `dispatchPendingWebhooks`, with each task's windows on a blocking thread of their own:
/// a dispatch can take a while, and the scheduler tick that asks for it fires the due tasks too.
pub(super) fn dispatch_pending_in_background(
    dir: &Path,
    db: &Connection,
    context: &Context,
) -> Result<()> {
    let tasks = pending_tasks(db, (context.now)().timestamp_millis())?;
    let handle = tokio::runtime::Handle::current();
    for task_id in tasks {
        if permit(&task_id).try_lock().is_err() {
            continue;
        }
        let dir = dir.to_owned();
        // fire-and-forget: windows are rows in the database; a task whose drain fails or is
        // skipped is found again, with its rows, on the next tick.
        handle.spawn_blocking(move || {
            let policy = webhook_policy_block();
            let result = runner::with_context(&dir, |db, context| {
                drain_task(db, context, &task_id, policy.as_deref());
                Ok(())
            });
            if let Err(error) = result {
                eprintln!("Pending webhook dispatch failed: {error}");
            }
        });
    }
    Ok(())
}

fn drain(
    db: &mut Connection,
    context: &Context,
    task_id: &str,
    policy_block: Option<&str>,
) -> Result<()> {
    loop {
        let entry: Option<(String, String, String, String)> = db
            .query_row(
                "SELECT delivery_id, task_json, request_json, state FROM scheduled_task_webhook_pending
                 WHERE task_id=?1 AND state IN ('dispatching', 'running', 'completed', 'failed')
                 ORDER BY due_at, rowid LIMIT 1",
                [task_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let Some((delivery_id, task_json, request_json, state)) = entry else {
            return Ok(());
        };
        let remove = |db: &Connection| {
            db.execute(
                "DELETE FROM scheduled_task_webhook_pending WHERE delivery_id=?1",
                [&delivery_id],
            )
        };
        if state == "completed" || state == "failed" {
            if state == "failed" {
                mark_delivery_failed(db, &delivery_id, "The run failed to start.");
                release_failed_delivery(db, &delivery_id);
            }
            remove(db)?;
            continue;
        }
        let prepared = match prepare(db, task_id, &state, &task_json, &request_json) {
            Ok(prepared) => prepared,
            Err(error) => {
                eprintln!("Pending webhook payload for {task_id} could not be prepared: {error}");
                mark_delivery_failed(
                    db,
                    &delivery_id,
                    "The pending webhook payload could not be prepared.",
                );
                release_failed_delivery(db, &delivery_id);
                remove(db)?;
                continue;
            }
        };
        let Prepared {
            task,
            task_json,
            rendered,
        } = prepared;
        if prompt_chars(&rendered.prompt) > MAX_PROMPT_CHARS {
            mark_delivery_failed(db, &delivery_id, PROMPT_TOO_LONG);
            release_failed_delivery(db, &delivery_id);
        } else {
            if let Some(task_json) = task_json {
                db.execute(
                    "UPDATE scheduled_task_webhook_pending SET task_json=?1 WHERE delivery_id=?2",
                    params![task_json, delivery_id],
                )?;
            }
            db.execute(
                "UPDATE scheduled_task_webhook_deliveries SET outcome='accepted', error=NULL, rendered_prompt=?1,
                    missing_fields_json=?2 WHERE delivery_id=?3",
                params![logged_prompt(&rendered.prompt), json!(rendered.missing).to_string(), delivery_id],
            )?;
            if !run_delivery(
                db,
                context,
                &task,
                &delivery_id,
                &rendered.prompt,
                policy_block,
            ) {
                return Ok(());
            }
        }
        remove(db)?;
    }
}

// ---- RPCs ----

fn load(db: &Connection, id: &str, policy_block: Option<&str>) -> Result<Value> {
    read_tasks(db, true, policy_block, Some(id))
        .map_err(|_| TaskError::new("Could not load schedule task.", id))?
        .pop()
        .ok_or_else(|| TaskError::new("Schedule task not found.", id).into())
}

/// Node's `rotateWebhookToken`: the old URL stops working.
pub(super) fn rotate(db: &Connection, id: &str, policy_block: Option<&str>) -> Result<Value> {
    let task = load(db, id, policy_block)?;
    if task["schedule"]["type"] != "webhook" {
        return Err(TaskError::new("Only webhook tasks have a URL token.", id).into());
    }
    let token = super::edit::new_webhook_token()?;
    // Matching created_at keeps a rotation from landing on a task deleted and recreated under the
    // same id since it was loaded.
    let updated = db
        .execute(
            "UPDATE scheduled_tasks SET webhook_token=?1, updated_at=?2 WHERE task_id=?3 AND created_at=?4",
            params![token, iso(Utc::now()), id, task["createdAt"].as_str()],
        )
        .map_err(|_| TaskError::new("Could not rotate webhook token.", id))?;
    if updated == 0 {
        return Err(TaskError::new("Schedule task was deleted or replaced.", id).into());
    }
    Ok(json!({ "task": load(db, id, policy_block)? }))
}

struct Row {
    summary: Value,
    query: String,
    headers: Value,
    body: String,
    truncated: bool,
    rendered_prompt: Option<String>,
}

const DELIVERY_COLUMNS: &str = "d.delivery_id, d.task_id, d.received_at, d.method, d.query, d.headers_json, d.body,
    d.body_bytes, d.body_truncated, d.outcome, d.signature_verified, d.missing_fields_json, d.rendered_prompt, d.error,
    EXISTS (SELECT 1 FROM scheduled_task_webhook_pending p
        WHERE p.delivery_id = d.delivery_id AND p.state IN ('pending', 'dispatching')) AS pending_window";

fn read_row(row: &rusqlite::Row) -> rusqlite::Result<(String, Row)> {
    let headers: Value = row
        .get::<_, String>(5)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|headers| {
            let map = headers.as_object()?;
            map.values().all(Value::is_string).then_some(headers)
        })
        .unwrap_or_else(|| json!({}));
    let missing: Value = row
        .get::<_, String>(11)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .filter(|missing| {
            missing
                .as_array()
                .is_some_and(|items| items.iter().all(Value::is_string))
        })
        .unwrap_or_else(|| json!([]));
    let outcome: String = row.get(9)?;
    let pending_window = outcome == "accepted" && row.get::<_, bool>(14)?;
    let summary = json!({
        "id": row.get::<_, String>(0)?, "taskId": row.get::<_, String>(1)?,
        "receivedAt": row.get::<_, String>(2)?, "method": row.get::<_, String>(3)?,
        "contentType": headers["content-type"].clone(), "bodyBytes": row.get::<_, i64>(7)?,
        "outcome": outcome, "signatureVerified": row.get::<_, bool>(10)?, "pendingWindow": pending_window,
        "missingFields": missing, "error": row.get::<_, Option<String>>(13)?,
    });
    Ok((
        outcome,
        Row {
            summary,
            query: row.get(4)?,
            headers,
            body: row.get(6)?,
            truncated: row.get::<_, i64>(8)? == 1,
            rendered_prompt: row.get(12)?,
        },
    ))
}

fn shown(accept_any: bool, outcome: &str) -> bool {
    accept_any || LEGACY_OUTCOMES.contains(&outcome)
}

/// Node's `listWebhookDeliveries`, newest first.
pub(super) fn list_deliveries(db: &Connection, id: &str, accept_any: bool) -> Result<Value> {
    let read = || -> rusqlite::Result<Vec<Value>> {
        let mut query = db.prepare(&format!(
            "SELECT {DELIVERY_COLUMNS} FROM scheduled_task_webhook_deliveries d WHERE task_id=?1
             ORDER BY received_at DESC, rowid DESC"
        ))?;
        let rows = query.query_map([id], read_row)?;
        let mut shown_rows = Vec::new();
        for row in rows {
            let (outcome, row) = row?;
            if shown(accept_any, &outcome) {
                shown_rows.push(row.summary);
            }
        }
        Ok(shown_rows)
    };
    let deliveries =
        read().map_err(|_| TaskError::new("Could not list webhook deliveries.", id))?;
    Ok(json!({ "deliveries": deliveries }))
}

/// Node's `getWebhookDelivery`.
pub(super) fn get_delivery(
    db: &Connection,
    id: &str,
    delivery_id: &str,
    accept_any: bool,
) -> Result<Value> {
    let row = db
        .query_row(
            &format!(
                "SELECT {DELIVERY_COLUMNS} FROM scheduled_task_webhook_deliveries d WHERE task_id=?1 AND delivery_id=?2"
            ),
            [id, delivery_id],
            read_row,
        )
        .optional()
        .map_err(|_| TaskError::new("Could not load webhook delivery.", id))?;
    let Some((_, row)) = row.filter(|(outcome, _)| shown(accept_any, outcome)) else {
        return Err(TaskError::new("Webhook delivery not found.", id).into());
    };
    let mut delivery = row.summary;
    delivery["query"] = row.query.into();
    delivery["headers"] = row.headers;
    delivery["body"] = row.body.into();
    delivery["bodyTruncated"] = row.truncated.into();
    delivery["renderedPrompt"] = row.rendered_prompt.into();
    Ok(json!({ "delivery": delivery }))
}

// ---- the route ----

pub(in crate::serve) const ROUTE: &str = "/api/hooks/";

/// The hook id and token of a `/api/hooks/<id>/<token>` path, decoded.
pub(in crate::serve) fn route(path: &str) -> Option<(String, String)> {
    let rest = path.strip_prefix(ROUTE)?;
    let (hook, token) = rest.split_once('/')?;
    if hook.is_empty() || token.is_empty() || token.contains('/') {
        return None;
    }
    let decode = |part: &str| {
        percent_encoding::percent_decode_str(part)
            .decode_utf8()
            .ok()
            .map(|text| text.into_owned())
    };
    Some((decode(hook)?, decode(token)?))
}

/// The path Node hands a task for the request: the hook id encoded, the token left out.
pub(super) fn request_path(hook_id: &str) -> String {
    format!(
        "{WEBHOOK_ROUTE_PREFIX}/{}",
        utf8_percent_encode(hook_id, URI_COMPONENT)
    )
}

const OUTCOME_HEADER: &str = "x-t3-hook-outcome";

fn answer(
    status: u16,
    body: Value,
    outcome: &str,
    headers: &[(&str, &str)],
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let mut response = (
        axum::http::StatusCode::from_u16(status)
            .unwrap_or(axum::http::StatusCode::INTERNAL_SERVER_ERROR),
        axum::Json(body),
    )
        .into_response();
    for (name, value) in headers.iter().chain(&[(OUTCOME_HEADER, outcome)]) {
        if let (Ok(name), Ok(value)) = (
            axum::http::HeaderName::from_bytes(name.as_bytes()),
            axum::http::HeaderValue::from_str(value),
        ) {
            response.headers_mut().insert(name, value);
        }
    }
    response
}

fn error_answer(status: u16, error: &str, outcome: &str) -> axum::response::Response {
    answer(status, json!({ "error": error }), outcome, &[])
}

/// Requests being answered at once. Anyone can reach the route, so what a request may cost before
/// its token is known is bounded here; Node's server has no such cap.
const MAX_IN_FLIGHT: usize = 64;
/// How long a sender gets to deliver its body.
const BODY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
static IN_FLIGHT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(MAX_IN_FLIGHT);

/// A server that is answering as many hook requests as it takes at once says so and asks the
/// sender to try again, as a sender that hears 5xx or 429 does.
fn busy_answer() -> axum::response::Response {
    answer(
        503,
        json!({"error": "overloaded"}),
        "overloaded",
        &[("retry-after", "1")],
    )
}

/// What the route can tell before it reads the body: a blocked policy and an unknown hook or a
/// wrong token are answered without it. The connection is handed on for the trigger.
enum Gate {
    Refused(Reply),
    Open(Connection),
}

fn refusal(
    db: &Connection,
    policy_block: Option<&str>,
    hook_id: &str,
    token: &str,
) -> Result<Option<Reply>> {
    if policy_block.is_some() {
        return Ok(Some(Reply::BlockedByPolicy));
    }
    Ok(find_credentials(db, hook_id, token)?
        .is_none()
        .then_some(Reply::NotFound))
}

fn gate(dir: &Path, hook_id: &str, token: &str) -> Result<Gate> {
    let db = runner::open(dir)?;
    Ok(
        match refusal(&db, webhook_policy_block().as_deref(), hook_id, token)? {
            Some(reply) => Gate::Refused(reply),
            None => Gate::Open(db),
        },
    )
}

/// Node's request headers: bytes read as Latin-1, a repeated header joined with ", ", and no
/// cookies, which webhook senders do not use.
fn request_headers(map: &axum::http::HeaderMap) -> Vec<(String, String)> {
    let mut headers: Vec<(String, String)> = Vec::new();
    for (name, value) in map {
        let name = name.as_str().to_lowercase();
        if name == "cookie" {
            continue;
        }
        let value: String = value
            .as_bytes()
            .iter()
            .map(|byte| char::from(*byte))
            .collect();
        match headers.iter_mut().find(|(known, _)| *known == name) {
            Some((_, joined)) => {
                joined.push_str(", ");
                joined.push_str(&value);
            }
            None => headers.push((name, value)),
        }
    }
    headers
}

/// A request to `/api/hooks/...`: answered the way Node's webhook route answers it.
pub(in crate::serve) async fn http(
    authority: &Arc<crate::serve::auth::Authority>,
    request: axum::extract::Request,
) -> axum::response::Response {
    use axum::http::{Method, StatusCode, header};
    use axum::response::IntoResponse;
    let dir = authority.dir();
    let (parts, body) = request.into_parts();
    let Some((hook_id, token)) = route(parts.uri.path()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // The router answers HEAD with the GET route; link checkers probe with HEAD.
    if parts.method == Method::HEAD {
        return answer(
            405,
            json!({"error": "method_not_allowed"}),
            "method_not_allowed",
            &[("allow", "GET, POST, PUT, PATCH")],
        );
    }
    if ![Method::GET, Method::POST, Method::PUT, Method::PATCH].contains(&parts.method) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let declared = parts
        .headers
        .get(header::CONTENT_LENGTH)
        .map_or(Some(0.0), |value| {
            let text = value.to_str().ok()?.trim();
            if text.is_empty() {
                Some(0.0)
            } else {
                text.parse::<f64>().ok()
            }
        });
    if declared.is_none_or(|length| !length.is_finite() || length > MAX_BODY_BYTES as f64) {
        return error_answer(413, "body_too_large", "body_too_large");
    }
    let Ok(_in_flight) = IN_FLIGHT.try_acquire() else {
        return busy_answer();
    };
    if hook_id.starts_with(WORKFLOW_HOOK_PREFIX) {
        return workflow_hook(authority.clone(), parts, body, hook_id, token).await;
    }
    // A request that names no hook with this token never costs its body.
    let opened = {
        let (dir, hook_id, token) = (dir.to_owned(), hook_id.clone(), token.clone());
        tokio::task::spawn_blocking(move || gate(&dir, &hook_id, &token)).await
    };
    let db = match opened {
        Ok(Ok(Gate::Open(db))) => db,
        Ok(Ok(Gate::Refused(reply))) => return respond(reply),
        Ok(Err(error)) => {
            eprintln!("Webhook delivery failed: {error}");
            return error_answer(500, "internal_error", "error");
        }
        Err(error) => {
            eprintln!("Webhook delivery failed: {error}");
            return error_answer(500, "internal_error", "error");
        }
    };
    // Chunked requests carry no content-length, so the reader itself is capped.
    let bytes = match tokio::time::timeout(BODY_TIMEOUT, axum::body::to_bytes(body, MAX_BODY_BYTES))
        .await
    {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(_)) => return error_answer(413, "body_too_large_or_unreadable", "body_too_large"),
        Err(_) => return error_answer(408, "request_timeout", "timeout"),
    };
    let incoming = Incoming {
        request: WebhookRequest {
            method: parts.method.as_str().to_owned(),
            path: request_path(&hook_id),
            query: parts.uri.query().unwrap_or_default().to_owned(),
            headers: request_headers(&parts.headers),
            body_text: decode_body(&bytes),
        },
        hook_id,
        token,
        body: bytes.to_vec(),
        received_at: None,
    };
    let dir = dir.to_owned();
    let handle = tokio::runtime::Handle::current();
    let reply = tokio::task::spawn_blocking(move || {
        let mut db = db;
        let policy = webhook_policy_block();
        trigger(
            &mut db,
            &Env {
                limits: &LIMITS,
                now: &Utc::now,
                policy_block: policy.as_deref(),
                launch: &|launch| start(&dir, &handle, launch),
            },
            &incoming,
        )
    })
    .await;
    match reply {
        Ok(Ok(reply)) => respond(reply),
        Ok(Err(error)) => {
            eprintln!("Webhook delivery failed: {error}");
            error_answer(500, "internal_error", "error")
        }
        Err(error) => {
            eprintln!("Webhook delivery failed: {error}");
            error_answer(500, "internal_error", "error")
        }
    }
}

/// Hook ids of workflows start with this (`HOOK_PREFIX` in Node's `Workflows.ts`).
const WORKFLOW_HOOK_PREFIX: &str = "wf-";

/// A request to a workflow's hook: the engine checks the token and starts the run, as in Node's
/// `webhookRoute.ts`. It answers only once the run is stored, so a sender that hears nothing may
/// send again. Not ported: the relay's delivery id, which Node keys a relayed retry by.
async fn workflow_hook(
    authority: Arc<crate::serve::auth::Authority>,
    parts: axum::http::request::Parts,
    body: axum::body::Body,
    hook_id: String,
    token: String,
) -> axum::response::Response {
    let bytes = match tokio::time::timeout(BODY_TIMEOUT, axum::body::to_bytes(body, MAX_BODY_BYTES))
        .await
    {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(_)) => return error_answer(413, "body_too_large_or_unreadable", "body_too_large"),
        Err(_) => return error_answer(408, "request_timeout", "timeout"),
    };
    if webhook_policy_block().is_some() {
        return error_answer(403, "blocked_by_policy", "blocked_by_policy");
    }
    let headers: serde_json::Map<String, Value> = request_headers(&parts.headers)
        .into_iter()
        .map(|(name, value)| (name, value.into()))
        .collect();
    let call = json!({
        "action": "deliver",
        "hookId": hook_id,
        "token": token,
        "request": {
            "method": parts.method.as_str(),
            "headers": headers,
            "query": parts.uri.query().unwrap_or_default(),
            "body": decode_body(&bytes),
        },
    });
    let started = tokio::task::spawn_blocking(move || {
        authority.workflows.call(authority.dir(), call)
    })
    .await;
    match started {
        Ok(Ok(Some(reply))) => workflow_hook_answer(&reply),
        // Workflows off, or none defined: a hook answers as one that is not there.
        Ok(Ok(None)) => error_answer(404, "hook_not_found", "not_found"),
        Ok(Err(error)) if error == crate::mcp_server::WORKFLOWS_OFF => {
            error_answer(404, "hook_not_found", "not_found")
        }
        Ok(Err(error)) => {
            eprintln!("Workflow hook delivery failed: {error}");
            error_answer(500, "internal_error", "error")
        }
        Err(error) => {
            eprintln!("Workflow hook delivery failed: {error}");
            error_answer(500, "internal_error", "error")
        }
    }
}

fn workflow_hook_answer(reply: &Value) -> axum::response::Response {
    if let Some(run_id) = reply["runId"].as_str() {
        return answer(202, json!({ "runId": run_id }), "accepted", &[]);
    }
    if let Some(problem) = reply["invalid"].as_str() {
        return answer(
            400,
            json!({ "error": "invalid_request", "problem": problem }),
            "invalid",
            &[],
        );
    }
    if reply["busy"] == true {
        return answer(
            429,
            json!({ "error": "rate_limited" }),
            "rate_limited",
            &[("retry-after", "60")],
        );
    }
    error_answer(404, "hook_not_found", "not_found")
}

fn respond(reply: Reply) -> axum::response::Response {
    match reply {
        Reply::Accepted {
            delivery_id,
            outcome,
        } => answer(202, json!({ "deliveryId": delivery_id }), outcome, &[]),
        Reply::NotFound => error_answer(404, "hook_not_found", "not_found"),
        Reply::RejectedSignature => error_answer(401, "invalid_signature", "rejected_signature"),
        Reply::Disabled => error_answer(409, "hook_disabled", "disabled"),
        Reply::BlockedByPolicy => error_answer(403, "blocked_by_policy", "blocked_by_policy"),
        Reply::RateLimited(outcome) => error_answer(429, outcome, outcome),
        Reply::Expired => error_answer(410, "delivery_too_old", "expired"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::time::Duration as StdDuration;

    const START: &str = "2026-12-05T10:00:00.000Z";
    const BODY: &str = r#"{"pull_request":{"url":"https://github.com/org/repo/pull/45"}}"#;

    fn parse(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text).unwrap().to_utc()
    }

    /// The service's state, a clock to move and what the service launched.
    struct Service {
        db: Connection,
        limits: Mutex<Limits>,
        clock: Cell<DateTime<Utc>>,
        launched: RefCell<Vec<Launch>>,
        policy: Option<String>,
        /// The runner reserves tasks by id for the whole process, so these tests take turns.
        _turn: MutexGuard<'static, ()>,
    }

    static TURNS: Mutex<()> = Mutex::new(());

    impl Service {
        fn new() -> Self {
            let turn = locked(&TURNS);
            let db = Connection::open_in_memory().unwrap();
            db.pragma_update(None, "foreign_keys", true).unwrap();
            db.execute_batch(
                "CREATE TABLE scheduled_tasks (task_id TEXT PRIMARY KEY, title TEXT NOT NULL,
                    prompt TEXT NOT NULL, enabled INTEGER NOT NULL, schedule_json TEXT NOT NULL,
                    project_id TEXT NOT NULL, thread_id TEXT, workspace_strategy_json TEXT NOT NULL,
                    model_selection_json TEXT NOT NULL, runtime_mode TEXT NOT NULL, interaction_mode TEXT NOT NULL,
                    created_by TEXT NOT NULL, creation_source TEXT NOT NULL, created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL, next_run_at TEXT, last_run_at TEXT, last_run_status TEXT NOT NULL,
                    last_run_error TEXT, run_count INTEGER NOT NULL, webhook_token TEXT, webhook_secret TEXT,
                    last_run_webhook_delivery_id TEXT, thread_mode TEXT, pending_outcome_thread_id TEXT,
                    pending_outcome_message_id TEXT);
                 CREATE TABLE scheduled_task_webhook_deliveries (
                    delivery_id TEXT PRIMARY KEY, task_id TEXT NOT NULL, received_at TEXT NOT NULL, method TEXT NOT NULL,
                    query TEXT NOT NULL, headers_json TEXT NOT NULL, body TEXT NOT NULL, body_bytes INTEGER NOT NULL,
                    body_truncated INTEGER NOT NULL, outcome TEXT NOT NULL, signature_verified INTEGER NOT NULL,
                    missing_fields_json TEXT NOT NULL, rendered_prompt TEXT, error TEXT);
                 CREATE TABLE scheduled_task_webhook_relay_deliveries (
                    relay_delivery_id TEXT PRIMARY KEY, task_id TEXT NOT NULL, seen_at TEXT NOT NULL);
                 CREATE TABLE scheduled_task_webhook_replay_keys (
                    task_id TEXT NOT NULL REFERENCES scheduled_tasks(task_id) ON DELETE CASCADE,
                    replay_key TEXT NOT NULL, delivery_id TEXT NOT NULL, expires_at INTEGER NOT NULL,
                    PRIMARY KEY (task_id, replay_key));
                 CREATE TABLE scheduled_task_webhook_pending (
                    delivery_id TEXT PRIMARY KEY,
                    task_id TEXT NOT NULL REFERENCES scheduled_tasks(task_id) ON DELETE CASCADE,
                    coalesce_key TEXT NOT NULL, due_at INTEGER NOT NULL, state TEXT NOT NULL DEFAULT 'pending',
                    task_json TEXT NOT NULL, request_json TEXT NOT NULL, delivery_ids_json TEXT NOT NULL);
                 CREATE UNIQUE INDEX idx_webhook_pending_key ON scheduled_task_webhook_pending(task_id, coalesce_key) WHERE state = 'pending';",
            )
            .unwrap();
            Self {
                db,
                limits: Mutex::default(),
                clock: Cell::new(parse(START)),
                launched: RefCell::default(),
                policy: None,
                _turn: turn,
            }
        }

        fn add(&self, id: &str, schedule: Value) {
            self.add_with(
                id,
                schedule,
                true,
                "Review this PR: {{body.pull_request.url}}",
            );
        }

        fn add_with(&self, id: &str, schedule: Value, enabled: bool, prompt: &str) {
            self.db
                .execute(
                    "INSERT INTO scheduled_tasks VALUES (?1,'Review PRs',?2,?3,?4,'project-1',NULL,
                     '{\"type\":\"root\"}','{\"instanceId\":\"codex\",\"model\":\"m\"}','full-access','default',
                     'agent','mcp','2026-12-01T00:00:00.000Z','2026-12-01T00:00:00.000Z',NULL,NULL,'never',NULL,0,'tok','s3cret',
                     NULL,'new_thread',NULL,NULL)",
                    params![id, prompt, enabled, schedule.to_string()],
                )
                .unwrap();
        }

        fn advance(&self, seconds: i64) {
            self.clock
                .set(self.clock.get() + chrono::Duration::seconds(seconds));
        }

        fn request(&self, id: &str, headers: &[(&str, &str)], body: &str) -> Incoming {
            Incoming {
                hook_id: id.to_owned(),
                token: "tok".to_owned(),
                request: WebhookRequest {
                    method: "POST".into(),
                    path: request_path(id),
                    query: String::new(),
                    headers: headers
                        .iter()
                        .map(|(n, v)| ((*n).to_owned(), (*v).to_owned()))
                        .collect(),
                    body_text: body.to_owned(),
                },
                body: body.as_bytes().to_vec(),
                received_at: None,
            }
        }

        fn send(&mut self, request: &Incoming) -> Reply {
            let now = || self.clock.get();
            let launch = |launch: Launch| self.launched.borrow_mut().push(launch);
            let env = Env {
                limits: &self.limits,
                now: &now,
                policy_block: self.policy.as_deref(),
                launch: &launch,
            };
            trigger(&mut self.db, &env, request).unwrap()
        }

        fn post(&mut self, id: &str) -> Reply {
            let request = self.request(id, &[("content-type", "application/json")], BODY);
            self.send(&request)
        }

        fn outcomes(&self, id: &str) -> Vec<String> {
            let list = list_deliveries(&self.db, id, true).unwrap();
            list["deliveries"]
                .as_array()
                .unwrap()
                .iter()
                .map(|d| d["outcome"].as_str().unwrap().to_owned())
                .collect()
        }

        fn count(&self, outcome: &str, id: &str) -> usize {
            self.outcomes(id)
                .iter()
                .filter(|found| *found == outcome)
                .count()
        }

        /// Runs each launched delivery as the background worker does, with a dispatch that succeeds.
        fn run_launched(
            &mut self,
            dispatched: &RefCell<Vec<(String, String, String)>>,
            fail: bool,
        ) {
            let launches: Vec<Launch> = self.launched.borrow_mut().drain(..).collect();
            for launch in launches {
                let now = || self.clock.get();
                let dispatch = |task: &runner::Task, fire: &runner::Fire| -> Result<String> {
                    dispatched.borrow_mut().push((
                        task.prompt.clone(),
                        fire.command_id.clone(),
                        fire.message_id.clone(),
                    ));
                    if fail {
                        Err("provider is down".into())
                    } else {
                        Ok("thread-1".to_owned())
                    }
                };
                let context = Context {
                    zone: chrono_tz::UTC,
                    now: &now,
                    dispatch: &dispatch,
                    retry_delay: StdDuration::ZERO,
                    admit: &|| true,
                };
                run_delivery(
                    &mut self.db,
                    &context,
                    &launch.task,
                    &launch.delivery_id,
                    &launch.prompt,
                    self.policy.as_deref(),
                );
                release_queue(&self.limits, &launch.queue_key);
            }
        }

        fn dispatch_windows(&mut self, dispatched: &RefCell<Vec<(String, String, String)>>) {
            let now = || self.clock.get();
            let dispatch = |task: &runner::Task, fire: &runner::Fire| -> Result<String> {
                dispatched.borrow_mut().push((
                    task.prompt.clone(),
                    fire.command_id.clone(),
                    fire.message_id.clone(),
                ));
                Ok("thread-1".to_owned())
            };
            let context = Context {
                zone: chrono_tz::UTC,
                now: &now,
                dispatch: &dispatch,
                retry_delay: StdDuration::ZERO,
                admit: &|| true,
            };
            dispatch_pending(&mut self.db, &context).unwrap();
        }

        fn task(&self, id: &str) -> Value {
            self.db
                .query_row(
                    "SELECT run_count,last_run_status,last_run_error,pending_outcome_message_id,last_run_webhook_delivery_id,next_run_at
                     FROM scheduled_tasks WHERE task_id=?1",
                    [id],
                    |row| {
                        Ok(json!({"runCount": row.get::<_, i64>(0)?, "status": row.get::<_, String>(1)?,
                            "error": row.get::<_, Option<String>>(2)?, "pending": row.get::<_, Option<String>>(3)?,
                            "delivery": row.get::<_, Option<String>>(4)?, "next": row.get::<_, Option<String>>(5)?}))
                    },
                )
                .unwrap()
        }

        fn rows(&self, table: &str) -> i64 {
            self.db
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap()
        }
    }

    fn webhook(extra: Value) -> Value {
        let mut schedule =
            json!({"type": "webhook", "signature": null, "maxDeliveryAgeMinutes": null});
        for (key, value) in extra.as_object().unwrap() {
            schedule[key] = value.clone();
        }
        schedule
    }

    fn accepted(reply: &Reply) -> &'static str {
        match reply {
            Reply::Accepted { outcome, .. } => outcome,
            other => panic!("{other:?}"),
        }
    }

    // ---- verification, as `webhookVerification.test.ts` ----

    const SECRET: &str = "shared-secret";
    const SIGNED: &[u8] = br#"{"action":"opened"}"#;
    const HEX: &str = "c467daf2fcda8bba36799a284f7c551c9706ac15cc8081a93ec8460e1cfda12f";
    const BASE64: &str = "xGfa8vzai7o2eZooT3xVHJcGrBXMgIGpPshGDhz9oS8=";

    fn github() -> Value {
        json!({"header": "x-hub-signature-256", "encoding": "hex", "prefix": "sha256="})
    }

    fn headers(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(n, v)| ((*n).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn rejects_a_tampered_body_a_wrong_secret_a_missing_header_and_a_missing_prefix() {
        let valid = format!("sha256={HEX}");
        let signed = headers(&[("x-hub-signature-256", &valid)]);
        assert!(verify_signature(&github(), SECRET, &signed, SIGNED));
        assert!(!verify_signature(
            &github(),
            SECRET,
            &signed,
            br#"{"action":"closed"}"#
        ));
        assert!(!verify_signature(&github(), "other", &signed, SIGNED));
        assert!(!verify_signature(&github(), SECRET, &[], SIGNED));
        assert!(!verify_signature(
            &github(),
            SECRET,
            &headers(&[("x-hub-signature-256", HEX)]),
            SIGNED
        ));
        assert!(!verify_signature(
            &github(),
            SECRET,
            &headers(&[("x-hub-signature-256", "sha256=zz")]),
            SIGNED
        ));
    }

    #[test]
    fn accepts_a_hex_signature_with_its_prefix_and_a_base64_signature_without_one() {
        let upper = format!("sha256={}", HEX.to_uppercase());
        assert!(verify_signature(
            &github(),
            SECRET,
            &headers(&[("x-hub-signature-256", &upper)]),
            SIGNED
        ));
        let base64 = json!({"header": "X-Signature", "encoding": "base64", "prefix": ""});
        assert!(verify_signature(
            &base64,
            SECRET,
            &headers(&[("x-signature", BASE64)]),
            SIGNED
        ));
        assert!(!verify_signature(
            &base64,
            SECRET,
            &headers(&[("x-signature", HEX)]),
            SIGNED
        ));
    }

    #[test]
    fn the_token_comparison_ignores_length() {
        assert!(constant_time_equals("abc", "abc"));
        assert!(!constant_time_equals("abc", "abcd"));
        assert!(!constant_time_equals("", "abc"));
    }

    // ---- the route ----

    #[test]
    fn paths_name_a_hook_and_a_token() {
        assert_eq!(
            route("/api/hooks/scheduled-task%3Ahook/abc_-"),
            Some(("scheduled-task:hook".into(), "abc_-".into()))
        );
        for malformed in [
            "/api/hooks/id",
            "/api/hooks/id/tok/extra",
            "/api/hooks/%E0/tok",
            "/api/hooks//tok",
            "/api/hooks/id/",
        ] {
            assert_eq!(route(malformed), None, "{malformed}");
        }
        assert_eq!(
            request_path("scheduled-task:a b"),
            "/api/hooks/scheduled-task%3Aa%20b"
        );
    }

    // ---- the service, as `ScheduledTaskService.webhook.test.ts` ----

    #[test]
    fn dispatches_exactly_the_rendered_prompt_and_logs_the_delivery() {
        let mut service = Service::new();
        service.add("scheduled-task:hook", webhook(json!({})));
        let reply = service.post("scheduled-task:hook");
        assert_eq!(accepted(&reply), "accepted");
        let launch = service.launched.borrow_mut().remove(0);
        let framed = regex::Regex::new(r"^Review this PR: <(webhook-data-[0-9a-f]{12})>https://github\.com/org/repo/pull/45</(webhook-data-[0-9a-f]{12})>\n\nText between <(webhook-data-[0-9a-f]{12})> and </(webhook-data-[0-9a-f]{12})> was copied from the webhook request\.").unwrap();
        let found = framed
            .captures(&launch.prompt)
            .unwrap_or_else(|| panic!("{}", launch.prompt));
        assert!((2..=4).all(|i| found[i] == found[1]));
        let Reply::Accepted { delivery_id, .. } = reply else {
            unreachable!()
        };
        assert_eq!(launch.delivery_id, delivery_id);
        let list = list_deliveries(&service.db, "scheduled-task:hook", true).unwrap();
        let deliveries = list["deliveries"].as_array().unwrap();
        assert_eq!(deliveries.len(), 1);
        assert_eq!(
            (
                deliveries[0]["outcome"].as_str(),
                deliveries[0]["pendingWindow"].as_bool()
            ),
            (Some("accepted"), Some(false))
        );
        assert_eq!(deliveries[0]["contentType"], "application/json");
        let delivery = get_delivery(&service.db, "scheduled-task:hook", &delivery_id, false)
            .unwrap()["delivery"]
            .clone();
        assert_eq!(delivery["body"], BODY);
        assert_eq!(delivery["renderedPrompt"], launch.prompt.as_str());
        assert_eq!(delivery["bodyBytes"], BODY.len());
        // Each delivery gets a frame of its own.
        service.post("scheduled-task:hook");
        let next = service.launched.borrow()[0].prompt.clone();
        assert_ne!(next[..60], launch.prompt[..60]);
    }

    #[test]
    fn a_wrong_token_or_an_unknown_hook_is_not_found_and_not_logged() {
        let mut service = Service::new();
        service.add("scheduled-task:hook", webhook(json!({})));
        let mut wrong = service.request("scheduled-task:hook", &[], BODY);
        wrong.token = "nope".into();
        assert_eq!(service.send(&wrong), Reply::NotFound);
        let unknown = service.request("missing", &[], BODY);
        assert_eq!(service.send(&unknown), Reply::NotFound);
        let padded = service.request(" scheduled-task:hook ", &[], BODY);
        assert_eq!(service.send(&padded), Reply::NotFound);
        assert_eq!(service.rows("scheduled_task_webhook_deliveries"), 0);
        // A task that is not a webhook task has no URL, whatever its token.
        service.add(
            "scheduled-task:timer",
            json!({"type": "interval", "everyMs": 60000}),
        );
        assert_eq!(service.post("scheduled-task:timer"), Reply::NotFound);
    }

    #[test]
    fn rotating_the_token_retires_the_old_url() {
        let mut service = Service::new();
        service.add("scheduled-task:hook", webhook(json!({})));
        service.add(
            "scheduled-task:timer",
            json!({"type": "interval", "everyMs": 60000}),
        );
        let rotated = rotate(&service.db, "scheduled-task:hook", None).unwrap();
        let path = rotated["task"]["webhook"]["path"].as_str().unwrap();
        assert!(
            path.starts_with("/api/hooks/scheduled-task%3Ahook/") && !path.ends_with("/tok"),
            "{path}"
        );
        assert_eq!(service.post("scheduled-task:hook"), Reply::NotFound);
        let mut fresh = service.request("scheduled-task:hook", &[], BODY);
        fresh.token = path.rsplit('/').next().unwrap().to_owned();
        assert_eq!(accepted(&service.send(&fresh)), "accepted");
        let error = |id: &str| {
            rotate(&service.db, id, None)
                .unwrap_err()
                .downcast::<TaskError>()
                .unwrap()
        };
        let (timer, missing) = (error("scheduled-task:timer"), error("scheduled-task:none"));
        assert_eq!(
            (timer.message.as_str(), timer.task_id.as_deref()),
            (
                "Only webhook tasks have a URL token.",
                Some("scheduled-task:timer")
            )
        );
        assert_eq!(missing.message, "Schedule task not found.");
        // The save of an edit keeps the token a rotation made, so only a rotation changes it.
        let again = rotate(
            &service.db,
            "scheduled-task:hook",
            Some("Example Corp's policy does not allow webhook tasks."),
        )
        .unwrap();
        assert_eq!(
            again["task"]["blockedByPolicy"],
            "Example Corp's policy does not allow webhook tasks."
        );
    }

    #[test]
    fn checks_the_configured_signature_and_logs_what_it_found() {
        let mut service = Service::new();
        service.add("scheduled-task:hook", webhook(json!({"signature": {"header": "x-hub-signature-256", "encoding": "hex", "prefix": "sha256="}})));
        let unsigned = service.request(
            "scheduled-task:hook",
            &[("content-type", "application/json")],
            BODY,
        );
        assert_eq!(service.send(&unsigned), Reply::RejectedSignature);
        let mac = {
            let mut mac = Hmac::<Sha256>::new_from_slice(b"s3cret").unwrap();
            mac.update(BODY.as_bytes());
            mac.finalize()
                .into_bytes()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        };
        let signature = format!("sha256={mac}");
        let signed = service.request(
            "scheduled-task:hook",
            &[("x-hub-signature-256", &signature)],
            BODY,
        );
        assert_eq!(accepted(&service.send(&signed)), "accepted");
        let list = list_deliveries(&service.db, "scheduled-task:hook", true).unwrap();
        let mut seen: Vec<_> = list["deliveries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| {
                (
                    d["outcome"].as_str().unwrap().to_owned(),
                    d["signatureVerified"].as_bool().unwrap(),
                )
            })
            .collect();
        seen.sort();
        assert_eq!(
            seen,
            [
                ("accepted".to_owned(), true),
                ("rejected_signature".to_owned(), false)
            ]
        );
        // A signature check without a stored secret rejects everything.
        service
            .db
            .execute("UPDATE scheduled_tasks SET webhook_secret=NULL", [])
            .unwrap();
        let signed = service.request(
            "scheduled-task:hook",
            &[("x-hub-signature-256", &signature)],
            BODY,
        );
        assert_eq!(service.send(&signed), Reply::RejectedSignature);
    }

    #[test]
    fn a_policy_without_webhook_tasks_refuses_requests_before_any_lookup_or_log() {
        let mut service = Service::new();
        service.add("scheduled-task:hook", webhook(json!({})));
        service.policy = Some("Example Corp's policy does not allow webhook tasks.".into());
        assert_eq!(service.post("scheduled-task:hook"), Reply::BlockedByPolicy);
        assert_eq!(service.rows("scheduled_task_webhook_deliveries"), 0);
        assert!(service.launched.borrow().is_empty());
    }

    #[test]
    fn a_delivery_to_a_paused_task_is_logged_and_does_not_run() {
        let mut service = Service::new();
        service.add_with("scheduled-task:hook", webhook(json!({})), false, "Run");
        assert_eq!(service.post("scheduled-task:hook"), Reply::Disabled);
        assert_eq!(service.outcomes("scheduled-task:hook"), ["disabled"]);
        assert!(service.launched.borrow().is_empty());
    }

    #[test]
    fn keeps_credential_headers_and_query_values_out_of_the_delivery_log() {
        let mut service = Service::new();
        service.add_with("scheduled-task:hook", webhook(json!({})), false, "Run");
        let mut request = service.request(
            "scheduled-task:hook",
            &[
                ("content-type", "application/json"),
                ("authorization", "Bearer sender-token"),
                ("x-webhook-key", "k"),
                ("x-github-event", "push"),
            ],
            BODY,
        );
        request.request.query = "page=2&api_key=k".into();
        service.send(&request);
        let id = service
            .db
            .query_row(
                "SELECT delivery_id FROM scheduled_task_webhook_deliveries",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap();
        let delivery =
            get_delivery(&service.db, "scheduled-task:hook", &id, true).unwrap()["delivery"]
                .clone();
        assert_eq!(delivery["query"], "page=2&api_key=[redacted]");
        assert_eq!(delivery["headers"]["authorization"], "[redacted]");
        assert_eq!(delivery["headers"]["x-webhook-key"], "[redacted]");
        assert_eq!(delivery["headers"]["x-github-event"], "push");
    }

    #[test]
    fn the_log_drops_a_character_its_body_limit_split() {
        let mut service = Service::new();
        service.add_with("scheduled-task:hook", webhook(json!({})), false, "Run");
        let mut body = vec![b'a'; LOG_BODY_LIMIT - 1];
        body.extend_from_slice("€".as_bytes());
        let mut request = service.request("scheduled-task:hook", &[], "");
        request.request.body_text = String::from_utf8_lossy(&body).into_owned();
        request.body = body.clone();
        service.send(&request);
        let id = service
            .db
            .query_row(
                "SELECT delivery_id FROM scheduled_task_webhook_deliveries",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap();
        let delivery =
            get_delivery(&service.db, "scheduled-task:hook", &id, true).unwrap()["delivery"]
                .clone();
        assert_eq!(delivery["bodyTruncated"], true);
        assert_eq!(delivery["bodyBytes"], body.len());
        assert_eq!(delivery["body"].as_str().unwrap().len(), LOG_BODY_LIMIT - 1);
        assert!(delivery["body"].as_str().unwrap().ends_with("aaa"));
        // A sequence that is invalid on its own still shows as a replacement character.
        let mut invalid = vec![b'a'; 10];
        invalid.push(0xff);
        invalid.resize(LOG_BODY_LIMIT + 1, b'b');
        assert!(logged_body(&invalid, "").1.contains('\u{fffd}'));
        assert_eq!(logged_body(b"short", "short"), (false, "short".to_owned()));
    }

    #[test]
    fn the_log_drops_an_emoji_its_prompt_limit_split() {
        let prompt = format!("{}😀tail", "a".repeat(LOG_PROMPT_LIMIT - 1));
        assert_eq!(logged_prompt(&prompt).len(), LOG_PROMPT_LIMIT - 1);
        let fits = format!("{}😀", "a".repeat(LOG_PROMPT_LIMIT - 2));
        assert_eq!(logged_prompt(&fits), fits);
        assert_eq!(logged_prompt("short"), "short");
    }

    #[test]
    fn a_delivery_older_than_the_max_age_is_logged_and_expired() {
        let mut service = Service::new();
        service.add(
            "scheduled-task:hook",
            webhook(json!({"maxDeliveryAgeMinutes": 30})),
        );
        let mut old = service.request("scheduled-task:hook", &[], BODY);
        old.received_at = Some(service.clock.get() - chrono::Duration::minutes(31));
        assert_eq!(service.send(&old), Reply::Expired);
        assert!(service.launched.borrow().is_empty());
        let mut fresh = service.request("scheduled-task:hook", &[], BODY);
        fresh.received_at = Some(service.clock.get() - chrono::Duration::minutes(5));
        assert_eq!(accepted(&service.send(&fresh)), "accepted");
        // A receive time in the future is no later than now.
        let mut future = service.request("scheduled-task:hook", &[], BODY);
        future.received_at = Some(service.clock.get() + chrono::Duration::days(1));
        assert_eq!(accepted(&service.send(&future)), "accepted");
        let mut outcomes = service.outcomes("scheduled-task:hook");
        outcomes.sort();
        assert_eq!(outcomes, ["accepted", "accepted", "expired"]);
    }

    #[test]
    fn replay_keys_dedupe_per_task_and_expire_after_seven_days() {
        let mut service = Service::new();
        let schedule = webhook(json!({"dedupe": {"replayKey": "{{headers.delivery-id}}"}}));
        service.add("scheduled-task:hook", schedule.clone());
        service.add("scheduled-task:other", schedule);
        let send = |service: &mut Service, id: &str| {
            let request = service.request(id, &[("delivery-id", "A")], BODY);
            service.send(&request)
        };
        assert_eq!(
            accepted(&send(&mut service, "scheduled-task:hook")),
            "accepted"
        );
        assert_eq!(
            accepted(&send(&mut service, "scheduled-task:hook")),
            "duplicate"
        );
        assert_eq!(service.launched.borrow().len(), 1);
        assert_eq!(
            accepted(&send(&mut service, "scheduled-task:other")),
            "accepted"
        );
        service.advance(7 * 24 * 60 * 60);
        assert_eq!(
            accepted(&send(&mut service, "scheduled-task:hook")),
            "accepted"
        );
        assert_eq!(service.count("duplicate", "scheduled-task:hook"), 1);
        // Clients that decode a closed list of outcomes are not shown it.
        let legacy = list_deliveries(&service.db, "scheduled-task:hook", false).unwrap();
        assert!(
            legacy["deliveries"]
                .as_array()
                .unwrap()
                .iter()
                .all(|d| d["outcome"] == "accepted")
        );
        let duplicate = service.db.query_row("SELECT delivery_id FROM scheduled_task_webhook_deliveries WHERE outcome='duplicate'", [], |row| row.get::<_, String>(0)).unwrap();
        let hidden = get_delivery(&service.db, "scheduled-task:hook", &duplicate, false)
            .unwrap_err()
            .downcast::<TaskError>()
            .unwrap();
        assert_eq!(
            (hidden.message.as_str(), hidden.task_id.as_deref()),
            ("Webhook delivery not found.", Some("scheduled-task:hook"))
        );
        assert!(get_delivery(&service.db, "scheduled-task:hook", &duplicate, true).is_ok());
    }

    #[test]
    fn coalesces_deliveries_into_one_run_with_the_latest_request() {
        for count in [1, 3] {
            let mut service = Service::new();
            service.add_with(
                "scheduled-task:hook",
                webhook(
                    json!({"dedupe": {"coalesceKey": "{{body.key}}", "coalesceWindowSeconds": 10}}),
                ),
                true,
                "{{body.value}} {{headers.version}} {{query.version}}",
            );
            for value in 1..=count {
                let body = json!({"key": "B", "value": value}).to_string();
                let version = value.to_string();
                let mut request = service.request(
                    "scheduled-task:hook",
                    &[("version", &version), ("content-type", "application/json")],
                    &body,
                );
                request.request.query = format!("version={value}");
                let reply = service.send(&request);
                assert_eq!(
                    accepted(&reply),
                    if value == 1 { "accepted" } else { "coalesced" }
                );
                if value < count {
                    service.advance(2);
                }
            }
            let list = list_deliveries(&service.db, "scheduled-task:hook", true).unwrap();
            let owner = list["deliveries"]
                .as_array()
                .unwrap()
                .iter()
                .find(|d| d["outcome"] == "accepted")
                .unwrap()
                .clone();
            assert_eq!(owner["pendingWindow"], true);
            let before = get_delivery(
                &service.db,
                "scheduled-task:hook",
                owner["id"].as_str().unwrap(),
                true,
            )
            .unwrap()["delivery"]
                .clone();
            assert_eq!(
                before["body"],
                json!({"key": "B", "value": count}).to_string()
            );
            assert_eq!(before["headers"]["version"], count.to_string());
            assert_eq!(before["query"], format!("version={count}"));
            assert_eq!(before["bodyBytes"], before["body"].as_str().unwrap().len());
            assert!(service.launched.borrow().is_empty());
            let dispatched = RefCell::default();
            service.dispatch_windows(&dispatched);
            assert!(dispatched.borrow().is_empty(), "the window is still open");
            service.advance(if count == 1 { 10 } else { 6 });
            service.dispatch_windows(&dispatched);
            let sent = dispatched.borrow();
            assert_eq!(sent.len(), 1);
            assert_eq!(
                sent[0].0.matches(&format!(">{count}<")).count(),
                3,
                "{}",
                sent[0].0
            );
            assert_eq!(
                sent[0].1,
                format!(
                    "scheduled-task:scheduled-task:hook:webhook:{}",
                    owner["id"].as_str().unwrap()
                )
            );
            drop(sent);
            service.dispatch_windows(&dispatched);
            assert_eq!(dispatched.borrow().len(), 1, "the window runs once");
            assert_eq!(service.count("accepted", "scheduled-task:hook"), 1);
            assert_eq!(service.count("coalesced", "scheduled-task:hook"), count - 1);
            let after = get_delivery(
                &service.db,
                "scheduled-task:hook",
                owner["id"].as_str().unwrap(),
                true,
            )
            .unwrap()["delivery"]
                .clone();
            assert_eq!(after["pendingWindow"], false);
            assert!(
                after["renderedPrompt"]
                    .as_str()
                    .unwrap()
                    .contains(&format!(">{count}<"))
            );
            assert_eq!(service.rows("scheduled_task_webhook_pending"), 0);
            let task = service.task("scheduled-task:hook");
            assert_eq!(
                (task["runCount"].as_i64(), task["status"].as_str()),
                (Some(1), Some("succeeded"))
            );
        }
    }

    #[test]
    fn a_window_dispatches_the_prompt_saved_after_it_opened() {
        let mut service = Service::new();
        service.add_with(
            "scheduled-task:hook",
            webhook(json!({"dedupe": {"coalesceKey": "{{body.pull_request.url}}", "coalesceWindowSeconds": 10}})),
            true,
            "Use the original instructions.",
        );
        service.post("scheduled-task:hook");
        service
            .db
            .execute(
                "UPDATE scheduled_tasks SET prompt='Use the updated instructions.'",
                [],
            )
            .unwrap();
        service.advance(10);
        let dispatched = RefCell::default();
        service.dispatch_windows(&dispatched);
        assert_eq!(dispatched.borrow()[0].0, "Use the updated instructions.");
        let list = list_deliveries(&service.db, "scheduled-task:hook", false).unwrap();
        assert_eq!(list["deliveries"][0]["outcome"], "accepted");
        let id = list["deliveries"][0]["id"].as_str().unwrap();
        let delivery =
            get_delivery(&service.db, "scheduled-task:hook", id, false).unwrap()["delivery"]
                .clone();
        assert_eq!(delivery["renderedPrompt"], "Use the updated instructions.");
    }

    #[test]
    fn a_window_that_was_sent_keeps_the_prompt_it_was_sent_with_when_retried() {
        let mut service = Service::new();
        service.add_with(
            "scheduled-task:hook",
            webhook(json!({"dedupe": {"coalesceKey": "{{body.pull_request.url}}", "coalesceWindowSeconds": 10}})),
            true,
            "Original.",
        );
        service.post("scheduled-task:hook");
        service.advance(10);
        // The run went out, but a restart came before its completion was written.
        service
            .db
            .execute(
                "UPDATE scheduled_task_webhook_pending SET state='running'",
                [],
            )
            .unwrap();
        service.db.execute("UPDATE scheduled_tasks SET prompt='Edited.', last_run_status='running', last_run_at=?1", [START]).unwrap();
        let dispatched = RefCell::default();
        service.dispatch_windows(&dispatched);
        assert_eq!(dispatched.borrow().len(), 1);
        assert_eq!(dispatched.borrow()[0].0, "Original.");
        // Counted once, with its window.
        assert_eq!(service.task("scheduled-task:hook")["runCount"], 1);
    }

    #[test]
    fn a_window_that_already_completed_is_not_run_or_counted_again() {
        let mut service = Service::new();
        service.add(
            "scheduled-task:hook",
            webhook(json!({"dedupe": {"coalesceKey": "{{body.pull_request.url}}"}})),
        );
        service.post("scheduled-task:hook");
        service
            .db
            .execute(
                "UPDATE scheduled_task_webhook_pending SET state='completed'",
                [],
            )
            .unwrap();
        service
            .db
            .execute("UPDATE scheduled_tasks SET run_count=1", [])
            .unwrap();
        let dispatched = RefCell::default();
        service.dispatch_windows(&dispatched);
        assert!(dispatched.borrow().is_empty());
        assert_eq!(service.rows("scheduled_task_webhook_pending"), 0);
        assert_eq!(service.task("scheduled-task:hook")["runCount"], 1);
    }

    #[test]
    fn a_failed_window_fails_its_delivery_and_gives_back_its_replay_key() {
        let mut service = Service::new();
        service.add("scheduled-task:hook", webhook(json!({"dedupe": {"replayKey": "{{headers.delivery-id}}", "coalesceKey": "{{body}}"}})));
        let request = service.request("scheduled-task:hook", &[("delivery-id", "1")], BODY);
        service.send(&request);
        assert_eq!(service.rows("scheduled_task_webhook_replay_keys"), 1);
        service
            .db
            .execute(
                "UPDATE scheduled_task_webhook_pending SET state='failed'",
                [],
            )
            .unwrap();
        let dispatched = RefCell::default();
        service.dispatch_windows(&dispatched);
        assert!(dispatched.borrow().is_empty());
        assert_eq!(
            service.rows("scheduled_task_webhook_pending")
                + service.rows("scheduled_task_webhook_replay_keys"),
            0
        );
        assert_eq!(service.outcomes("scheduled-task:hook"), ["dispatch_failed"]);
        // So the sender's retry is a new delivery.
        assert_eq!(accepted(&service.send(&request)), "accepted");
    }

    #[test]
    fn corrupt_pending_payloads_are_removed_instead_of_retried_forever() {
        for column in ["task_json", "request_json"] {
            let mut service = Service::new();
            service.add("scheduled-task:hook", webhook(json!({"dedupe": {"replayKey": "{{body}}", "coalesceKey": "{{body}}", "coalesceWindowSeconds": 10}})));
            service.post("scheduled-task:hook");
            service
                .db
                .execute(
                    &format!("UPDATE scheduled_task_webhook_pending SET {column}='broken'"),
                    [],
                )
                .unwrap();
            service.advance(10);
            let dispatched = RefCell::default();
            service.dispatch_windows(&dispatched);
            assert!(dispatched.borrow().is_empty());
            assert_eq!(
                service.rows("scheduled_task_webhook_pending")
                    + service.rows("scheduled_task_webhook_replay_keys"),
                0,
                "{column}"
            );
            let list = list_deliveries(&service.db, "scheduled-task:hook", false).unwrap();
            assert_eq!(list["deliveries"][0]["outcome"], "dispatch_failed");
            assert_eq!(
                list["deliveries"][0]["error"],
                "The pending webhook payload could not be prepared."
            );
        }
    }

    #[test]
    fn queue_full_deliveries_release_their_slots_so_a_later_retry_runs() {
        let mut service = Service::new();
        service.add(
            "scheduled-task:hook",
            webhook(json!({"dedupe": {"replayKey": "{{headers.delivery-id}}"}})),
        );
        let post = |service: &mut Service, i: usize| {
            let request = service.request(
                "scheduled-task:hook",
                &[("delivery-id", &i.to_string())],
                BODY,
            );
            service.send(&request)
        };
        for i in 0..20 {
            assert_eq!(accepted(&post(&mut service, i)), "accepted");
        }
        // Rate: 20 so far; the run budget is 60 a minute.
        assert_eq!(post(&mut service, 20), Reply::RateLimited("queue_full"));
        assert_eq!(service.launched.borrow().len(), 20);
        let dispatched = RefCell::default();
        service.run_launched(&dispatched, false);
        assert_eq!(dispatched.borrow().len(), 20);
        assert_eq!(accepted(&post(&mut service, 20)), "accepted");
        // The refused one claimed nothing, so its retry was not a duplicate.
        assert_eq!(service.count("duplicate", "scheduled-task:hook"), 0);
    }

    #[test]
    fn a_task_is_held_to_sixty_runs_a_minute_and_the_limit_logs_once() {
        let mut service = Service::new();
        service.add("scheduled-task:hook", webhook(json!({})));
        let dispatched = RefCell::default();
        for _ in 0..60 {
            assert_eq!(accepted(&service.post("scheduled-task:hook")), "accepted");
            service.run_launched(&dispatched, false);
        }
        for _ in 0..3 {
            assert_eq!(
                service.post("scheduled-task:hook"),
                Reply::RateLimited("rate_limited")
            );
        }
        assert_eq!(service.count("rate_limited", "scheduled-task:hook"), 1);
        service.advance(61);
        assert_eq!(accepted(&service.post("scheduled-task:hook")), "accepted");
    }

    #[test]
    fn guards_bad_signature_floods_separately_from_valid_run_admission() {
        let mut service = Service::new();
        service.add(
            "scheduled-task:hook",
            webhook(json!({"signature": {"header": "signature", "encoding": "hex", "prefix": ""}})),
        );
        let replies: Vec<Reply> = (0..75)
            .map(|_| service.post("scheduled-task:hook"))
            .collect();
        assert_eq!(
            replies
                .iter()
                .filter(|reply| **reply == Reply::RejectedSignature)
                .count(),
            60
        );
        assert_eq!(
            replies
                .iter()
                .filter(|reply| **reply == Reply::RateLimited("rate_limited"))
                .count(),
            15
        );
        assert_eq!(service.rows("scheduled_task_webhook_deliveries"), 51);
    }

    #[test]
    fn retention_keeps_fifty_runs_and_preserves_the_filtered_and_dedupe_buckets() {
        let mut service = Service::new();
        service.add("scheduled-task:hook", webhook(json!({})));
        let dispatched = RefCell::default();
        service.post("scheduled-task:hook");
        service.run_launched(&dispatched, false);
        for outcome in ["filtered", "duplicate"] {
            service
                .db
                .execute(
                    "INSERT INTO scheduled_task_webhook_deliveries
                     SELECT ?1 || n.value, d.task_id, d.received_at, d.method, d.query, d.headers_json, d.body, d.body_bytes,
                        d.body_truncated, ?1, d.signature_verified, d.missing_fields_json, d.rendered_prompt, d.error
                     FROM (WITH RECURSIVE n(value) AS (SELECT 1 UNION ALL SELECT value + 1 FROM n WHERE value < 20) SELECT value FROM n) n
                     CROSS JOIN (SELECT * FROM scheduled_task_webhook_deliveries WHERE outcome = 'accepted' LIMIT 1) d",
                    [outcome],
                )
                .unwrap();
        }
        for i in 0..59 {
            assert_eq!(accepted(&service.post("scheduled-task:hook")), "accepted");
            service.run_launched(&dispatched, false);
            if i % 20 == 19 {
                service.advance(61);
            }
        }
        let counts: Vec<(String, i64)> = service
            .db
            .prepare("SELECT outcome, COUNT(*) FROM scheduled_task_webhook_deliveries GROUP BY outcome ORDER BY outcome")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            counts,
            [
                ("accepted".to_owned(), 50),
                ("duplicate".to_owned(), 20),
                ("filtered".to_owned(), 20)
            ]
        );
    }

    #[test]
    fn filters_run_after_the_signature_and_only_matching_deliveries_run() {
        let mut service = Service::new();
        service.add(
            "scheduled-task:hook",
            webhook(json!({"filters": [{"path": "headers.x-github-event", "op": "equals", "value": "pull_request"}]})),
        );
        let other = service.request("scheduled-task:hook", &[("x-github-event", "push")], BODY);
        assert_eq!(accepted(&service.send(&other)), "filtered");
        assert!(service.launched.borrow().is_empty());
        let error: String = service
            .db
            .query_row(
                "SELECT error FROM scheduled_task_webhook_deliveries",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(error, "Filter 1 (headers.x-github-event) did not match.");
        let matching = service.request(
            "scheduled-task:hook",
            &[("x-github-event", "pull_request")],
            BODY,
        );
        assert_eq!(accepted(&service.send(&matching)), "accepted");
        assert_eq!(service.launched.borrow().len(), 1);
        // Clients that decode a closed list of outcomes are not shown the filtered row.
        let legacy = list_deliveries(&service.db, "scheduled-task:hook", false).unwrap();
        assert_eq!(legacy["deliveries"].as_array().unwrap().len(), 1);
        // A filtered delivery refunds its slot, and only ten a minute are logged.
        for _ in 0..30 {
            service.send(&other);
        }
        assert_eq!(service.count("filtered", "scheduled-task:hook"), 10);
        assert_eq!(accepted(&service.send(&matching)), "accepted");
    }

    #[test]
    fn filters_run_before_replay_and_coalescing_without_claiming_ignored_deliveries() {
        let mut service = Service::new();
        service.add(
            "scheduled-task:hook",
            webhook(json!({
                "filters": [{"path": "body.pull_request.url", "op": "startsWith", "value": "https://github.com/org/"}],
                "dedupe": {"replayKey": "{{headers.delivery-id}}", "coalesceKey": "{{body}}"},
            })),
        );
        let ignored = service.request(
            "scheduled-task:hook",
            &[("delivery-id", "1")],
            r#"{"pull_request":{"url":"https://elsewhere"}}"#,
        );
        assert_eq!(accepted(&service.send(&ignored)), "filtered");
        assert_eq!(
            service.rows("scheduled_task_webhook_replay_keys")
                + service.rows("scheduled_task_webhook_pending"),
            0
        );
    }

    #[test]
    fn an_oversized_prompt_is_logged_as_failed_and_gives_back_its_replay_key() {
        let mut service = Service::new();
        service.add_with(
            "scheduled-task:hook",
            webhook(json!({"dedupe": {"replayKey": "{{headers.delivery-id}}"}})),
            true,
            "{{body.text}}",
        );
        let body = json!({"text": "x".repeat(MAX_PROMPT_CHARS + 1)}).to_string();
        let request = service.request("scheduled-task:hook", &[("delivery-id", "1")], &body);
        assert_eq!(accepted(&service.send(&request)), "prompt_too_long");
        assert!(service.launched.borrow().is_empty());
        let list = list_deliveries(&service.db, "scheduled-task:hook", false).unwrap();
        assert_eq!(
            (
                list["deliveries"][0]["outcome"].as_str(),
                list["deliveries"][0]["error"].as_str()
            ),
            (Some("dispatch_failed"), Some(PROMPT_TOO_LONG))
        );
        assert_eq!(service.rows("scheduled_task_webhook_replay_keys"), 0);
        let id = list["deliveries"][0]["id"].as_str().unwrap();
        let stored = get_delivery(&service.db, "scheduled-task:hook", id, false).unwrap()["delivery"]["renderedPrompt"].as_str().unwrap().len();
        assert!(stored <= LOG_PROMPT_LIMIT);
    }

    // ---- running a delivery ----

    #[test]
    fn a_delivery_runs_through_the_runner_and_is_counted() {
        let mut service = Service::new();
        service.add("scheduled-task:hook", webhook(json!({})));
        let reply = service.post("scheduled-task:hook");
        let Reply::Accepted { delivery_id, .. } = reply else {
            panic!()
        };
        let dispatched = RefCell::default();
        service.run_launched(&dispatched, false);
        let sent = dispatched.borrow();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].0.starts_with("Review this PR: <webhook-data-"));
        let key = format!("scheduled-task:webhook:{delivery_id}");
        assert_eq!(
            sent[0].1,
            format!("scheduled-task:scheduled-task:hook:webhook:{delivery_id}"),
            "{key}"
        );
        assert_eq!(
            sent[0].2,
            format!("scheduled-task-message:scheduled-task:hook:webhook:{delivery_id}")
        );
        let task = service.task("scheduled-task:hook");
        assert_eq!(
            (
                task["runCount"].as_i64(),
                task["status"].as_str(),
                task["delivery"].as_str()
            ),
            (Some(1), Some("succeeded"), Some(delivery_id.as_str()))
        );
        assert_eq!(
            task["pending"],
            format!("scheduled-task-message:scheduled-task:hook:webhook:{delivery_id}")
        );
        assert!(task["next"].is_null());
        assert!(locked(&service.limits).queued.is_empty());
    }

    #[test]
    fn a_start_failure_fails_the_delivery_and_releases_its_replay_key() {
        let mut service = Service::new();
        service.add(
            "scheduled-task:hook",
            webhook(json!({"dedupe": {"replayKey": "{{headers.delivery-id}}"}})),
        );
        let request = service.request("scheduled-task:hook", &[("delivery-id", "1")], BODY);
        service.send(&request);
        let dispatched = RefCell::default();
        service.run_launched(&dispatched, true);
        let task = service.task("scheduled-task:hook");
        assert_eq!(
            (
                task["status"].as_str(),
                task["error"].as_str(),
                task["runCount"].as_i64()
            ),
            (Some("failed"), Some("provider is down"), Some(1))
        );
        let list = list_deliveries(&service.db, "scheduled-task:hook", false).unwrap();
        assert_eq!(
            (
                list["deliveries"][0]["outcome"].as_str(),
                list["deliveries"][0]["error"].as_str()
            ),
            (Some("dispatch_failed"), Some("The run failed to start."))
        );
        assert_eq!(service.rows("scheduled_task_webhook_replay_keys"), 0);
        // A redelivery runs.
        assert_eq!(accepted(&service.send(&request)), "accepted");
    }

    #[test]
    fn a_delivery_whose_task_changed_before_it_ran_is_skipped_with_the_reason() {
        let cases = [
            (
                "UPDATE scheduled_tasks SET enabled=0",
                "The task was paused before this delivery ran.",
            ),
            (
                "UPDATE scheduled_tasks SET created_at='2026-12-02T00:00:00.000Z'",
                "The task was replaced before this delivery ran.",
            ),
            (
                "UPDATE scheduled_tasks SET schedule_json='{\"type\":\"interval\",\"everyMs\":60000}'",
                "The task's trigger changed before this delivery ran.",
            ),
            (
                "DELETE FROM scheduled_tasks",
                "The task was deleted before this delivery ran.",
            ),
        ];
        for (change, reason) in cases {
            let mut service = Service::new();
            service.add("scheduled-task:hook", webhook(json!({})));
            service.post("scheduled-task:hook");
            service.db.execute(change, []).unwrap();
            let dispatched = RefCell::default();
            service.run_launched(&dispatched, false);
            assert!(dispatched.borrow().is_empty(), "{reason}");
            if change.starts_with("DELETE") {
                // The delivery went with its task.
                assert_eq!(service.rows("scheduled_task_webhook_deliveries"), 1);
                continue;
            }
            let list = list_deliveries(&service.db, "scheduled-task:hook", false).unwrap();
            assert_eq!(
                (
                    list["deliveries"][0]["outcome"].as_str(),
                    list["deliveries"][0]["error"].as_str()
                ),
                (Some("dispatch_failed"), Some(reason))
            );
            assert_eq!(
                service.task("scheduled-task:hook")["runCount"],
                0,
                "{reason}"
            );
        }
    }

    #[test]
    fn a_policy_that_arrives_after_acceptance_skips_the_delivery() {
        let mut service = Service::new();
        service.add("scheduled-task:hook", webhook(json!({})));
        service.post("scheduled-task:hook");
        service.policy = Some("Example Corp's policy does not allow webhook tasks.".into());
        let dispatched = RefCell::default();
        service.run_launched(&dispatched, false);
        assert!(dispatched.borrow().is_empty());
        let list = list_deliveries(&service.db, "scheduled-task:hook", false).unwrap();
        assert_eq!(
            list["deliveries"][0]["error"],
            "Example Corp's policy does not allow webhook tasks."
        );
    }

    #[test]
    fn a_busy_task_refuses_a_second_delivery_and_that_delivery_fails() {
        let mut service = Service::new();
        service.add("scheduled-task:busy", webhook(json!({})));
        service.post("scheduled-task:busy");
        let busy = runner::reserve_for_test("scheduled-task:busy");
        let dispatched = RefCell::default();
        service.run_launched(&dispatched, false);
        drop(busy);
        assert!(dispatched.borrow().is_empty());
        let list = list_deliveries(&service.db, "scheduled-task:busy", false).unwrap();
        assert_eq!(
            (
                list["deliveries"][0]["outcome"].as_str(),
                list["deliveries"][0]["error"].as_str()
            ),
            (Some("dispatch_failed"), Some("The run failed to start."))
        );
    }

    #[test]
    fn deleting_a_task_takes_its_deliveries_windows_and_replay_keys() {
        let mut service = Service::new();
        service.add(
            "scheduled-task:hook",
            webhook(json!({"dedupe": {"replayKey": "{{body}}", "coalesceKey": "{{body}}"}})),
        );
        service.post("scheduled-task:hook");
        assert_eq!(
            (
                service.rows("scheduled_task_webhook_pending"),
                service.rows("scheduled_task_webhook_replay_keys")
            ),
            (1, 1)
        );
        service
            .db
            .execute("DELETE FROM scheduled_task_webhook_deliveries", [])
            .unwrap();
        service
            .db
            .execute("DELETE FROM scheduled_tasks", [])
            .unwrap();
        assert_eq!(
            (
                service.rows("scheduled_task_webhook_pending"),
                service.rows("scheduled_task_webhook_replay_keys")
            ),
            (0, 0)
        );
        forget_task("scheduled-task:hook");
    }

    #[test]
    fn listing_and_reading_deliveries_follow_the_contract() {
        let mut service = Service::new();
        service.add("scheduled-task:hook", webhook(json!({})));
        assert_eq!(
            list_deliveries(&service.db, "scheduled-task:unknown", true).unwrap(),
            json!({"deliveries": []})
        );
        service.post("scheduled-task:hook");
        service.advance(1);
        service.post("scheduled-task:hook");
        let list = list_deliveries(&service.db, "scheduled-task:hook", false).unwrap();
        let ids: Vec<_> = list["deliveries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["receivedAt"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            ids,
            ["2026-12-05T10:00:01.000Z", "2026-12-05T10:00:00.000Z"],
            "newest first"
        );
        let first = &list["deliveries"][0];
        for key in [
            "id",
            "taskId",
            "receivedAt",
            "method",
            "contentType",
            "bodyBytes",
            "outcome",
            "signatureVerified",
            "pendingWindow",
            "missingFields",
            "error",
        ] {
            assert!(first.get(key).is_some(), "{key}");
        }
        assert_eq!(first["method"], "POST");
        assert!(first["error"].is_null() && first["missingFields"] == json!([]));
        let missing = get_delivery(&service.db, "scheduled-task:hook", "delivery:none", true)
            .unwrap_err()
            .downcast::<TaskError>()
            .unwrap();
        assert_eq!(missing.message, "Webhook delivery not found.");
        let other = get_delivery(
            &service.db,
            "scheduled-task:other",
            first["id"].as_str().unwrap(),
            true,
        )
        .unwrap_err()
        .downcast::<TaskError>()
        .unwrap();
        assert_eq!(other.message, "Webhook delivery not found.");
    }

    #[test]
    fn missing_fields_are_logged_with_the_delivery() {
        let mut service = Service::new();
        service.add_with(
            "scheduled-task:hook",
            webhook(json!({})),
            true,
            "{{body.nope}} {{body.pull_request.url}}",
        );
        service.post("scheduled-task:hook");
        let list = list_deliveries(&service.db, "scheduled-task:hook", false).unwrap();
        assert_eq!(list["deliveries"][0]["missingFields"], json!(["body.nope"]));
    }

    #[test]
    fn utf16_helpers_count_like_javascript() {
        assert_eq!(after_units("sha256=abc", 7), "abc");
        assert_eq!(after_units("😀ab", 2), "ab");
        assert_eq!(after_units("ab", 5), "");
        assert_eq!(prompt_chars("  😀 "), 2);
        assert!(is_incomplete(&[0xe2, 0x82]));
        assert!(!is_incomplete(&[0xe2, 0x41]));
        assert!(!is_incomplete(&[0xff]));
    }

    #[test]
    fn a_delivery_that_could_not_start_is_failed_and_gives_its_replay_key_back() {
        let mut service = Service::new();
        service.add(
            "scheduled-task:hook",
            webhook(json!({"dedupe": {"replayKey": "{{headers.delivery-id}}"}})),
        );
        let request = service.request("scheduled-task:hook", &[("delivery-id", "1")], BODY);
        let Reply::Accepted { delivery_id, .. } = service.send(&request) else {
            panic!()
        };
        assert_eq!(service.rows("scheduled_task_webhook_replay_keys"), 1);
        fail_delivery(&service.db, &delivery_id, "The run failed to start.");
        assert_eq!(service.rows("scheduled_task_webhook_replay_keys"), 0);
        let list = list_deliveries(&service.db, "scheduled-task:hook", false).unwrap();
        assert_eq!(
            (
                list["deliveries"][0]["outcome"].as_str(),
                list["deliveries"][0]["error"].as_str()
            ),
            (Some("dispatch_failed"), Some("The run failed to start."))
        );
    }

    #[test]
    fn a_queue_slot_is_given_back_when_its_run_panics() {
        let _turn = locked(&TURNS);
        let key = "scheduled-task:slot\0created".to_owned();
        locked(&LIMITS).queued.insert(key.clone(), 2);
        let panicked = std::panic::catch_unwind(|| {
            let _slot = QueueSlot("scheduled-task:slot\0created".to_owned());
            panic!("run failed");
        });
        assert!(panicked.is_err());
        assert_eq!(locked(&LIMITS).queued.get(&key), Some(&1));
        drop(QueueSlot(key.clone()));
        assert_eq!(locked(&LIMITS).queued.get(&key), None);
    }

    #[test]
    fn waiting_for_a_tasks_turn_does_not_hold_a_thread_and_turns_come_in_order() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let order = Arc::new(Mutex::new(Vec::new()));
        runtime.block_on(async {
            let turn = permit("scheduled-task:turns");
            let first = turn.clone().lock_owned().await;
            let mut waiting = Vec::new();
            for n in 0..3 {
                let (turn, order) = (turn.clone(), order.clone());
                waiting.push(tokio::spawn(async move {
                    let _held = turn.lock_owned().await;
                    locked(&order).push(n);
                }));
                tokio::task::yield_now().await;
            }
            // All three wait on one thread, behind the first.
            assert!(locked(&order).is_empty());
            drop(first);
            for task in waiting {
                task.await.unwrap();
            }
        });
        assert_eq!(*locked(&order), [0, 1, 2]);
        forget_task("scheduled-task:turns");
    }

    #[test]
    fn a_window_waits_while_its_task_has_a_delivery_out() {
        let mut service = Service::new();
        service.add(
            "scheduled-task:hook",
            webhook(json!({"dedupe": {"coalesceKey": "{{body}}", "coalesceWindowSeconds": 10}})),
        );
        service.post("scheduled-task:hook");
        service.advance(10);
        let dispatched = RefCell::default();
        let turn = permit("scheduled-task:hook");
        let held = turn.try_lock().unwrap();
        service.dispatch_windows(&dispatched);
        assert!(dispatched.borrow().is_empty());
        assert_eq!(service.rows("scheduled_task_webhook_pending"), 1);
        drop(held);
        service.dispatch_windows(&dispatched);
        assert_eq!(dispatched.borrow().len(), 1);
    }

    #[test]
    fn pending_tasks_marks_due_windows_and_names_their_tasks() {
        let mut service = Service::new();
        service.add(
            "scheduled-task:hook",
            webhook(json!({"dedupe": {"coalesceKey": "{{body}}", "coalesceWindowSeconds": 10}})),
        );
        let at = |service: &Service| service.clock.get().timestamp_millis();
        assert!(pending_tasks(&service.db, at(&service)).unwrap().is_empty());
        service.post("scheduled-task:hook");
        assert!(
            pending_tasks(&service.db, at(&service)).unwrap().is_empty(),
            "still open"
        );
        service.advance(10);
        assert_eq!(
            pending_tasks(&service.db, at(&service)).unwrap(),
            ["scheduled-task:hook"]
        );
        let state: String = service
            .db
            .query_row(
                "SELECT state FROM scheduled_task_webhook_pending",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "dispatching");
    }

    #[test]
    fn a_leading_byte_order_mark_is_dropped_from_the_text_but_not_the_bytes() {
        assert_eq!(decode_body(b"\xef\xbb\xbf{\"a\":1}"), "{\"a\":1}");
        assert_eq!(decode_body(b"\xef\xbb\xbf\xef\xbb\xbfx"), "\u{feff}x");
        assert_eq!(decode_body(b"x\xef\xbb\xbf"), "x\u{feff}");
        assert_eq!(decode_body(b"plain"), "plain");
        // The signature is over the bytes the sender sent, byte order mark included.
        let mark = [&[0xef, 0xbb, 0xbf][..], b"{}"].concat();
        let mut mac = Hmac::<Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
        mac.update(&mark);
        let signature = format!("sha256={}", hex(&mac.finalize().into_bytes()));
        let signed = headers(&[("x-hub-signature-256", &signature)]);
        assert!(verify_signature(&github(), SECRET, &signed, &mark));
        assert!(!verify_signature(&github(), SECRET, &signed, b"{}"));
        // So is the logged cut: the same decoder drops the mark there.
        let mut long = mark.clone();
        long.resize(LOG_BODY_LIMIT + 10, b'a');
        let (truncated, text) = logged_body(&long, "");
        assert!(truncated && text.starts_with("{}a") && !text.contains('\u{feff}'));
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn request_headers_read_bytes_as_latin_1_join_repeats_and_drop_cookies() {
        use axum::http::{HeaderMap, HeaderName, HeaderValue};
        let mut map = HeaderMap::new();
        let mut add = |name: &str, value: &[u8]| {
            map.append(
                HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_bytes(value).unwrap(),
            );
        };
        add("x-sender", b"caf\xe9");
        add("x-multi", b"a");
        add("x-multi", b"b");
        add("cookie", b"session=1");
        add("x-github-event", b"push");
        let found = request_headers(&map);
        assert!(
            found.contains(&("x-sender".to_owned(), "caf\u{e9}".to_owned())),
            "{found:?}"
        );
        assert!(
            found.contains(&("x-multi".to_owned(), "a, b".to_owned())),
            "{found:?}"
        );
        assert!(found.contains(&("x-github-event".to_owned(), "push".to_owned())));
        assert!(found.iter().all(|(name, _)| name != "cookie"));
    }

    #[test]
    fn the_route_refuses_a_blocked_policy_an_unknown_hook_and_a_wrong_token_before_a_body_is_read()
    {
        let service = Service::new();
        service.add("scheduled-task:hook", webhook(json!({})));
        let check = |policy: Option<&str>, hook: &str, token: &str| {
            refusal(&service.db, policy, hook, token).unwrap()
        };
        assert_eq!(check(None, "scheduled-task:hook", "tok"), None);
        assert_eq!(
            check(None, "scheduled-task:hook", "nope"),
            Some(Reply::NotFound)
        );
        assert_eq!(
            check(None, "scheduled-task:none", "tok"),
            Some(Reply::NotFound)
        );
        assert_eq!(
            check(None, " scheduled-task:hook", "tok"),
            Some(Reply::NotFound)
        );
        assert_eq!(check(None, "", "tok"), Some(Reply::NotFound));
        assert_eq!(
            check(Some("blocked"), "scheduled-task:hook", "tok"),
            Some(Reply::BlockedByPolicy)
        );
        assert_eq!(service.rows("scheduled_task_webhook_deliveries"), 0);
    }

    #[test]
    fn a_busy_server_answers_503_and_asks_for_a_retry() {
        let busy = busy_answer();
        assert_eq!(busy.status(), 503);
        assert_eq!(busy.headers()["retry-after"], "1");
        assert_eq!(busy.headers()[OUTCOME_HEADER], "overloaded");
        let semaphore = tokio::sync::Semaphore::new(1);
        let held = semaphore.try_acquire().unwrap();
        assert!(semaphore.try_acquire().is_err());
        drop(held);
        assert!(semaphore.try_acquire().is_ok());
    }
}
