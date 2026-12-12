use super::{
    Path, PathBuf, Value, enabled, fs, host_path, instance_environment, instances, iso, json, now,
    provider_root, reset_credits, timestamp,
};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    sync::{Condvar, LazyLock, Mutex},
    time::{Duration, Instant},
};

struct Reading {
    signature: [u8; 32],
    login: Option<(String, PathBuf)>,
    attempted: Instant,
    refreshing: bool,
    provider: Option<Value>,
}

static READINGS: LazyLock<Mutex<BTreeMap<(PathBuf, String), Reading>>> =
    LazyLock::new(Mutex::default);
static READING_READY: Condvar = Condvar::new();

fn signature(instance: &Value) -> [u8; 32] {
    Sha256::digest(instance.to_string().as_bytes()).into()
}

fn settings(dir: &Path) -> Option<Value> {
    fs::read_to_string(dir.join("settings.json"))
        .ok()
        .and_then(|text| crate::theme_cli::parse_settings(&text))
}

fn local_config(instance: &Value, provider: &str, home_var: &str) -> Option<(PathBuf, PathBuf)> {
    if instance["config"]["setupMode"] == "managed"
        || instance["environment"]
            .as_array()
            .is_some_and(|items| items.iter().any(|entry| entry["name"] != home_var))
    {
        return None;
    }
    let home = provider_root(instance, provider)?.parent()?.to_owned();
    let executable = instance["config"]["binaryPath"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(provider);
    Some((crate::policy_cli::expand(executable), home))
}

fn login_path(home: &Path) -> PathBuf {
    fs::canonicalize(home).unwrap_or_else(|_| home.to_owned())
}

fn account_path(instance: &Value, home: &Path) -> PathBuf {
    let explicit = instance["config"]["homePath"]
        .as_str()
        .is_some_and(|s| !s.trim().is_empty())
        || instance_environment(instance, "CLAUDE_CONFIG_DIR")
            .is_some_and(|s| !s.trim().is_empty());
    if explicit {
        home.to_owned()
    } else {
        host_path()
    }
    .join(".claude.json")
}

fn same_settings(dir: &Path, id: &str, instance: &Value) -> bool {
    settings(dir).is_some_and(|saved| saved["providerInstances"][id] == *instance)
}

pub(in crate::serve) fn windows(response: &Value) -> Vec<Value> {
    let snapshot = response["rateLimitsByLimitId"]
        .get("codex")
        .unwrap_or(&response["rateLimits"]);
    if snapshot["limitId"]
        .as_str()
        .is_some_and(|id| id != "codex" && !id.is_empty())
    {
        return Vec::new();
    }
    let monthly = matches!(snapshot["planType"].as_str(), Some("free" | "go"));
    let mut windows = Vec::new();
    let reset = |field: &Value| {
        field
            .as_i64()
            .filter(|n| *n > 0)
            .and_then(|n| n.checked_mul(1000))
            .and_then(iso)
    };
    for (id, fallback) in [
        ("primary", if monthly { 43_200 } else { 300 }),
        ("secondary", 10_080),
    ] {
        let source = &snapshot[id];
        let Some(percent) = source["usedPercent"].as_f64() else {
            continue;
        };
        let mins = source["windowDurationMins"].as_u64().unwrap_or(fallback);
        let (kind, label) = match mins {
            43_200.. => ("monthly", "Monthly"),
            10_080.. => ("weekly", "Weekly"),
            _ => ("session", "Session"),
        };
        let mut window = json!({"id":id,"kind":kind,"label":label,"usedPercent":percent.clamp(0.0,100.0),"windowDurationMins":mins});
        if let Some(time) = reset(&source["resetsAt"]) {
            window["resetsAt"] = time.into();
        }
        windows.push(window);
    }
    let individual = &snapshot["individualLimit"];
    if let Some(remaining) = individual["remainingPercent"].as_f64() {
        let mut window = json!({"id":"individual","kind":"monthly","label":"Monthly credit limit","usedPercent":(100.0-remaining).clamp(0.0,100.0)});
        if let Some(time) = reset(&individual["resetsAt"]) {
            window["resetsAt"] = time.into();
        }
        windows.push(window);
    }
    windows
}

fn claude_window(
    id: &str,
    kind: &str,
    label: &str,
    duration: u32,
    source: &Value,
) -> Option<Value> {
    let percent = source["utilization"].as_f64()?.clamp(0.0, 100.0);
    let mut window = json!({"id":id,"kind":kind,"label":label,
        "usedPercent":percent,"windowDurationMins":duration});
    if let Some(reset) = timestamp(&source["resets_at"]).and_then(iso) {
        window["resetsAt"] = reset.into();
    }
    Some(window)
}

pub(in crate::serve) fn claude_usage(response: &Value) -> Value {
    let limits = &response["rate_limits"];
    let mut report = json!({"checkedAt":iso(now()),"windows":[]});
    if response["rate_limits_available"] != true || limits.is_null() {
        let reason = if response.is_null() || response["rate_limits_available"] == true {
            "probeFailed"
        } else {
            "unsupported"
        };
        report["unavailable"] = json!({"reason":reason});
        return report;
    }
    let mut windows: Vec<_> = [
        claude_window("five_hour", "session", "Session", 300, &limits["five_hour"]),
        claude_window(
            "seven_day",
            "weekly",
            "Weekly",
            10_080,
            &limits["seven_day"],
        ),
    ]
    .into_iter()
    .flatten()
    .collect();
    for source in limits["model_scoped"].as_array().into_iter().flatten() {
        let Some(name) = source["display_name"].as_str() else {
            continue;
        };
        static SCOPED_NAME: LazyLock<regex::Regex> =
            LazyLock::new(|| regex::Regex::new("[^a-z0-9]+").expect("scope separator regex"));
        let normalized = name.to_lowercase();
        let token = SCOPED_NAME.replace_all(&normalized, "_");
        if let Some(window) = claude_window(
            &format!("seven_day_{token}"),
            "weekly",
            &format!("Weekly · {name}"),
            10_080,
            source,
        ) {
            windows.push(window);
        }
    }
    windows.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));

    let percent = |used: &Value, limit: &Value| {
        let (used, limit) = (used.as_f64()?, limit.as_f64()?);
        let result = used / limit * 100.0;
        (used >= 0.0 && limit > 0.0 && result.is_finite()).then_some(result)
    };
    let extra = &limits["extra_usage"];
    let spend = &limits["spend"];
    let currency = spend["used"]["currency"]
        .as_str()
        .filter(|s| !s.trim().is_empty());
    let spend_percent = (spend["enabled"] == true
        && currency.is_some()
        && currency == spend["limit"]["currency"].as_str()
        && spend["used"]["amount_minor"].as_u64().is_some()
        && spend["limit"]["amount_minor"].as_u64().is_some()
        && spend["used"]["exponent"].as_u64().is_some()
        && spend["used"]["exponent"] == spend["limit"]["exponent"])
        .then(|| {
            percent(
                &spend["used"]["amount_minor"],
                &spend["limit"]["amount_minor"],
            )
        })
        .flatten();
    let extra_percent = if extra["is_enabled"] == true {
        if extra["monthly_limit"].as_f64() == Some(0.0) {
            report["zeroSpendCap"] = true.into();
        }
        percent(&extra["used_credits"], &extra["monthly_limit"])
            .or_else(|| extra["utilization"].as_f64().filter(|used| *used >= 0.0))
    } else {
        None
    };
    if let Some(used) = spend_percent.or(extra_percent) {
        windows.push(
            json!({"id":"monthly_spend","kind":"monthly","label":"Monthly spend",
            "usedPercent":used.clamp(0.0,100.0)}),
        );
    }
    report["windows"] = json!(windows);
    report
}

