//! The progress of each launch's workspace, for `subscribeWorktreeSetup`, as Node's
//! `WorktreeSetupTracker` keeps it: in memory, and only until a while after it ends.
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

const RETENTION: Duration = Duration::from_secs(30);
pub(crate) const TAIL_LINES: usize = 4;

struct Tracked {
    snapshot: Value,
    ended: Option<Instant>,
    cancel: Cancel,
}

#[derive(Clone, Copy, PartialEq)]
enum Cancel {
    Open,
    Requested,
    /// Past the point Node calls `markUncancellable`.
    Closed,
}

static SEQUENCE: AtomicU64 = AtomicU64::new(0);
static SETUPS: Mutex<Option<HashMap<String, Tracked>>> = Mutex::new(None);

fn setups() -> MutexGuard<'static, Option<HashMap<String, Tracked>>> {
    SETUPS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn clamp(text: &str, length: usize) -> String {
    text.chars().take(length).collect()
}

fn next() -> u64 {
    SEQUENCE.fetch_add(1, Ordering::Relaxed)
}

pub(crate) fn begin(thread: &str, branch: Option<&str>, base_ref: Option<&str>, stages: &[&str]) {
    let stages: Vec<Value> = stages
        .iter()
        .map(|id| json!({"id":id,"status":"pending","startedAt":null,"endedAt":null,"percent":null,"detail":null,"tail":[]}))
        .collect();
    let sequence = next();
    let snapshot = json!({
        "threadId":thread,"phase":"running","startedAt":now(),"endedAt":null,
        "branch":branch,"baseRef":base_ref,"worktreePath":null,"setupScript":null,
        "stages":stages,"error":null,"sequence":sequence,"attemptId":sequence.to_string(),
    });
    setups().get_or_insert_default().insert(
        thread.to_owned(),
        Tracked {
            snapshot,
            ended: None,
            cancel: Cancel::Open,
        },
    );
}

/// Changes a setup that is still running; one that ended is left as it ended.
fn update(thread: &str, change: impl FnOnce(&mut Value)) {
    let mut setups = setups();
    let Some(tracked) = setups
        .as_mut()
        .and_then(|setups| setups.get_mut(thread))
        .filter(|tracked| tracked.ended.is_none())
    else {
        return;
    };
    change(&mut tracked.snapshot);
    tracked.snapshot["sequence"] = next().into();
}

fn each_stage(snapshot: &mut Value) -> impl Iterator<Item = &mut Value> {
    snapshot["stages"].as_array_mut().into_iter().flatten()
}

fn set_status(stage: &mut Value, status: &str) {
    let at = now();
    if status != "pending" && stage["startedAt"].is_null() {
        stage["startedAt"] = at.clone().into();
    }
    if status == "running" || status == "pending" {
        stage["endedAt"] = Value::Null;
    } else if stage["endedAt"].is_null() {
        stage["endedAt"] = at.into();
    }
    stage["status"] = status.into();
}

pub(crate) fn stage(thread: &str, id: &str, status: &str, detail: Option<&str>) {
    update(thread, |snapshot| {
        for stage in each_stage(snapshot).filter(|stage| stage["id"] == id) {
            set_status(stage, status);
            if let Some(detail) = detail {
                stage["detail"] = clamp(detail, 200).into();
            }
        }
    });
}

/// Closes a stage: done if it ran, skipped if it never started.
pub(crate) fn settle(thread: &str, id: &str) {
    update(thread, |snapshot| {
        for stage in each_stage(snapshot).filter(|stage| stage["id"] == id) {
            match stage["status"].as_str() {
                Some("running") => set_status(stage, "done"),
                Some("pending") => set_status(stage, "skipped"),
                _ => {}
            }
        }
    });
}

pub(crate) fn prepared(thread: &str, branch: &str, path: &str) {
    update(thread, |snapshot| {
        snapshot["branch"] = branch.into();
        snapshot["worktreePath"] = path.into();
    });
}

pub(crate) fn tail(thread: &str, id: &str, lines: &[String]) {
    let lines: Vec<String> = lines.iter().map(|line| clamp(line, 400)).collect();
    update(thread, |snapshot| {
        for stage in each_stage(snapshot).filter(|stage| stage["id"] == id) {
            stage["tail"] = json!(lines);
        }
    });
}

