//! What each listed Codex instance last reported when probed: its install state, version, sign-in
//! and the reason it cannot run. Node's provider registry keeps the same snapshots, probes in the
//! background and pushes `providerStatuses`; here a probe's result lands in `STATUSES`, the
//! catalog (`provider_jobs::catalog`) and `server.getConfig` overlay it onto their pending entries
//! (Node's `makePendingCodexProvider`), and `generation` tells config subscribers to look again.
mod codex;
mod codex_models;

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
/// Each probed instance's status and when it was checked.
static STATUSES: LazyLock<Mutex<BTreeMap<Key, (Status, String)>>> = LazyLock::new(Mutex::default);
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
                let status = codex::probe(&instance.binary);
                STATUSES
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .insert((dir.to_owned(), instance.id.clone()), (status, checked_at));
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

/// Replaces the status of each probed, enabled Codex entry of `providers`, and a pending message
/// goes with it. An answered probe also lists its models, skills and slash commands; the entry's
/// pending models are its custom ones.
pub(crate) fn overlay(dir: &Path, providers: &mut [Value]) {
    let statuses = STATUSES.lock().unwrap_or_else(|error| error.into_inner());
    for provider in providers
        .iter_mut()
        .filter(|p| p["driver"] == "codex" && p["enabled"] == true)
    {
        let Some(id) = provider["instanceId"].as_str() else {
            continue;
        };
        let Some((status, checked_at)) = statuses.get(&(dir.to_owned(), id.to_owned())) else {
            continue;
        };
        let listing = status.listing(&provider["models"]);
        let Some(entry) = provider.as_object_mut() else {
            continue;
        };
        entry.remove("message");
        if let Value::Object(fields) = status.fields(true, checked_at) {
            entry.extend(fields);
        }
        if let Some((models, skills, slash_commands)) = listing {
            entry.insert("models".into(), models);
            entry.insert("skills".into(), skills);
            entry.insert("slashCommands".into(), slash_commands);
        }
        let required = status.update_required(&entry["models"]);
        if required.is_empty() {
            entry.remove("updateRequiredModels");
        } else {
            entry.insert("updateRequiredModels".into(), required.into());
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
        providers[0]["models"] =
            json!([{"slug":"mine","name":"mine","isCustom":true,"capabilities":null}]);
        let before = generation();
        STATUSES.lock().unwrap().insert(
            (dir.to_owned(), "probed".into()),
            (codex::ready_for_tests(), "now".into()),
        );
        GENERATION.fetch_add(1, Ordering::Release);
        assert!(generation() > before);
        overlay(dir, &mut providers);
        assert_eq!(providers[0]["status"], "ready");
        assert_eq!(providers[0]["version"], "1.2.3");
        assert_eq!(providers[0]["checkedAt"], "now");
        assert!(providers[0].get("message").is_none());
        assert_eq!(providers[0]["enabled"], true);
        // The probe's models come first, then the custom ones; the commands come with them.
        let slugs: Vec<_> = providers[0]["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["slug"].as_str().unwrap())
            .collect();
        assert_eq!(slugs, ["gpt-5.6-sol", "mine"]);
        assert_eq!(providers[0]["slashCommands"][0]["name"], "compact");
        // Other instances and drivers keep their pending status.
        assert_eq!(providers[1]["status"], "warning");
        assert_eq!(providers[2]["status"], "warning");
        // A disabled instance keeps saying so, whatever an earlier probe found.
        let mut disabled = [entry("probed", "codex")];
        disabled[0]["enabled"] = json!(false);
        overlay(dir, &mut disabled);
        assert_eq!(disabled[0]["status"], "warning");
    }
}