pub(crate) fn refresh_codex_limits(
    dir: &Path,
    selected: Option<&str>,
    active: impl Fn() -> bool + Sync,
) {
    refresh(dir, selected, &[("codex", "codex", "CODEX_HOME")], active);
}

pub(in crate::serve) fn refresh_limits(
    dir: &Path,
    selected: Option<&str>,
    active: impl Fn() -> bool + Sync,
) {
    refresh(
        dir,
        selected,
        &[
            ("codex", "codex", "CODEX_HOME"),
            ("claudeAgent", "claude", "CLAUDE_CONFIG_DIR"),
            ("antigravity", "antigravity", ""),
            ("cursor", "cursor", ""),
            ("opencode", "opencode", ""),
        ],
        active,
    );
}

fn refresh(
    dir: &Path,
    selected: Option<&str>,
    drivers: &[(&str, &str, &str)],
    active: impl Fn() -> bool + Sync,
) {
    if !matches!(crate::policy_cli::installed_policy(), Ok(None)) {
        return;
    }
    let Some(settings) = settings(dir) else {
        return;
    };
    let targets: Vec<_> = drivers
        .iter()
        .flat_map(|&(driver, provider, home_var)| {
            instances(&settings, driver)
                .into_iter()
                .map(move |(id, instance)| (provider, home_var, id, instance))
        })
        .filter(|(provider, _, id, instance)| {
            selected.is_none_or(|selected| selected == id)
                && enabled(instance)
                && instance["usageAccess"] == "allowed"
                && !(*provider == "codex" && crate::codex_managed::managed(instance))
        })
        .collect();
    let active_ref = &active;
    std::thread::scope(|scope| {
        for (provider, home_var, id, instance) in targets {
            scope.spawn(move || {
                if !active_ref() {
                    return;
                }
                let local = if matches!(provider, "antigravity" | "cursor" | "opencode") {
                    None
                } else {
                    let Some(config) = local_config(&instance, provider, home_var) else {
                        return;
                    };
                    Some(config)
                };
                let key = (dir.to_owned(), id.clone());
                let signature = signature(&instance);
                let attempted = {
                    let readings = READINGS.lock().unwrap_or_else(|error| error.into_inner());
                    let (mut readings, _) = READING_READY
                        .wait_timeout_while(readings, Duration::from_secs(8), |readings| {
                            readings
                                .get(&key)
                                .is_some_and(|entry| entry.signature == signature && entry.refreshing)
                        })
                        .unwrap_or_else(|error| error.into_inner());
                    let previous = readings
                        .get(&key)
                        .filter(|entry| entry.signature == signature);
                    if previous.is_some_and(|entry| entry.attempted.elapsed() < Duration::from_secs(30)) {
                        return;
                    }
                    let previous_provider = previous.and_then(|entry| entry.provider.clone());
                    let attempted = Instant::now();
                    if readings.len() > 128 {
                        readings.retain(|_, entry| {
                            entry.refreshing || entry.attempted.elapsed() < Duration::from_secs(3600)
                        });
                    }
                    readings.insert(
                        key.clone(),
                        Reading {
                            signature,
                            login: local
                                .as_ref()
                                .map(|(_, home)| (provider.to_owned(), login_path(home))),
                            attempted,
                            refreshing: true,
                            provider: previous_provider,
                        },
                    );
                    attempted
                };
                let consent_current = || active_ref() && same_settings(dir, &id, &instance);
                let response = if !consent_current() {
                    Err(())
                } else if let Some((executable, home)) = &local {
                    if provider == "claude" {
                        crate::provider_status::claude_limits(executable, dir, home, active_ref)
                            .map(|report| report.map(|usage| {
                                let mut report = json!({"auth":usage.auth,"usageLimits":claude_usage(&usage.response)});
                                if usage.saved_oauth && active_ref() && same_settings(dir, &id, &instance) {
                                    let organization = reset_credits::organization(&account_path(&instance, home)).ok().flatten();
                                    if let Some(organization) = organization.as_deref() {
                                        report["auth"]["workspaceId"] = organization.into();
                                    }
                                    if let Some(version) = usage.version
                                        && report["usageLimits"]["unavailable"].is_null()
                                        && let Ok(Some(token)) = reset_credits::token(home)
                                        && active_ref() && same_settings(dir, &id, &instance)
                                        && let Some(credits) = reset_credits::read_claude(&token, &version)
                                    {
                                        report["usageLimits"]["resetCredits"] = credits;
                                        report["resetIdentity"] = reset_credits::claude_identity(&token, organization.as_deref()).into();
                                        report["resetVersion"] = version.into();
                                    }
                                }
                                report
                            }))
                    } else {
                        codex_usage(executable, home)
                    }
                } else if provider == "cursor" {
                    Ok(super::cursor::usage_limits(
                        dir,
                        &id,
                        &instance,
                        &consent_current,
                    ))
                } else if provider == "opencode" {
                    let mut instance = instance.clone();
                    if let Ok(config) = crate::serve::provider_configuration::open_code_config(
                        dir, &id, instance["config"].clone(),
                    ) {
                        instance["config"] = config;
                    }
                    Ok(Some(json!({
                        "usageLimits": super::opencode_limits::read(&instance, &consent_current)
                    })))
                } else {
                    Ok(Some(
                        json!({"usageLimits":crate::provider_status::antigravity_limits(
                            dir, &id, &instance, &consent_current
                        )}),
                    ))
                };
                let mut readings = READINGS.lock().unwrap_or_else(|error| error.into_inner());
                READING_READY.notify_all();
                let Some(entry) = readings
                    .get_mut(&key)
                    .filter(|entry| entry.signature == signature && entry.attempted == attempted)
                else {
                    return;
                };
                entry.refreshing = false;
                match response {
                    Ok(Some(provider)) if active_ref() => {
                        let keep_previous = provider["usageLimits"]["unavailable"]["reason"]
                            == "probeFailed"
                            && entry.provider.as_ref().is_some_and(|prior| {
                                prior["usageLimits"]["unavailable"].is_null()
                                    && (provider["auth"].is_null() || provider["auth"] == prior["auth"])
                            });
                        if !keep_previous {
                            entry.provider = Some(provider);
                        }
                    }
                    Ok(None) => entry.provider = None,
                    _ => {}
                }
            });
        }
    });
}

