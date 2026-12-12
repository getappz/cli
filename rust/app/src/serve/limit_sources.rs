use super::rpc_config;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};
use url::Url;

mod hub;
mod settings;
pub(super) use settings::{SecretChanges, lock as lock_settings};
#[cfg(test)]
mod tests;

const REDACTED: &str = crate::provider_status::ANTIGRAVITY_SECRET_REDACTED;
const MAX_BODY: u64 = 1024 * 1024;
const CREDENTIAL_MISSING: &str = "No management key configured.";
const CREDENTIAL_UNRESOLVED: &str = "Could not read the management key from its secret provider.";

#[derive(Default)]
struct Reading {
    fingerprint: [u8; 32],
    checked: Option<Instant>,
    sources: Vec<Value>,
}

static CACHE: LazyLock<Mutex<BTreeMap<PathBuf, Reading>>> = LazyLock::new(Mutex::default);
static REFRESH: Mutex<()> = Mutex::new(());

fn nonempty(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn valid_url(text: &str) -> Option<Url> {
    let url = Url::parse(text).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none())
    .then_some(url)
}

fn source_entries(saved: &Value) -> impl Iterator<Item = (&String, &Value)> {
    saved["usageLimitSources"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, value)| {
            matches!(value["kind"].as_str(), Some("http" | "cliproxy"))
                && nonempty(&value["url"]).is_some()
        })
}

pub(super) fn client_settings(saved: &Value) -> Value {
    Value::Object(
        source_entries(saved)
            .map(|(id, source)| {
                let raw_url = nonempty(&source["url"]).unwrap();
                let has_userinfo = Url::parse(raw_url)
                    .is_ok_and(|url| !url.username().is_empty() || url.password().is_some())
                    || raw_url.split_once("://").is_some_and(|(_, rest)| {
                        rest.split(['/', '?', '#'])
                            .next()
                            .is_some_and(|authority| authority.contains('@'))
                    });
                let url = if has_userinfo { "invalid" } else { raw_url };
                let mut public = json!({"kind":source["kind"],"url":url,
            "enabled":source["enabled"].as_bool().unwrap_or(true),
            "managementKey":if source["managementKey"].is_object()
                || nonempty(&source["managementKey"]).is_some() { REDACTED } else { "" }});
                if let Some(label) = nonempty(&source["label"]) {
                    public["label"] = label.into();
                }
                (id.clone(), public)
            })
            .collect(),
    )
}

/// Older decoders reject the whole settings object if it includes an HTTP source.
pub(super) fn shape_settings(settings: &mut Value, http_sources: bool) {
    if !http_sources && let Some(sources) = settings["usageLimitSources"].as_object_mut() {
        sources.retain(|_, source| source["kind"] == "cliproxy");
    }
}

pub(super) type CommandCoverage = (bool, std::collections::BTreeSet<String>);

pub(super) fn command_coverage(sources: &[Value]) -> CommandCoverage {
    let mut covered = std::collections::BTreeSet::new();
    let mut unknown = false;
    for source in sources {
        let accounts = source["accounts"].as_array().into_iter().flatten();
        covered.extend(
            accounts
                .filter_map(|account| account["driver"].as_str())
                .map(str::to_owned),
        );
        unknown |= source["kind"] == "cliproxy" && source["error"].is_string();
    }
    (unknown, covered)
}

