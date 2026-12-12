//! Node's runtime guards before a worktree is removed. Nothing here deletes anything.

use super::worktree_checks::holds_any;
use crate::provider_jobs::settlement::script::{is_pending, saved_settings};
use crate::serve::shell;
use chrono::DateTime;
use serde_json::Value;
use std::path::{Path, PathBuf};

// Give settle scripts time to open terminals that protect the worktree.
const SETTLE_SCRIPT_GRACE_MS: i64 = 60_000;
const QUEUED_TURN_START_GRACE_MS: i64 = 2 * 60_000;
const MAX_OVERDUE_ARM_MS: i64 = 24 * 60 * 60_000;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Why a worktree is in use. A guard that cannot run keeps the worktree.
/// `terminals` holds each running terminal's folder and worktree.
pub(super) fn busy_reason(
    state: &Path,
    worktree: &Path,
    terminals: &[(String, Option<String>)],
    now_ms: i64,
) -> Option<String> {
    check(state, worktree, terminals, now_ms).map_or_else(
        |error| Some(format!("worktree could not be checked: {error}")),
        |reason| reason.map(str::to_owned),
    )
}

fn check(
    state: &Path,
    worktree: &Path,
    terminals: &[(String, Option<String>)],
    now_ms: i64,
) -> Result<Option<&'static str>> {
    let occupies = |path: &str| holds_any(worktree, &[PathBuf::from(path)]);
    let db = shell::open(state)?;
    let tx = db.unchecked_transaction()?;
    let (mut live, mut deleted) = (Vec::new(), Vec::new());
    let mut bound = tx.prepare(
        "SELECT thread_id, json_extract(payload_json,'$.worktreePath'), deleted_at IS NOT NULL
         FROM orchestration_v2_projection_threads
         WHERE json_extract(payload_json,'$.worktreePath') IS NOT NULL",
    )?;
    let mut rows = bound.query([])?;
    while let Some(row) = rows.next()? {
        if occupies(&row.get::<_, String>(1)?) {
            let ids = if row.get(2)? { &mut deleted } else { &mut live };
            ids.push(row.get::<_, String>(0)?);
        }
    }
    let threads = shell::activity_rows(&tx, &live)?;
    let settings = saved_settings(state)?;
    let auto_resume = settings["autoResumeLimitedThreads"] == true;
    let snooze_limited = settings["snoozeLimitedThreads"] == true;
    if threads.len() != live.len()
        || !threads
            .iter()
            .all(|thread| thread_idle(thread, now_ms, auto_resume, snooze_limited))
    {
        return Ok(Some("thread is running or has pending work"));
    }
    if terminals
        .iter()
        .any(|(cwd, tree)| occupies(cwd) || tree.as_deref().is_some_and(occupies))
    {
        return Ok(Some("open terminal"));
    }
    if live.iter().chain(&deleted).any(|id| is_pending(id)) {
        return Ok(Some("settle script is queued"));
    }
    let activity = threads
        .iter()
        .flat_map(|thread| {
            [
                "createdAt",
                "latestUserMessageAt",
                "latestRunRequestedAt",
                "latestRunStartedAt",
                "latestRunCompletedAt",
            ]
            .map(|field| millis(&thread[field]))
        })
        .flatten()
        .max();
    if threads.iter().any(|thread| {
        millis(&thread["settledAt"]).is_some()
            && millis(&thread["updatedAt"])
                .max(activity)
                .is_none_or(|at| now_ms - at < SETTLE_SCRIPT_GRACE_MS)
    }) {
        return Ok(Some("settled moments ago"));
    }
    let mut effects = tx.prepare(
        "SELECT 1 FROM orchestration_v2_effect_outbox
         WHERE thread_id=?1 AND status NOT IN ('succeeded','cancelled')",
    )?;
    for id in &deleted {
        if effects.exists([id])? {
            return Ok(Some("thread deletion is still pending"));
        }
    }
    // Sessions can outlive their run and be shared across threads.
    let mut sessions = tx.prepare(
        "SELECT json_extract(payload_json,'$.cwd')
         FROM orchestration_v2_projection_provider_sessions WHERE status != 'stopped'",
    )?;
    let mut rows = sessions.query([])?;
    while let Some(row) = rows.next()? {
        if occupies(&row.get::<_, String>(0)?) {
            return Ok(Some("provider session may still be open"));
        }
    }
    // Rust has no workspace lease, and records no session or liveness for the provider
    // processes it starts. Both must exist before any worktree can read as free.
    Ok(Some(
        "workspace lease and provider liveness are not available",
    ))
}