fn codex_usage(executable: &Path, home: &Path) -> Result<Option<Value>, ()> {
    let result = crate::provider_run::codex_limits(executable, home).map_err(|_| ())?;
    Ok(result.map(|(account, response)| {
        let mut auth =
            json!({"status":"authenticated","label":"ChatGPT","subscriptionSharing":true});
        if let Some(email) = account["email"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            auth["email"] = email.into();
        }
        if let Some(workspace) = response["accountId"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            auth["workspaceId"] = workspace.into();
        }
        let mut limits = json!({"checkedAt":iso(now()),"windows":windows(&response)});
        if let Some(credits) = reset_credits::codex_credits(&response["rateLimitResetCredits"]) {
            limits["resetCredits"] = credits;
        }
        json!({"auth":auth,"usageLimits":limits})
    }))
}

fn claude_grant<'a>(credits: &'a Value, selected: Option<&str>) -> Option<&'a str> {
    let grant = if let Some(selected) = selected {
        credits["options"]
            .as_array()?
            .iter()
            .find(|option| option["creditId"] == selected)?
    } else {
        credits
    };
    let expiry = &grant[if selected.is_some() {
        "expiresAt"
    } else {
        "nextExpiresAt"
    }];
    if timestamp(expiry).is_some_and(|expiry| expiry <= now()) {
        return None;
    }
    grant[if selected.is_some() {
        "creditId"
    } else {
        "nextCreditId"
    }]
    .as_str()
}