pub(super) fn with_commands(providers: &mut Value, (unknown, mut covered): CommandCoverage) {
    let Some(providers) = providers.as_array_mut() else {
        return;
    };
    covered.extend(
        providers
            .iter()
            .filter(|provider| {
                provider["enabled"] == true
                    && provider["installed"] == true
                    && provider["availability"] != "unavailable"
                    && provider["usageLimits"].is_object()
            })
            .filter_map(|provider| provider["driver"].as_str())
            .map(str::to_owned),
    );
    let extend = |provider: &mut Value| {
        let mut commands = provider["slashCommands"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        commands.retain(|command| command["name"] != "usage-limits");
        commands
            .push(json!({"name":"usage-limits","description":"Show this provider's usage limits"}));
        provider["slashCommands"] = commands.into();
    };
    for provider in providers {
        if unknown
            || provider["driver"]
                .as_str()
                .is_some_and(|driver| covered.contains(driver))
        {
            extend(provider);
            for workspace in provider
                .get_mut("workspaceSnapshots")
                .and_then(Value::as_array_mut)
                .into_iter()
                .flatten()
            {
                extend(workspace);
            }
        }
    }
}

fn quota_accounts(raw: &Value) -> Option<Value> {
    if raw["version"].as_f64()? != 1.0 {
        return None;
    }
    let mut accounts = Vec::new();
    for account in raw["accounts"].as_array()? {
        let mut output =
            json!({"id":nonempty(&account["id"])?,"label":nonempty(&account["label"])?});
        if let Some(instance) = account.get("providerInstanceId") {
            let id = nonempty(instance)?;
            if id.len() > 64
                || !id.as_bytes()[0].is_ascii_alphabetic()
                || !id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
            {
                return None;
            }
            output["providerInstanceId"] = id.into();
        }
        let mut windows = Vec::new();
        for window in account["windows"].as_array()? {
            let kind = window["kind"].as_str()?;
            let used = window["usedPercent"].as_f64()?;
            if !matches!(kind, "session" | "weekly" | "monthly" | "other")
                || !(0.0..=100.0).contains(&used)
            {
                return None;
            }
            let mut output = json!({"id":nonempty(&window["id"])?,"kind":kind,
                "label":nonempty(&window["label"])?,"usedPercent":window["usedPercent"]});
            if let Some(reset) = window.get("resetsAt") {
                output["resetsAt"] = reset.as_str()?.into();
            }
            windows.push(output);
        }
        output["windows"] = windows.into();
        accounts.push(output);
    }
    Some(Value::Array(accounts))
}

fn agent(timeout: u64) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(Duration::from_secs(timeout))
        .build()
}

fn read_json(response: ureq::Response) -> Option<Value> {
    if !(200..300).contains(&response.status()) {
        return None;
    }
    let mut body = Vec::new();
    response
        .into_reader()
        .take(MAX_BODY + 1)
        .read_to_end(&mut body)
        .ok()?;
    if body.len() as u64 > MAX_BODY {
        return None;
    }
    serde_json::from_slice(&body).ok()
}

fn credentials<'a>(dir: &Path, id: &str, source: &'a Value) -> Result<Cow<'a, str>, &'static str> {
    let value = match source.get("managementKey") {
        None => Cow::Borrowed(""),
        Some(Value::String(value)) if value == REDACTED => {
            let path = settings::secret_path(dir, id);
            let secret = fs::read_to_string(path).map_err(|_| CREDENTIAL_UNRESOLVED)?;
            Cow::Owned(secret.trim().to_owned())
        }
        Some(Value::String(value)) => Cow::Borrowed(value.trim()),
        Some(_) => return Err(CREDENTIAL_UNRESOLVED),
    };
    if value
        .bytes()
        .any(|byte| byte.is_ascii_control() || !byte.is_ascii())
    {
        return Err(CREDENTIAL_UNRESOLVED);
    }
    Ok(value)
}

