//! Cross-provider autonomous model router.
//!
//! Combines task complexity (`model_router::Tier`), per-provider usage/quota headroom,
//! 429/exhaustion cooldowns, and local system resource pressure into an ordered fallback
//! chain so an autonomous PM loop can fail over mid-turn without human intervention.

use crate::{
    model_router::{self, Tier},
    provider_run::Provider,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::Path,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const HARD_QUOTA_CUTOFF_PCT: f64 = 98.0;
const DEFAULT_COOLDOWN: Duration = Duration::from_secs(300);

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum SystemPressure {
    Normal,
    Elevated,
    Critical,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SystemResources {
    pub free_ram_mb: u64,
    pub total_ram_mb: u64,
    pub free_ram_pct: f64,
    pub cpu_count: usize,
    pub cpu_usage_pct: Option<f64>,
    pub active_jobs: usize,
    pub pressure: SystemPressure,
}

impl SystemResources {
    pub(crate) fn sample(active_jobs: usize) -> Self {
        let host = crate::serve::diagnostics::process::sample_host_metrics(Path::new("."));
        // Integration tests share a loaded CI runner; this keeps the gates off host CPU and
        // RAM there while the job-count limits still apply.
        if std::env::var_os("T3CODE_IGNORE_HOST_LOAD").is_some() {
            return Self::from_metrics(0, 0, host.cpu_count as usize, active_jobs);
        }
        let mb = 1024 * 1024;
        Self::from_metrics_with_cpu(
            host.available_memory_bytes / mb,
            host.total_memory_bytes / mb,
            host.cpu_count as usize,
            host.cpu_utilization.map(|u| (u * 100.0).clamp(0.0, 100.0)),
            active_jobs,
        )
    }

    pub(crate) fn from_metrics(
        free_ram_mb: u64,
        total_ram_mb: u64,
        cpu_count: usize,
        active_jobs: usize,
    ) -> Self {
        Self::from_metrics_with_cpu(free_ram_mb, total_ram_mb, cpu_count, None, active_jobs)
    }

    pub(crate) fn from_metrics_with_cpu(
        free_ram_mb: u64,
        total_ram_mb: u64,
        cpu_count: usize,
        cpu_usage_pct: Option<f64>,
        active_jobs: usize,
    ) -> Self {
        let cpu_count = cpu_count.max(1);
        let free_ram_pct = if total_ram_mb > 0 {
            (free_ram_mb as f64 / total_ram_mb as f64) * 100.0
        } else {
            100.0
        };
        let pressure = if (total_ram_mb > 0 && (free_ram_pct < 12.0 || free_ram_mb < 1024))
            || cpu_usage_pct.is_some_and(|cpu| cpu >= 90.0)
            || active_jobs >= cpu_count.saturating_mul(2)
        {
            SystemPressure::Critical
        } else if (total_ram_mb > 0 && free_ram_pct < 22.0)
            || cpu_usage_pct.is_some_and(|cpu| cpu >= 75.0)
            || active_jobs >= cpu_count
        {
            SystemPressure::Elevated
        } else {
            SystemPressure::Normal
        };
        Self {
            free_ram_mb,
            total_ram_mb,
            free_ram_pct,
            cpu_count,
            cpu_usage_pct,
            active_jobs,
            pressure,
        }
    }

    /// Recommended concurrent worker cap for autonomous PM task splitting.
    pub(crate) fn recommended_max_workers(&self) -> usize {
        match self.pressure {
            SystemPressure::Normal => self.cpu_count.clamp(1, 6),
            SystemPressure::Elevated => (self.cpu_count / 2).clamp(1, 3),
            SystemPressure::Critical => 1,
        }
    }
}

/// Hysteresis gate for `provider_jobs::worker`: blocks new-thread claims while the host
/// is overloaded, paces consecutive dispatches so OS metrics can reflect newly spawned
/// processes, and waits until load stays healthy for `recovery_hold` before draining.
#[derive(Debug)]
pub(crate) struct LoadGate {
    recovery_hold: Duration,
    dispatch_cooldown: Duration,
    gated: bool,
    normal_since: Option<Instant>,
    last_dispatch_at: Option<Instant>,
}

impl LoadGate {
    pub(crate) fn new(recovery_hold: Duration) -> Self {
        Self::with_dispatch_cooldown(recovery_hold, Duration::ZERO)
    }

    pub(crate) fn with_dispatch_cooldown(
        recovery_hold: Duration,
        dispatch_cooldown: Duration,
    ) -> Self {
        Self {
            recovery_hold,
            dispatch_cooldown,
            gated: false,
            normal_since: None,
            last_dispatch_at: None,
        }
    }

    pub(crate) fn is_gated(&self) -> bool {
        self.gated
    }

    pub(crate) fn record_dispatch(&mut self, now: Instant) {
        self.last_dispatch_at = Some(now);
    }

    pub(crate) fn can_dispatch(&mut self, resources: &SystemResources, now: Instant) -> bool {
        // Never starve the first job: always allow progress when nothing is running locally.
        if resources.active_jobs == 0 {
            self.gated = false;
            self.normal_since = None;
            return true;
        }
        let overloaded = resources.pressure == SystemPressure::Critical
            || resources.active_jobs >= resources.recommended_max_workers();
        if overloaded {
            self.gated = true;
            self.normal_since = None;
            return false;
        }
        if !self.dispatch_cooldown.is_zero()
            && self
                .last_dispatch_at
                .is_some_and(|at| now.saturating_duration_since(at) < self.dispatch_cooldown)
        {
            return false;
        }
        if !self.gated {
            return true;
        }
        let since = *self.normal_since.get_or_insert(now);
        if now.saturating_duration_since(since) >= self.recovery_hold {
            self.gated = false;
            self.normal_since = None;
            true
        } else {
            false
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct UsageSnapshot {
    pub used_percent: f64,
    pub resets_at_ms: Option<i64>,
}

#[derive(Clone, Debug)]
pub(crate) struct InstanceInput {
    pub instance_id: String,
    pub provider: Provider,
    pub enabled: bool,
    pub default_model: Option<String>,
    pub usage: Option<UsageSnapshot>,
    pub active_jobs: usize,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProviderCandidate {
    pub instance_id: String,
    pub driver: &'static str,
    #[serde(skip)]
    pub provider: Provider,
    pub selection: Value,
    pub score: i32,
    pub headroom_pct: f64,
    pub local_heavy: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RejectedCandidate {
    pub instance_id: String,
    pub reason: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RoutePlan {
    pub tier: Tier,
    pub resources: SystemResources,
    pub candidates: Vec<ProviderCandidate>,
    pub rejected: Vec<RejectedCandidate>,
}

impl RoutePlan {
    pub(crate) fn primary(&self) -> Option<&ProviderCandidate> {
        self.candidates.first()
    }
}

#[derive(Clone, Debug)]
struct CooldownEntry {
    until: Instant,
    reason: String,
}

#[derive(Default)]
pub(crate) struct CooldownRegistry {
    entries: Mutex<HashMap<String, CooldownEntry>>,
}

static COOLDOWNS: LazyLock<CooldownRegistry> = LazyLock::new(CooldownRegistry::default);

pub(crate) fn cooldowns() -> &'static CooldownRegistry {
    &COOLDOWNS
}

impl CooldownRegistry {
    pub(crate) fn mark(&self, instance_id: &str, reason: impl Into<String>, ttl: Duration) {
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(
            instance_id.to_owned(),
            CooldownEntry {
                until: Instant::now() + ttl,
                reason: reason.into(),
            },
        );
    }

    pub(crate) fn mark_until_reset(
        &self,
        instance_id: &str,
        resets_at_ms: Option<i64>,
        reason: impl Into<String>,
    ) {
        let ttl = resets_at_ms
            .and_then(|reset| reset.checked_sub(now_ms()))
            .filter(|delta| *delta > 0)
            .map(|delta| Duration::from_millis((delta as u64).min(3_600_000)))
            .unwrap_or(DEFAULT_COOLDOWN);
        self.mark(instance_id, reason, ttl);
    }

    pub(crate) fn clear(&self, instance_id: &str) {
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(instance_id);
    }

    pub(crate) fn active_reason(&self, instance_id: &str) -> Option<String> {
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        match map.get(instance_id) {
            Some(entry) if entry.until > now => Some(entry.reason.clone()),
            Some(_) => {
                map.remove(instance_id);
                None
            }
            None => None,
        }
    }
}

pub(crate) fn plan_from_inputs(
    prompt: &str,
    design: bool,
    allow_jev: bool,
    preferred_instance: Option<&str>,
    instances: &[InstanceInput],
    resources: SystemResources,
    cooldown_registry: &CooldownRegistry,
) -> RoutePlan {
    let mut tier = model_router::route(prompt, design, allow_jev);
    if resources.pressure == SystemPressure::Critical && !design && prompt.trim().len() <= 256 {
        // Under critical host pressure, keep short/non-design prompts on Fast tier.
        tier = Tier::Fast;
    }

    let mut candidates = Vec::new();
    let mut rejected = Vec::new();

    for item in instances {
        if !item.enabled {
            rejected.push(RejectedCandidate {
                instance_id: item.instance_id.clone(),
                reason: "disabled".into(),
            });
            continue;
        }
        if let Some(reason) = cooldown_registry.active_reason(&item.instance_id) {
            rejected.push(RejectedCandidate {
                instance_id: item.instance_id.clone(),
                reason: format!("cooldown: {reason}"),
            });
            continue;
        }
        let headroom_pct = match &item.usage {
            Some(u) if u.used_percent >= HARD_QUOTA_CUTOFF_PCT => {
                rejected.push(RejectedCandidate {
                    instance_id: item.instance_id.clone(),
                    reason: format!("quota exhausted ({:.0}% used)", u.used_percent),
                });
                continue;
            }
            Some(u) => (100.0 - u.used_percent).clamp(0.0, 100.0),
            None => 75.0,
        };

        let Some(selection) = selection_for_provider(
            tier,
            item.provider,
            &item.instance_id,
            item.default_model.as_deref(),
        ) else {
            rejected.push(RejectedCandidate {
                instance_id: item.instance_id.clone(),
                reason: "no model configured for provider".into(),
            });
            continue;
        };

        let local_heavy = is_local_heavy(item.provider);
        let mut score: i32 = 0;

        // 1. Tier/provider fit
        score += provider_tier_fit(item.provider, tier);

        // 2. Remaining quota headroom (0..=100)
        score += headroom_pct.round() as i32;

        // 3. Sticky preference bonus (tie-breaker so existing thread provider stays stable)
        if preferred_instance == Some(item.instance_id.as_str()) {
            score += 20;
        }

        // 4. Concurrency penalty per active job on this instance
        score -= (item.active_jobs.min(10) as i32) * 15;

        // 5. System load penalty for local-heavy runners
        if local_heavy {
            score -= match resources.pressure {
                SystemPressure::Normal => 0,
                SystemPressure::Elevated => 40,
                SystemPressure::Critical => 120,
            };
        }

        candidates.push(ProviderCandidate {
            instance_id: item.instance_id.clone(),
            driver: item.provider.driver(),
            provider: item.provider,
            selection,
            score,
            headroom_pct,
            local_heavy,
        });
    }

    candidates.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.instance_id.cmp(&b.instance_id))
    });

    RoutePlan {
        tier,
        resources,
        candidates,
        rejected,
    }
}

/// Build an ordered cross-provider fallback plan from Studio `settings.json` + live usage readings.
pub(crate) fn plan_for_settings(
    dir: &Path,
    settings: &Value,
    overrides: Option<&Value>,
    prompt: &str,
    design: bool,
    preferred_instance: Option<&str>,
    active_jobs_by_instance: &HashMap<String, usize>,
) -> RoutePlan {
    let mut instances = Vec::new();
    if let Some(map) = settings["providerInstances"].as_object() {
        for (id, cfg) in map {
            let Some(driver) = cfg["driver"].as_str() else {
                continue;
            };
            let Some(provider) = parse_provider(driver) else {
                continue;
            };
            let base_enabled = cfg["enabled"].as_bool().unwrap_or(true);
            let override_enabled = overrides
                .and_then(|o| o["providerInstances"][id]["enabled"].as_bool())
                .unwrap_or(true);
            let default_model = cfg["defaultModel"]
                .as_str()
                .or_else(|| cfg["model"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "auto")
                .map(ToOwned::to_owned);
            let usage = crate::serve::usage::instance_usage_percent(dir, id, cfg).map(
                |(used_percent, resets_at_ms)| UsageSnapshot {
                    used_percent,
                    resets_at_ms,
                },
            );
            let active_jobs = active_jobs_by_instance.get(id).copied().unwrap_or(0);
            instances.push(InstanceInput {
                instance_id: id.clone(),
                provider,
                enabled: base_enabled && override_enabled,
                default_model,
                usage,
                active_jobs,
            });
        }
    }
    let total_active: usize = active_jobs_by_instance.values().sum();
    let resources = SystemResources::sample(total_active);
    plan_from_inputs(
        prompt,
        design,
        false,
        preferred_instance,
        &instances,
        resources,
        cooldowns(),
    )
}

/// Record a rate-limit/quota failure for `failed_instance` and return the next candidate
/// so the caller can hand off the same turn in the same worktree with the same MCP tools.
pub(crate) fn failover_next(
    plan: &RoutePlan,
    failed_instance: &str,
    reason: &str,
    resets_at_ms: Option<i64>,
) -> Option<ProviderCandidate> {
    cooldowns().mark_until_reset(failed_instance, resets_at_ms, reason);
    plan.candidates
        .iter()
        .find(|c| {
            c.instance_id != failed_instance && cooldowns().active_reason(&c.instance_id).is_none()
        })
        .cloned()
}

fn selection_for_provider(
    tier: Tier,
    provider: Provider,
    instance: &str,
    default_model: Option<&str>,
) -> Option<Value> {
    if let Some(sel) = tier.selection(provider, instance) {
        return Some(sel);
    }
    let model = match (provider, tier) {
        (Provider::Antigravity, Tier::Fast) => default_model.unwrap_or("gemini-2.5-flash"),
        (Provider::Antigravity, Tier::Balanced) => default_model.unwrap_or("gemini-2.5-pro"),
        (Provider::Antigravity, Tier::Deep) => default_model.unwrap_or("gemini-2.5-pro"),
        (
            Provider::OpenCode
            | Provider::Cursor
            | Provider::Kiro
            | Provider::LocalAcp
            | Provider::Pi
            | Provider::Muse
            | Provider::Fx,
            _,
        ) => default_model.unwrap_or("default"),
        (Provider::Codex | Provider::Claude, _) => return None,
    };
    Some(json!({"instanceId": instance, "model": model, "options": []}))
}

fn provider_tier_fit(provider: Provider, tier: Tier) -> i32 {
    match (provider, tier) {
        (Provider::Claude | Provider::Codex, Tier::Deep) => 40,
        (Provider::Antigravity, Tier::Deep) => 35,
        (
            Provider::Claude
            | Provider::Codex
            | Provider::Antigravity
            | Provider::Cursor
            | Provider::OpenCode,
            Tier::Balanced,
        ) => 30,
        (
            Provider::Claude
            | Provider::Codex
            | Provider::Antigravity
            | Provider::OpenCode
            | Provider::Kiro,
            Tier::Fast,
        ) => 25,
        _ => 15,
    }
}

fn is_local_heavy(provider: Provider) -> bool {
    matches!(provider, Provider::LocalAcp | Provider::Pi | Provider::Muse)
}

fn parse_provider(driver: &str) -> Option<Provider> {
    match driver {
        "codex" => Some(Provider::Codex),
        "claudeAgent" | "claude" => Some(Provider::Claude),
        "kiro" => Some(Provider::Kiro),
        "fx" => Some(Provider::Fx),
        "antigravity" => Some(Provider::Antigravity),
        "localAcp" => Some(Provider::LocalAcp),
        "cursor" => Some(Provider::Cursor),
        "opencode" => Some(Provider::OpenCode),
        "pi" => Some(Provider::Pi),
        "muse" => Some(Provider::Muse),
        _ => None,
    }
}

fn now_ms() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inst(
        id: &str,
        provider: Provider,
        used_percent: Option<f64>,
        active_jobs: usize,
    ) -> InstanceInput {
        InstanceInput {
            instance_id: id.into(),
            provider,
            enabled: true,
            default_model: None,
            usage: used_percent.map(|u| UsageSnapshot {
                used_percent: u,
                resets_at_ms: None,
            }),
            active_jobs,
        }
    }

    #[test]
    fn routes_away_from_exhausted_provider_to_backup() {
        let reg = CooldownRegistry::default();
        let instances = vec![
            inst("claude-1", Provider::Claude, Some(99.0), 0),
            inst("codex-1", Provider::Codex, Some(15.0), 0),
            inst("agy-1", Provider::Antigravity, Some(40.0), 0),
        ];
        let plan = plan_from_inputs(
            "Architect the auth migration",
            false,
            false,
            Some("claude-1"),
            &instances,
            SystemResources::from_metrics(16_384, 32_768, 8, 0),
            &reg,
        );
        assert_eq!(plan.tier, Tier::Deep);
        assert_eq!(plan.primary().unwrap().instance_id, "codex-1");
        assert_eq!(plan.candidates[1].instance_id, "agy-1");
        assert_eq!(plan.rejected.len(), 1);
        assert_eq!(plan.rejected[0].instance_id, "claude-1");
    }

    #[test]
    fn cooldown_skips_rate_limited_provider_for_same_turn_failover() {
        let reg = CooldownRegistry::default();
        let instances = vec![
            inst("claude-1", Provider::Claude, Some(20.0), 0),
            inst("codex-1", Provider::Codex, Some(25.0), 0),
        ];
        let first = plan_from_inputs(
            "Fix the parser",
            false,
            false,
            Some("claude-1"),
            &instances,
            SystemResources::from_metrics(16_384, 32_768, 8, 0),
            &reg,
        );
        assert_eq!(first.primary().unwrap().instance_id, "claude-1");

        reg.mark("claude-1", "429 rate limit", Duration::from_secs(60));
        let second = plan_from_inputs(
            "Fix the parser",
            false,
            false,
            Some("claude-1"),
            &instances,
            SystemResources::from_metrics(16_384, 32_768, 8, 0),
            &reg,
        );
        assert_eq!(second.primary().unwrap().instance_id, "codex-1");
    }

    #[test]
    fn critical_system_load_penalizes_local_heavy_and_throttles_workers() {
        let reg = CooldownRegistry::default();
        let resources = SystemResources::from_metrics(512, 16_384, 8, 2);
        assert_eq!(resources.pressure, SystemPressure::Critical);
        assert_eq!(resources.recommended_max_workers(), 1);

        let instances = vec![
            inst("local-1", Provider::LocalAcp, Some(0.0), 0),
            inst("claude-1", Provider::Claude, Some(30.0), 0),
        ];
        let plan = plan_from_inputs(
            "Summarize this",
            false,
            false,
            None,
            &instances,
            resources,
            &reg,
        );
        assert_eq!(plan.tier, Tier::Fast);
        assert_eq!(plan.primary().unwrap().instance_id, "claude-1");
    }

    #[test]
    fn load_gate_holds_during_overload_and_waits_for_recovery_duration() {
        let mut gate = LoadGate::new(Duration::from_secs(10));
        let t0 = Instant::now();
        let healthy = SystemResources::from_metrics(16_384, 32_768, 8, 1);
        let overloaded = SystemResources::from_metrics(512, 16_384, 8, 1);

        assert!(gate.can_dispatch(&healthy, t0));
        assert!(!gate.can_dispatch(&overloaded, t0 + Duration::from_secs(1)));

        // Load recovers briefly, must still hold until full 10s recovery window passes.
        assert!(!gate.can_dispatch(&healthy, t0 + Duration::from_secs(2)));
        assert!(!gate.can_dispatch(&healthy, t0 + Duration::from_secs(11)));

        // Brief spike resets the recovery timer.
        assert!(!gate.can_dispatch(&overloaded, t0 + Duration::from_secs(11)));
        assert!(!gate.can_dispatch(&healthy, t0 + Duration::from_secs(12)));
        assert!(!gate.can_dispatch(&healthy, t0 + Duration::from_secs(21)));
        assert!(gate.can_dispatch(&healthy, t0 + Duration::from_secs(22)));
    }

    #[test]
    fn cpu_saturation_triggers_critical_pressure_and_load_gate() {
        let mut gate = LoadGate::new(Duration::from_secs(45));
        let t0 = Instant::now();
        // When active_jobs == 0, progress is never starved even if host CPU is busy.
        let cpu_hot_idle = SystemResources::from_metrics_with_cpu(16_384, 32_768, 8, Some(94.0), 0);
        assert_eq!(cpu_hot_idle.pressure, SystemPressure::Critical);
        assert!(gate.can_dispatch(&cpu_hot_idle, t0));

        let cpu_hot_busy = SystemResources::from_metrics_with_cpu(16_384, 32_768, 8, Some(94.0), 1);
        assert!(!gate.can_dispatch(&cpu_hot_busy, t0));

        let cpu_warm = SystemResources::from_metrics_with_cpu(16_384, 32_768, 8, Some(78.0), 0);
        assert_eq!(cpu_warm.pressure, SystemPressure::Elevated);
    }

    #[test]
    fn load_gate_dispatch_cooldown_paces_burst_spawns() {
        let mut gate =
            LoadGate::with_dispatch_cooldown(Duration::from_secs(45), Duration::from_secs(3));
        let t0 = Instant::now();
        let idle = SystemResources::from_metrics(16_384, 32_768, 8, 0);
        let one_active = SystemResources::from_metrics(16_384, 32_768, 8, 1);

        assert!(gate.can_dispatch(&idle, t0));
        gate.record_dispatch(t0);

        // Immediate next loop iteration (15ms later) must wait for dispatch cooldown.
        assert!(!gate.can_dispatch(&one_active, t0 + Duration::from_millis(15)));
        assert!(!gate.is_gated());

        // Once cooldown elapses and load is still healthy, next job can dispatch.
        assert!(gate.can_dispatch(&one_active, t0 + Duration::from_secs(3)));
    }
}