pub(in crate::serve) fn consume_reset_credit(
    dir: &Path,
    input: &Value,
    active: impl Fn() -> bool + Sync,
) -> Result<Value, Value> {
    let id = input["instanceId"].as_str().unwrap_or_default().trim();
    let error = |detail: &str| {
        json!({
            "_tag":"ProviderSetupError","instanceId":id,
            "operation":"consume-reset-credit","detail":detail
        })
    };
    let saved = settings(dir).unwrap_or_default();
    let default;
    let instance = if let Some(instance) = saved["providerInstances"].get(id) {
        instance
    } else if matches!(
        id,
        "claudeAgent"
            | "codex"
            | "antigravity"
            | "kiro"
            | "fx"
            | "muse"
            | "pi"
            | "opencode"
            | "cursor"
    ) {
        default = json!({"driver":id});
        &default
    } else {
        return Err(error("Provider instance not found."));
    };
    if !enabled(instance) {
        return Err(error("This provider is disabled."));
    }
    let (provider, home_var, label) = match instance["driver"].as_str() {
        Some("claudeAgent") => ("claude", "CLAUDE_CONFIG_DIR", "Claude"),
        Some("codex") => ("codex", "CODEX_HOME", "Codex"),
        _ => return Err(error("This provider does not bank reset credits.")),
    };
    if instance["usageAccess"] != "allowed" {
        return Err(error(
            "Allow this provider's usage access before redeeming resets.",
        ));
    }
    if !matches!(crate::policy_cli::installed_policy(), Ok(None)) {
        return Err(error("This provider's reset credits are unavailable."));
    }
    let (executable, home) = local_config(instance, provider, home_var)
        .ok_or_else(|| error("This provider's reset credits are unavailable."))?;
    let selected = match input.get("creditId") {
        Some(value) => Some(
            value
                .as_str()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .ok_or_else(|| error("The reset credit is missing."))?,
        ),
        None => None,
    };
    let permitted = || active() && same_settings(dir, id, instance);
    let account = reset_credits::account(provider, &home);
    let mut claim = account.lock().unwrap_or_else(|error| error.into_inner());
    if !permitted() {
        return Err(error("The request is no longer authorized."));
    }
    let mut snapshot = get(dir, id, instance);
    if provider == "codex" && snapshot.is_none() {
        refresh_codex_limits(dir, Some(id), &permitted);
        snapshot = get(dir, id, instance);
    }
    let Some(snapshot) = snapshot else {
        return Ok(json!({"outcome":"noCredit"}));
    };
    let outcome = if provider == "claude" {
        let limits = &snapshot["usageLimits"];
        let Some(grant) = claude_grant(&limits["resetCredits"], selected) else {
            return Ok(json!({"outcome":"noCredit"}));
        };
        let version = snapshot["resetVersion"]
            .as_str()
            .ok_or_else(|| error(reset_credits::SIGNED_OUT))?;
        let token = reset_credits::token(&home)
            .map_err(error)?
            .ok_or_else(|| error(reset_credits::SIGNED_OUT))?;
        let organization = reset_credits::organization(&account_path(instance, &home))
            .map_err(error)?
            .ok_or_else(|| error(reset_credits::SIGNED_OUT))?;
        if snapshot["resetIdentity"] != reset_credits::claude_identity(&token, Some(&organization))
        {
            return Err(error(
                "Claude changed accounts before the reset. Refresh to check.",
            ));
        }
        claim.redeem(&organization, grant, |key| {
            if !permitted() {
                return Err(("The request is no longer authorized.", false));
            }
            reset_credits::claim_claude(&token, &organization, version, grant, key)
        })
    } else {
        let auth = &snapshot["auth"];
        let email = auth["email"].as_str();
        let workspace = auth["workspaceId"].as_str();
        let identity = workspace
            .map(str::to_owned)
            .or_else(|| email.map(str::to_lowercase))
            .unwrap_or_default();
        claim.redeem(
            &identity,
            "",
            |key| match crate::provider_run::codex_consume_credit(
                &executable,
                &home,
                key,
                email,
                workspace,
                &permitted,
            ) {
                Ok(Some(response)) => match response["outcome"].as_str() {
                    Some("reset") => Ok("reset"),
                    Some("nothingToReset") => Ok("nothingToReset"),
                    Some("noCredit") => Ok("noCredit"),
                    Some("alreadyRedeemed") => Ok("alreadyRedeemed"),
                    _ => Err(("Codex could not redeem the reset credit.", false)),
                },
                Ok(None) => Ok("noCredit"),
                Err(_) => Err(("Codex could not redeem the reset credit.", false)),
            },
        )
    }
    .map_err(error)?;
    let home = login_path(&home);
    READINGS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .retain(|_, entry| {
            !entry
                .login
                .as_ref()
                .is_some_and(|(stored_provider, stored_home)| {
                    stored_provider == provider && *stored_home == home
                })
        });
    READING_READY.notify_all();

    let mut confirmed = false;
    for delay in [0, 1, 2, 4] {
        if !permitted() {
            break;
        }
        if delay > 0 {
            std::thread::sleep(Duration::from_secs(delay));
        }
        refresh_limits(dir, Some(id), &permitted);
        confirmed = get(dir, id, instance).is_some_and(|after| {
            after["usageLimits"]["unavailable"]["reason"] != "probeFailed"
                && after["usageLimits"]["checkedAt"] != snapshot["usageLimits"]["checkedAt"]
        });
        if confirmed || outcome != "reset" {
            break;
        }
        READINGS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&(dir.to_owned(), id.to_owned()));
        READING_READY.notify_all();
    }
    if outcome == "reset" && !confirmed {
        return Err(error(&format!(
            "The reset was applied, but {label} could not confirm the new limits. Refresh to check."
        )));
    }
    Ok(json!({"outcome":outcome}))
}