fn read_source(dir: &Path, id: &str, source: &Value) -> Value {
    let http = source["kind"] == "http";
    let url = nonempty(&source["url"]).and_then(valid_url);
    let label = nonempty(&source["label"])
        .map(str::to_owned)
        .or_else(|| {
            url.as_ref()
                .map(|url| url[url::Position::BeforeHost..url::Position::AfterPort].to_owned())
        })
        .unwrap_or_else(|| {
            if id.trim().is_empty() {
                "Usage limit source".to_owned()
            } else {
                id.trim().to_owned()
            }
        });
    let mut snapshot = json!({"id":id,"kind":source["kind"],"label":label,
        "checkedAt":rpc_config::server_time(),"accounts":[]});
    if !http && let Some(url) = &url {
        snapshot["origin"] = url.origin().ascii_serialization().into();
        snapshot["endpoint"] = format!(
            "{}{}",
            url.origin().ascii_serialization(),
            hub::base_path(url)
        )
        .into();
    }
    let result: Result<(), String> = (|| {
        if http {
            let url = url.ok_or("Invalid HTTP quota source URL.")?;
            let key = credentials(dir, id, source)
                .map_err(|_| "Could not resolve the quota source token.")?;
            let mut request = agent(10)
                .get(url.as_str())
                .set("Accept", "application/json");
            if !key.is_empty() {
                request = request.set("Authorization", &format!("Bearer {key}"));
            }
            snapshot["quotaAccounts"] = request
                .call()
                .ok()
                .and_then(read_json)
                .and_then(|value| quota_accounts(&value))
                .ok_or("Could not read the HTTP quota source.")?;
        } else {
            let key = credentials(dir, id, source)?;
            if key.is_empty() {
                return Err(CREDENTIAL_MISSING.into());
            }
            hub::read(&mut snapshot, url.ok_or("The hub URL is not valid.")?, &key)?;
        }
        Ok(())
    })();
    if let Err(error) = result {
        snapshot["error"] = error.into();
    }
    snapshot
}

fn settings(dir: &Path) -> Value {
    let mut settings = fs::read_to_string(dir.join("settings.json"))
        .ok()
        .and_then(|text| crate::theme_cli::parse_settings(&text))
        .unwrap_or_else(|| json!({}));
    if crate::project_scripts::apply_policy(&mut settings).is_err() {
        return json!({});
    }
    settings
}

fn fingerprint(settings: &Value) -> [u8; 32] {
    Sha256::digest(settings["usageLimitSources"].to_string().as_bytes()).into()
}

fn keep_last_good(previous: &[Value], next: &mut [Value]) {
    for source in next {
        let Some(before) = previous.iter().find(|before| {
            before["id"] == source["id"] && before["endpoint"] == source["endpoint"]
        }) else {
            continue;
        };
        for account in source["accounts"].as_array_mut().into_iter().flatten() {
            if account["usageLimits"]["unavailable"]["reason"] != "probeFailed"
                || (account["email"].is_null() && account["workspaceId"].is_null())
            {
                continue;
            }
            if let Some(last) = before["accounts"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|last| {
                    ["id", "driver", "email", "workspaceId"]
                        .into_iter()
                        .all(|key| last[key] == account[key])
                        && last["usageLimits"]["unavailable"].is_null()
                        && last["usageLimits"]["credentialFingerprint"].is_null()
                })
            {
                let models = account.as_object_mut().unwrap().remove("models");
                *account = last.clone();
                account.as_object_mut().unwrap().remove("models");
                if let Some(models) = models {
                    account["models"] = models;
                }
            }
        }
    }
}

pub(super) fn consume(
    dir: &Path,
    input: &Value,
    active: impl Fn() -> bool,
) -> Result<Value, Value> {
    let error = |detail: String| json!({"_tag":"UsageLimitSourceError","detail":detail});
    let run = || -> Result<Value, String> {
        let id = input["sourceId"]
            .as_str()
            .ok_or("The usage limit source is missing or disabled.")?;
        let account =
            nonempty(&input["accountId"]).ok_or("The Codex hub account is missing or disabled.")?;
        let credit = nonempty(&input["creditId"]).ok_or("The reset credit is missing.")?;
        let _refresh = REFRESH.lock().unwrap_or_else(|error| error.into_inner());
        if !active() {
            return Err("The request is no longer authorized.".into());
        }
        let saved = settings(dir);
        let source = &saved["usageLimitSources"][id];
        if source["kind"] != "cliproxy" || source["enabled"] == false {
            return Err("The usage limit source is missing or disabled.".into());
        }
        let key = credentials(dir, id, source)?;
        if key.is_empty() {
            return Err(CREDENTIAL_MISSING.into());
        }
        let url = nonempty(&source["url"])
            .and_then(valid_url)
            .ok_or("The hub URL is not valid.")?;
        let reply = hub::consume(url, &key, account, credit, &active)?;
        let snapshot = read_source(dir, id, source);
        if fingerprint(&settings(dir)) == fingerprint(&saved) {
            let mut cache = CACHE.lock().unwrap_or_else(|error| error.into_inner());
            if let Some(entry) = cache.get_mut(dir)
                && let Some(previous) = entry
                    .sources
                    .iter_mut()
                    .find(|previous| previous["id"] == id)
            {
                *previous = snapshot;
            }
        }
        Ok(reply)
    };
    run().map_err(error)
}