fn millis(value: &Value) -> Option<i64> {
    DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|at| at.timestamp_millis())
}

/// Node's `threadIdle`, over a shell row read with its background work.
fn thread_idle(thread: &Value, now_ms: i64, auto_resume: bool, snooze_limited: bool) -> bool {
    thread["activeRunId"].is_null()
        && matches!(
            thread["status"].as_str(),
            Some("idle" | "completed" | "interrupted" | "failed" | "cancelled" | "rolled_back")
        )
        && thread["pendingBackgroundTasks"]
            .as_array()
            .is_none_or(Vec::is_empty)
        && thread["pendingRuntimeRequest"].is_null()
        && !queued_turn_start(thread, now_ms)
        && !held_for_limit_recovery(thread, now_ms, auto_resume, snooze_limited)
}

/// Node's `threadHasQueuedTurnStart`.
fn queued_turn_start(thread: &Value, now_ms: i64) -> bool {
    let Some(message) = millis(&thread["latestUserMessageAt"]) else {
        return false;
    };
    thread["status"] != "failed"
        && (now_ms - message).abs() <= QUEUED_TURN_START_GRACE_MS
        && (thread["latestRunId"].is_null()
            || [
                "latestRunRequestedAt",
                "latestRunStartedAt",
                "latestRunCompletedAt",
            ]
            .iter()
            .all(|field| millis(&thread[*field]).is_none_or(|at| at < message)))
}

// A run held for its usage-limit reset still has its work ahead of it.
fn held_for_limit_recovery(
    thread: &Value,
    now_ms: i64,
    auto_resume: bool,
    snooze_limited: bool,
) -> bool {
    let reset_at = &thread["usageLimitResetAt"];
    if thread["status"] != "failed"
        || thread["lastErrorClass"] != "usage_limit"
        || reset_at.as_str().is_none_or(str::is_empty)
        || !thread["archivedAt"].is_null()
        || thread["settledOverride"] == "settled"
    {
        return false;
    }
    let reset = millis(reset_at);
    let ahead = reset.is_some_and(|reset| reset > now_ms);
    let recovery = &thread["limitRecovery"];
    if recovery.is_object()
        && recovery["runId"] == thread["latestRunId"]
        && recovery["resetAt"] == *reset_at
    {
        return recovery["autoResume"] == true || (recovery["snooze"] == true && ahead);
    }
    // The recovery worker arms this failure later, unless the reset is already stale.
    let Some(reset) = reset else {
        return false;
    };
    let ended = millis(&thread["latestRunCompletedAt"]).or_else(|| millis(&thread["updatedAt"]));
    if ended.is_some_and(|ended| reset <= ended) || now_ms - reset > MAX_OVERDUE_ARM_MS {
        return false;
    }
    auto_resume || (snooze_limited && ahead)
}

#[cfg(test)]
mod tests {
    use super::*;

    use rusqlite::{Connection, params};
    use serde_json::json;
    use std::{fs, path::PathBuf};

    const NO_LEASE: &str = "workspace lease and provider liveness are not available";
    const BUSY: &str = "thread is running or has pending work";
    const BEFORE: &str = "2026-12-10T00:00:00.000Z";

    fn ms(at: &str) -> i64 {
        chrono::DateTime::parse_from_rfc3339(at)
            .unwrap()
            .timestamp_millis()
    }

    struct State {
        temp: tempfile::TempDir,
        tree: PathBuf,
    }