pub(super) fn get(dir: &Path, id: &str, instance: &Value) -> Option<Value> {
    if instance["usageAccess"] != "allowed"
        || (instance["driver"].as_str().unwrap_or(id) == "codex"
            && crate::codex_managed::managed(instance))
    {
        return None;
    }
    READINGS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(&(dir.to_owned(), id.to_owned()))
        .filter(|entry| entry.signature == signature(instance))?
        .provider
        .clone()
}

pub(crate) fn exhausted_codex_window(dir: &Path, id: &str, instance: &Value) -> Option<Value> {
    let report = get(dir, id, instance)?;
    let limits = &report["usageLimits"];
    let now = now();
    let checked = timestamp(&limits["checkedAt"])?;
    if now.saturating_sub(checked) > 60_000 {
        return None;
    }
    let windows = limits["windows"].as_array()?;
    let has_plan_windows = windows
        .iter()
        .any(|window| matches!(window["id"].as_str(), Some("primary" | "secondary")));
    windows
        .iter()
        .filter(|window| {
            window["usedPercent"]
                .as_f64()
                .is_some_and(|used| used >= 100.0)
                && (window["id"] != "individual" || !has_plan_windows)
                && timestamp(&window["resetsAt"]).is_none_or(|reset| reset > now)
        })
        .max_by_key(|window| timestamp(&window["resetsAt"]).unwrap_or(i64::MAX))
        .cloned()
}

