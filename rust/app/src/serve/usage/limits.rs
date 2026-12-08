use super::{Path, PathBuf, Value, enabled, fs, instances, iso, json, now, provider_root, timestamp};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    sync::{Condvar, LazyLock, Mutex},
    time::{Duration, Instant},
};

struct Reading {
    signature: [u8; 32],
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

fn windows(response: &Value) -> Vec<Value> {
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

pub(crate) fn refresh_codex_limits(
    dir: &Path,
    selected: Option<&str>,
    active: impl Fn() -> bool,
) {
    if !matches!(crate::policy_cli::installed_policy(), Ok(None)) {
        return;
    }
    let Some(settings) = fs::read_to_string(dir.join("settings.json"))
        .ok()
        .and_then(|text| crate::theme_cli::parse_settings(&text))
    else {
        return;
    };
    for (id, instance) in instances(&settings, "codex") {
        if !active() {
            break;
        }
        if selected.is_some_and(|selected| selected != id)
            || !enabled(&instance)
            || instance["usageAccess"] != "allowed"
            || instance["config"]["setupMode"] == "managed"
            || instance["environment"].as_array().is_some_and(|items| {
                items
                    .iter()
                    .any(|entry| !matches!(entry["name"].as_str(), Some("CODEX_HOME")))
            })
        {
            continue;
        }
        let Some(root) = provider_root(&instance, "codex") else {
            continue;
        };
        let Some(home) = root.parent() else {
            continue;
        };
        let executable = instance["config"]["binaryPath"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("codex");
        let executable = crate::policy_cli::expand(executable);
        let key = (dir.to_owned(), id);
        let signature = signature(&instance);
        let attempted = {
            let readings = READINGS.lock().unwrap_or_else(|error| error.into_inner());
            let (mut readings, _) = READING_READY
                .wait_timeout_while(readings, Duration::from_secs(8), |readings| {
                    readings.get(&key).is_some_and(|entry| {
                        entry.signature == signature && entry.refreshing
                    })
                })
                .unwrap_or_else(|error| error.into_inner());
            let previous = readings
                .get(&key)
                .filter(|entry| entry.signature == signature);
            if previous.is_some_and(|entry| entry.attempted.elapsed() < Duration::from_secs(30)) {
                continue;
            }
            let provider = previous.and_then(|entry| entry.provider.clone());
            let attempted = Instant::now();
            readings.insert(
                key.clone(),
                Reading {
                    signature,
                    attempted,
                    refreshing: true,
                    provider,
                },
            );
            attempted
        };
        let response = crate::provider_run::codex_limits(&executable, home);
        let mut readings = READINGS.lock().unwrap_or_else(|error| error.into_inner());
        READING_READY.notify_all();
        let Some(entry) = readings
            .get_mut(&key)
            .filter(|entry| entry.signature == signature && entry.attempted == attempted)
        else {
            continue;
        };
        entry.refreshing = false;
        match response {
            Ok(Some((account, response))) if active() => {
                let mut auth =
                    json!({"status":"authenticated","label":"ChatGPT","subscriptionSharing":true});
                if let Some(email) = account["email"].as_str().filter(|s| !s.trim().is_empty()) {
                    auth["email"] = email.trim().into();
                }
                if let Some(workspace) = response["accountId"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                {
                    auth["workspaceId"] = workspace.trim().into();
                }
                entry.provider = Some(
                    json!({"auth":auth,"usageLimits":{"checkedAt":iso(now()),"windows":windows(&response)}}),
                );
            }
            Ok(None) => entry.provider = None,
            _ => {}
        }
    }
}

pub(super) fn get(dir: &Path, id: &str, instance: &Value) -> Option<Value> {
    if instance["usageAccess"] != "allowed" {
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
            window["usedPercent"].as_f64().is_some_and(|used| used >= 100.0)
                && (window["id"] != "individual" || !has_plan_windows)
                && timestamp(&window["resetsAt"]).is_none_or(|reset| reset > now)
        })
        .max_by_key(|window| timestamp(&window["resetsAt"]).unwrap_or(i64::MAX))
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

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