    impl State {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("statev2.sqlite");
            drop(Connection::open(&path).unwrap());
            for id in 1..=400 {
                let _ = crate::migrations::apply(&path, std::ffi::OsStr::new(&id.to_string()));
            }
            let tree = temp.path().join("tree");
            fs::create_dir_all(tree.join("nested")).unwrap();
            let state = Self { temp, tree };
            state.thread("t", state.tree.to_str().unwrap(), json!({}));
            state
        }

        fn db(&self) -> Connection {
            Connection::open(self.temp.path().join("statev2.sqlite")).unwrap()
        }

        fn thread(&self, id: &str, worktree: &str, extra: Value) {
            let mut payload = json!({"modelSelection":{"model":"m"}, "worktreePath": worktree});
            for (key, value) in extra.as_object().unwrap() {
                payload[key] = value.clone();
            }
            self.db()
                .execute(
                    "INSERT INTO orchestration_v2_projection_threads
                       (thread_id,project_id,title,default_provider,runtime_mode,interaction_mode,
                        created_at,updated_at,payload_json)
                     VALUES (?1,'p','Task','codex','full-access','default',?2,?2,?3)",
                    params![id, BEFORE, payload.to_string()],
                )
                .unwrap();
        }

        fn sql(&self, statement: &str) {
            self.db().execute_batch(statement).unwrap();
        }

        fn session(&self, status: &str, cwd: &Path) {
            self.db()
                .execute(
                    "INSERT OR REPLACE INTO orchestration_v2_projection_provider_sessions
                       (provider_session_id,thread_id,provider,status,updated_at,payload_json)
                     VALUES ('s','other','codex',?1,?2,?3)",
                    params![status, BEFORE, json!({"cwd": cwd}).to_string()],
                )
                .unwrap();
        }

        fn reason_with(&self, terminals: &[(String, Option<String>)], now: i64) -> Option<String> {
            busy_reason(self.temp.path(), &self.tree, terminals, now)
        }