/// Asks a running setup to stop; false when none is running or it can no longer be stopped.
pub(crate) fn cancel(thread: &str) -> bool {
    let mut setups = setups();
    let Some(tracked) = setups
        .as_mut()
        .and_then(|setups| setups.get_mut(thread))
        .filter(|tracked| tracked.ended.is_none() && tracked.cancel != Cancel::Closed)
    else {
        return false;
    };
    tracked.cancel = Cancel::Requested;
    true
}

pub(crate) fn cancelled(thread: &str) -> bool {
    setups()
        .as_ref()
        .and_then(|setups| setups.get(thread))
        .is_some_and(|tracked| tracked.ended.is_none() && tracked.cancel == Cancel::Requested)
}

/// Ends the window for cancelling; true when a cancel got in first.
pub(crate) fn seal(thread: &str) -> bool {
    let mut setups = setups();
    let Some(tracked) = setups.as_mut().and_then(|setups| setups.get_mut(thread)) else {
        return false;
    };
    let requested = tracked.cancel == Cancel::Requested;
    if !requested {
        tracked.cancel = Cancel::Closed;
    }
    requested
}

/// Ends a running setup as `done` or `failed`, or `cancelled` where a cancel caused the failure;
/// the first ending wins.
pub(crate) fn finish(thread: &str, phase: &str, error: Option<&str>) {
    let (phase, stopped, error) = if phase == "cancelled" || phase == "failed" && cancelled(thread)
    {
        ("cancelled", "skipped", None)
    } else {
        (phase, phase, error)
    };
    update(thread, |snapshot| {
        for stage in each_stage(snapshot).filter(|stage| stage["status"] == "running") {
            set_status(stage, stopped);
        }
        snapshot["phase"] = phase.into();
        snapshot["endedAt"] = now().into();
        snapshot["error"] = error.map_or(Value::Null, |error| clamp(error, 1000).into());
    });
    if let Some(tracked) = setups().as_mut().and_then(|setups| setups.get_mut(thread)) {
        tracked.ended.get_or_insert_with(Instant::now);
    }
}

/// The thread's snapshot, or null when it has none.
pub(crate) fn get(thread: &str) -> Value {
    let mut setups = setups();
    let Some(setups) = setups.as_mut() else {
        return Value::Null;
    };
    setups.retain(|_, tracked| {
        tracked
            .ended
            .is_none_or(|ended| ended.elapsed() < RETENTION)
    });
    setups
        .get(thread)
        .map_or(Value::Null, |tracked| tracked.snapshot.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cancelled_setup_ends_as_node_ends_it() {
        let thread = "worktree-setup-cancel-test";
        assert!(!cancel(thread));
        begin(thread, None, None, &["checkout", "agent"]);
        stage(thread, "checkout", "running", None);
        assert!(!cancelled(thread));
        assert!(cancel(thread));
        assert!(cancelled(thread) && seal(thread));
        finish(thread, "failed", Some("Git stopped"));
        let ended = get(thread);
        assert_eq!(ended["phase"], "cancelled");
        assert_eq!(ended["error"], Value::Null);
        assert_eq!(ended["stages"][0]["status"], "skipped");
        assert!(!cancel(thread));
        // Once sealed, the setup runs on.
        begin(thread, None, None, &["agent"]);
        assert!(!seal(thread));
        assert!(!cancel(thread));
    }

    #[test]
    fn a_finished_setup_keeps_its_first_ending() {
        let thread = "worktree-setup-test";
        assert_eq!(get(thread), Value::Null);
        begin(thread, None, Some("main"), &["fetch", "checkout", "agent"]);
        settle(thread, "fetch");
        stage(thread, "checkout", "running", None);
        let running = get(thread);
        finish(thread, "failed", Some("no such ref"));
        finish(thread, "done", None);
        stage(thread, "agent", "done", None);
        let ended = get(thread);
        assert!(ended["sequence"].as_u64() > running["sequence"].as_u64());
        assert_eq!(ended["phase"], "failed");
        assert_eq!(ended["error"], "no such ref");
        let statuses: Vec<_> = ended["stages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|stage| stage["status"].as_str().unwrap())
            .collect();
        assert_eq!(statuses, ["skipped", "failed", "pending"]);
    }
}