pub(super) fn current(dir: &Path) -> Vec<Value> {
    CACHE
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(dir)
        .map(|reading| reading.sources.clone())
        .unwrap_or_default()
}

pub(super) fn refresh(dir: &Path, explicit: bool, active: impl Fn() -> bool) {
    refresh_with_policy(dir, explicit, active, |_, _| true);
}

fn refresh_with_policy(
    dir: &Path,
    explicit: bool,
    active: impl Fn() -> bool,
    poll: impl Fn(bool, bool) -> bool,
) {
    let _refresh = REFRESH.lock().unwrap_or_else(|error| error.into_inner());
    if !active() {
        return;
    }
    let settings = settings(dir);
    let digest = fingerprint(&settings);
    let background = &settings["backgroundActivity"];
    let profile = match background["profile"].as_str() {
        Some("custom") => background["baseProfile"].as_str(),
        profile => profile,
    }
    .or_else(|| settings["backgroundActivityProfile"].as_str());
    let interval = background["overrides"]["providerHealthRefreshInterval"]
        .as_u64()
        .or_else(|| settings["providerHealthRefreshInterval"].as_u64())
        .unwrap_or(match profile {
            Some("performance") => 60_000,
            Some("battery-saver") => 900_000,
            _ => 300_000,
        });
    let performance = profile == Some("performance");
    let pause_low_power = background["overrides"]["pauseWhenClientLowPower"]
        .as_bool()
        .unwrap_or(!performance);
    let cache = CACHE.lock().unwrap_or_else(|error| error.into_inner());
    if !explicit
        && cache.get(dir).is_some_and(|entry| {
            entry.fingerprint == digest
                && (interval == 0
                    || !poll(performance, pause_low_power)
                    || entry
                        .checked
                        .is_some_and(|checked| checked.elapsed() < Duration::from_millis(interval)))
        })
    {
        return;
    }
    drop(cache);
    let mut sources = source_entries(&settings)
        .filter(|(_, source)| source["enabled"].as_bool().unwrap_or(true))
        .take_while(|_| active())
        .map(|(id, source)| read_source(dir, id, source))
        .collect::<Vec<_>>();
    if !active() || fingerprint(&self::settings(dir)) != digest {
        return;
    }
    let mut cache = CACHE.lock().unwrap_or_else(|error| error.into_inner());
    let entry = cache.entry(dir.to_owned()).or_default();
    if entry.fingerprint == digest {
        keep_last_good(&entry.sources, &mut sources);
    }
    *entry = Reading {
        fingerprint: digest,
        checked: Some(Instant::now()),
        sources,
    };
}

pub(super) async fn poll(dir: &Path, authority: Option<&std::sync::Arc<super::auth::Authority>>) {
    let mut interval = tokio::time::interval(Duration::from_secs(2));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        let dir = dir.to_owned();
        let authority = authority.cloned();
        let _ = tokio::task::spawn_blocking(move || {
            refresh_with_policy(
                &dir,
                false,
                || true,
                |performance, pause| {
                    authority
                        .as_ref()
                        .is_some_and(|a| a.activity.poll_providers(performance, pause))
                },
            )
        })
        .await;
    }
}