/// Returns `(max_used_percent, soonest_reset_ms)` for any cached provider instance.
pub(crate) fn instance_usage_percent(
    dir: &Path,
    id: &str,
    instance: &Value,
) -> Option<(f64, Option<i64>)> {
    let report = get(dir, id, instance)?;
    let limits = &report["usageLimits"];
    let now = now();
    let checked = timestamp(&limits["checkedAt"])?;
    if now.saturating_sub(checked) > 60_000 {
        return None;
    }
    let windows = limits["windows"].as_array()?;
    let mut max_used: Option<f64> = None;
    let mut reset_ms: Option<i64> = None;
    for window in windows {
        let Some(used) = window["usedPercent"].as_f64() else {
            continue;
        };
        let window_reset = timestamp(&window["resetsAt"]);
        if window_reset.is_some_and(|r| r <= now) {
            continue;
        }
        if max_used.is_none_or(|cur| used > cur) {
            max_used = Some(used);
            reset_ms = window_reset;
        }
    }
    max_used.map(|used| (used, reset_ms))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_claim_selects_only_currently_advertised_grants() {
        let credits = json!({"nextCreditId":"session","options":[
            {"creditId":"session"},{"creditId":"expired","expiresAt":"2000-01-01T00:00:00Z"}
        ]});
        assert_eq!(claude_grant(&credits, None), Some("session"));
        assert_eq!(claude_grant(&credits, Some("session")), Some("session"));
        assert_eq!(claude_grant(&credits, Some("expired")), None);
        assert_eq!(claude_grant(&credits, Some("unlisted")), None);
    }

    #[test]
    fn local_reset_requires_usage_consent_before_provider_work() {
        let dir = tempfile::tempdir().unwrap();
        for driver in ["claudeAgent", "codex"] {
            fs::write(
                dir.path().join("settings.json"),
                json!({"providerInstances":{"local":{"driver":driver,"usageAccess":"denied"}}})
                    .to_string(),
            )
            .unwrap();
            let failure = consume_reset_credit(dir.path(), &json!({"instanceId":"local"}), || true)
                .unwrap_err();
            assert_eq!(failure["_tag"], "ProviderSetupError");
            assert_eq!(
                failure["detail"],
                "Allow this provider's usage access before redeeming resets."
            );
        }
    }

    #[test]
    fn codex_limit_windows_use_plan_defaults_and_ignore_model_overrides() {
        let source = json!({
            "rateLimits":{"limitId":"model","primary":{"usedPercent":90}},
            "rateLimitsByLimitId":{"codex":{
                "limitId":"codex","planType":"free",
                "primary":{"usedPercent":102,"resetsAt":1},
                "secondary":{"usedPercent":25},
                "individualLimit":{"remainingPercent":70,"resetsAt":2},
            }},
        });
        let report = windows(&source);
        assert_eq!(
            report[0],
            json!({"id":"primary","kind":"monthly","label":"Monthly","usedPercent":100.0,"windowDurationMins":43200,"resetsAt":"1970-01-01T00:00:01.000Z"})
        );
        assert_eq!(report[1]["kind"], "weekly");
        assert_eq!(report[2]["usedPercent"], 30.0);
        assert!(windows(&json!({"rateLimits":source["rateLimits"]})).is_empty());
    }
}