        fn reason(&self) -> Option<String> {
            self.reason_with(&[], ms("2026-12-11T00:00:00.000Z"))
        }
    }

    fn is(reason: Option<String>, expected: &str) {
        assert_eq!(reason.as_deref(), Some(expected));
    }

    // The two guards Rust lacks are all that hold an idle worktree.
    #[test]
    fn an_idle_worktree_is_held_only_by_the_missing_guards() {
        is(State::new().reason(), NO_LEASE);
    }

    #[test]
    fn any_thread_on_the_worktree_with_work_keeps_it() {
        let state = State::new();
        state.thread(
            "sub",
            state.tree.join("nested").to_str().unwrap(),
            json!({}),
        );
        state.sql(&format!(
            "INSERT INTO orchestration_v2_projection_runs
               (run_id,thread_id,ordinal,provider,status,requested_at,payload_json)
               VALUES ('r','sub',1,'codex','running','{BEFORE}','{{}}')"
        ));
        is(state.reason(), BUSY);
        state.sql("UPDATE orchestration_v2_projection_threads SET archived_at=updated_at");
        is(state.reason(), BUSY);
    }

    #[test]
    fn a_running_terminal_inside_the_worktree_keeps_it() {
        let state = State::new();
        let outside = state.temp.path().display().to_string();
        let inside = state.tree.join("nested").display().to_string();
        is(
            state.reason_with(&[(outside.clone(), None)], ms(BEFORE) + 120_000),
            NO_LEASE,
        );
        for terminal in [(inside.clone(), None), (outside, Some(inside))] {
            is(
                state.reason_with(&[terminal], ms(BEFORE) + 120_000),
                "open terminal",
            );
        }
    }

    #[test]
    fn a_queued_settle_script_and_a_fresh_settlement_keep_it() {
        let state = State::new();
        state.sql(&format!(
            "UPDATE orchestration_v2_projection_threads
             SET payload_json=json_set(payload_json,'$.settledAt','{BEFORE}')"
        ));
        is(
            state.reason_with(&[], ms(BEFORE) + 59_999),
            "settled moments ago",
        );
        is(state.reason_with(&[], ms(BEFORE) + 60_000), NO_LEASE);
        state.thread("settling", state.tree.to_str().unwrap(), json!({}));
        let script = crate::provider_jobs::settlement::script::track("settling");
        is(state.reason(), "settle script is queued");
        drop(script);
        is(state.reason(), NO_LEASE);
    }

    #[test]
    fn a_deleted_thread_keeps_it_until_its_effects_finish() {
        let state = State::new();
        state.sql(&format!(
            "UPDATE orchestration_v2_projection_threads SET deleted_at='{BEFORE}';
             INSERT INTO orchestration_v2_effect_outbox
               (effect_id,command_id,thread_id,effect_type,payload_json,status,available_at,
                created_at,updated_at)
               VALUES ('e','c','t','terminal.cleanup','{{}}','failed','{BEFORE}','{BEFORE}','{BEFORE}')"
        ));
        is(state.reason(), "thread deletion is still pending");
        state.sql("UPDATE orchestration_v2_effect_outbox SET status='succeeded'");
        is(state.reason(), NO_LEASE);
    }

    #[test]
    fn a_session_that_is_not_stopped_keeps_it() {
        let state = State::new();
        state.session("ready", state.temp.path());
        is(state.reason(), NO_LEASE);
        state.session("ready", &state.tree.join("nested"));
        is(state.reason(), "provider session may still be open");
        state.session("stopped", &state.tree);
        is(state.reason(), NO_LEASE);
    }

    #[test]
    fn state_that_cannot_be_read_keeps_it() {
        let temp = tempfile::tempdir().unwrap();
        let reason = busy_reason(temp.path(), temp.path(), &[], 0).unwrap();
        assert!(
            reason.starts_with("worktree could not be checked"),
            "{reason}"
        );
    }

    #[test]
    fn a_thread_is_idle_only_with_nothing_left_to_do() {
        let now = ms("2026-12-10T12:00:00.000Z");
        let idle = json!({
            "activeRunId": null, "status": "completed", "pendingRuntimeRequest": null,
            "latestRunId": "r", "latestUserMessageAt": BEFORE, "updatedAt": BEFORE,
            "latestRunCompletedAt": BEFORE,
        });
        let with = |extra: Value| {
            let mut thread = idle.clone();
            for (key, value) in extra.as_object().unwrap() {
                thread[key] = value.clone();
            }
            thread
        };
        let check = |extra: Value| thread_idle(&with(extra), now, false, false);
        assert!(check(json!({})));
        for busy in [
            json!({"activeRunId": "r"}),
            json!({"status": "running"}),
            json!({"status": "queued"}),
            json!({"pendingBackgroundTasks": [{"taskId": "m"}]}),
            json!({"pendingRuntimeRequest": {"id": "q"}}),
            // A message sent moments ago whose run has not started.
            json!({"latestUserMessageAt": "2026-12-10T11:59:00.000Z"}),
        ] {
            assert!(!check(busy.clone()), "{busy}");
        }

        let limited = |reset: &str, recovery: Value| {
            with(json!({
                "status": "failed", "lastErrorClass": "usage_limit",
                "usageLimitResetAt": reset, "limitRecovery": recovery,
            }))
        };
        let later = "2026-12-10T13:00:00.000Z";
        let held = |thread: Value, auto, snooze| !thread_idle(&thread, now, auto, snooze);
        // Not armed yet: held only while a setting will arm it.
        assert!(!held(limited(later, Value::Null), false, false));
        assert!(held(limited(later, Value::Null), true, false));
        assert!(held(limited(later, Value::Null), false, true));
        // Too overdue to arm, or reset before the run ended.
        assert!(!held(
            limited("2026-12-09T11:00:00.000Z", Value::Null),
            true,
            true
        ));
        // Armed: auto-resume holds past the reset, a snooze only until it.
        let armed = |reset: &str, auto: bool| json!({"runId":"r","resetAt":reset,"autoResume":auto,"snooze":!auto});
        let past = "2026-12-10T11:00:00.000Z";
        assert!(held(limited(past, armed(past, true)), false, false));
        assert!(held(limited(later, armed(later, false)), false, false));
        assert!(!held(limited(past, armed(past, false)), false, false));
    }
}
