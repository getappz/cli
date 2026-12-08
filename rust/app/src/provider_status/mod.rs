//! What each listed Codex instance last reported when probed: its install state, version, sign-in
//! and the reason it cannot run. Node's provider registry keeps the same snapshots, probes in the
//! background and pushes `providerStatuses`; here a probe's result lands in `STATUSES`, the
//! catalog (`provider_jobs::catalog`) and `server.getConfig` overlay it onto their pending entries
//! (Node's `makePendingCodexProvider`), and `generation` tells config subscribers to look again.
mod codex;

use serde_json::Value;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        LazyLock, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread,
};

pub(crate) use codex::Status;

type Key = (PathBuf, String);
static STATUSES: LazyLock<Mutex<BTreeMap<Key, Value>>> = LazyLock::new(Mutex::default);
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// Changes whenever a probe stores a result.
pub(crate) fn generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

/// Probes the enabled Codex instances, or only `selected`, and waits for every answer. A disabled
/// instance is never probed: its pending entry already says so.
pub(crate) fn refresh(dir: &Path, selected: Option<&str>) {
    let instances = crate::provider_jobs::codex_instances(dir);
    thread::scope(|scope| {
        for instance in instances
            .iter()
            .filter(|i| i.enabled && selected.is_none_or(|id| id == i.id))
        {
            scope.spawn(move || {
                let checked_at =
                    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
                let fields = codex::probe(&instance.binary).fields(true, &checked_at);
                STATUSES
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .insert((dir.to_owned(), instance.id.clone()), fields);
                GENERATION.fetch_add(1, Ordering::Release);
            });
        }
    });
}

/// Probes every enabled Codex instance without holding up the caller, as Node does at startup.
pub(crate) fn start(dir: PathBuf) {
    // fire-and-forget: nothing waits on the probes; each stores its own result as it finishes.
    tokio::task::spawn_blocking(move || refresh(&dir, None));
}

/// Replaces the status of each probed Codex entry of `providers`; a pending message goes with it.
pub(crate) fn overlay(dir: &Path, providers: &mut [Value]) {
    let statuses = STATUSES.lock().unwrap_or_else(|error| error.into_inner());
    for provider in providers.iter_mut().filter(|p| p["driver"] == "codex") {
        let Some(id) = provider["instanceId"].as_str() else {
            continue;
        };
        let Some(fields) = statuses.get(&(dir.to_owned(), id.to_owned())) else {
            continue;
        };
        if let Some(entry) = provider.as_object_mut() {
            entry.remove("message");
            entry.extend(fields.as_object().cloned().unwrap_or_default());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_probed_entry_replaces_the_pending_status_and_its_message() {
        let dir = Path::new("overlay-test");
        let pending = Status::pending(true).fields(true, "then");
        let entry = |id: &str, driver: &str| {
            let mut entry = json!({"instanceId":id,"driver":driver,"enabled":true});
            entry
                .as_object_mut()
                .unwrap()
                .extend(pending.as_object().cloned().unwrap());
            entry
        };
        let mut providers = [
            entry("probed", "codex"),
            entry("other", "codex"),
            entry("probed", "claudeAgent"),
        ];
        let ready = json!({"installed":true,"version":"1.2.3","status":"ready",
            "auth":{"status":"authenticated"},"checkedAt":"now"});
        let before = generation();
        STATUSES
            .lock()
            .unwrap()
            .insert((dir.to_owned(), "probed".into()), ready.clone());
        GENERATION.fetch_add(1, Ordering::Release);
        assert!(generation() > before);
        overlay(dir, &mut providers);
        assert_eq!(providers[0]["status"], "ready");
        assert_eq!(providers[0]["version"], "1.2.3");
        assert!(providers[0].get("message").is_none());
        assert_eq!(providers[0]["enabled"], true);
        // Other instances and drivers keep their pending status.
        assert_eq!(providers[1]["status"], "warning");
        assert_eq!(providers[2]["status"], "warning");
    }
}
