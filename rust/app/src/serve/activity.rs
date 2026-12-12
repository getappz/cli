use serde::Deserialize;
use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use uuid::Uuid;

#[derive(Default)]
pub(super) struct Activity(Mutex<VecDeque<Lease>>);

struct Lease {
    socket: Uuid,
    client: String,
    expires: Instant,
    foreground: bool,
    low_power: bool,
    provider_status: bool,
    /// The folders whose status this client is looking at.
    vcs_status: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Report {
    client_id: String,
    client_kind: String,
    visible: bool,
    focused: bool,
    recently_interacted: bool,
    scopes: Vec<serde_json::Value>,
    observed_at: String,
    ttl_ms: Option<f64>,
    low_power_mode: Option<String>,
    app_state: Option<String>,
}

pub(super) struct Connection<'a> {
    activity: &'a Activity,
    id: Uuid,
}

impl Activity {
    pub(super) fn connect(&self) -> Connection<'_> {
        Connection {
            activity: self,
            id: Uuid::new_v4(),
        }
    }

    pub(super) fn poll_providers(&self, performance: bool, pause_low_power: bool) -> bool {
        let now = Instant::now();
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|lease| {
                lease.expires > now
                    && lease.provider_status
                    && (performance || lease.foreground)
                    && !(pause_low_power && lease.low_power)
            })
    }

    /// Whether a client that may cost this host work is showing `cwd`'s status.
    pub(super) fn watches_status(
        &self,
        cwd: &str,
        performance: bool,
        pause_low_power: bool,
    ) -> bool {
        let now = Instant::now();
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|lease| {
                lease.expires > now
                    && (performance || lease.foreground)
                    && !(pause_low_power && lease.low_power)
                    && lease.vcs_status.iter().any(|watched| watched == cwd)
            })
    }
}

impl Connection<'_> {
    pub(super) fn report(&self, input: &serde_json::Value) -> Option<()> {
        let report: Report = serde_json::from_value(input.clone()).ok()?;
        let client = report.client_id.trim();
        if client.is_empty()
            || client.encode_utf16().count() > 128
            || !matches!(
                report.client_kind.as_str(),
                "web" | "desktop-renderer" | "mobile" | "unknown"
            )
            || !matches!(
                report.low_power_mode.as_deref(),
                None | Some("true" | "false" | "unknown")
            )
            || !matches!(
                report.app_state.as_deref(),
                None | Some("active" | "inactive" | "background" | "unknown")
            )
            || chrono::DateTime::parse_from_rfc3339(&report.observed_at).is_err()
            || !report
                .scopes
                .iter()
                .all(|scope| match scope["type"].as_str() {
                    Some("server-config" | "diagnostics") => true,
                    Some("provider-status") => scope
                        .get("instanceId")
                        .is_none_or(|id| id.as_str().is_some_and(|s| !s.trim().is_empty())),
                    Some("git-refs" | "vcs-status") => scope["cwd"].is_string(),
                    Some("thread") => scope["threadId"]
                        .as_str()
                        .is_some_and(|id| !id.trim().is_empty()),
                    _ => false,
                })
        {
            return None;
        }
        let now = Instant::now();
        let lease = Lease {
            socket: self.id,
            client: client.to_owned(),
            expires: now
                + Duration::from_millis(
                    report.ttl_ms.unwrap_or(45_000.).clamp(1_000., 120_000.) as u64
                ),
            foreground: report.visible && (report.focused || report.recently_interacted),
            low_power: report.low_power_mode.as_deref() == Some("true"),
            provider_status: report.scopes.iter().any(|scope| {
                scope["type"] == "provider-status" && scope.get("instanceId").is_none()
            }),
            vcs_status: report
                .scopes
                .iter()
                .filter(|scope| scope["type"] == "vcs-status")
                .filter_map(|scope| scope["cwd"].as_str().map(str::to_owned))
                .collect(),
        };
        let mut leases = self.activity.0.lock().unwrap_or_else(|e| e.into_inner());
        leases.retain(|l| l.expires > now && !(l.socket == self.id && l.client == client));
        if leases.iter().filter(|l| l.socket == self.id).count() >= 16
            && let Some(oldest) = leases.iter().position(|l| l.socket == self.id)
        {
            leases.remove(oldest);
        }
        leases.push_back(lease);
        Some(())
    }
}

impl Drop for Connection<'_> {
    fn drop(&mut self) {
        self.activity
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|l| l.socket != self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn same_client_on_two_sockets_keeps_independent_activity() {
        let activity = Activity::default();
        let left = activity.connect();
        let right = activity.connect();
        let mut report = json!({"clientId":"desktop","clientKind":"desktop-renderer","visible":true,"focused":true,"recentlyInteracted":false,"observedAt":"2026-12-09T00:00:00Z","scopes":[{"type":"provider-status"}]});
        left.report(&report).unwrap();
        report["visible"] = false.into();
        right.report(&report).unwrap();
        assert!(activity.poll_providers(false, true));
        drop(left);
        assert!(!activity.poll_providers(false, true));
        assert!(activity.poll_providers(true, false));
        drop(right);
        assert!(!activity.poll_providers(true, false));
    }

    #[test]
    fn status_is_watched_only_by_a_client_showing_that_folder() {
        let activity = Activity::default();
        let socket = activity.connect();
        let mut report = json!({"clientId":"web","clientKind":"web","visible":true,"focused":true,"recentlyInteracted":false,"observedAt":"2026-12-09T00:00:00Z","scopes":[{"type":"vcs-status","cwd":"/repo"}]});
        assert!(!activity.watches_status("/repo", true, false));
        socket.report(&report).unwrap();
        assert!(activity.watches_status("/repo", false, true));
        assert!(!activity.watches_status("/other", false, true));
        report["visible"] = false.into();
        report["lowPowerMode"] = "true".into();
        socket.report(&report).unwrap();
        assert!(!activity.watches_status("/repo", false, false));
        assert!(activity.watches_status("/repo", true, false));
        assert!(!activity.watches_status("/repo", true, true));
    }
}
