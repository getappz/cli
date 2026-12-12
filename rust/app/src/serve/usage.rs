use std::{
    collections::{BTreeMap, HashSet},
    env, fs,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use chrono::{DateTime, NaiveDate, SecondsFormat};
use chrono_tz::Tz;
use serde_json::{Value, json};

mod antigravity;
mod cache;
mod consent;
mod cursor;
pub(crate) use cursor::{
    credential_slot as cursor_credential_slot, stored_key as stored_cursor_key,
};
mod dedupe;
mod grok;
mod limits;
mod muse;
mod opencode;
mod opencode_limits;
mod pricing;
mod reset_credits;
mod source_id;
mod transcripts;

pub(super) use consent::{client_providers, is_consent_request, save_consent};
pub(super) use limits::{
    claude_usage, consume_reset_credit, refresh_limits, windows as codex_windows,
};
pub(crate) use limits::{exhausted_codex_window, instance_usage_percent, refresh_codex_limits};

const PROVIDERS: [(&str, &str); 7] = [
    ("claudeAgent", "claude"),
    ("codex", "codex"),
    ("pi", "pi"),
    ("opencode", "opencode"),
    ("muse", "muse"),
    ("antigravity", "antigravity"),
    ("cursor", "cursor"),
];

const DAY_MS: i64 = 86_400_000;
const HOUR_MS: i64 = 3_600_000;
static SCAN: Mutex<()> = Mutex::new(());

fn now() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(i64::MAX)
}

fn iso(ms: i64) -> Option<String> {
    Some(DateTime::from_timestamp_millis(ms)?.to_rfc3339_opts(SecondsFormat::Millis, true))
}

fn timestamp(value: &Value) -> Option<i64> {
    let text = value.as_str()?;
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|time| time.timestamp_millis())
}

fn invalid(detail: impl Into<String>) -> Value {
    json!({"_tag":"UsageReadError","reason":"invalidWindow","detail":detail.into()})
}

struct Window<'a> {
    since: &'a str,
    until: &'a str,
    time_zone: &'a str,
    zone: Tz,
    hours: Option<(i64, i64)>,
    scan_since: i64,
}

impl<'a> Window<'a> {
    fn read(input: &'a Value) -> Result<Self, Value> {
        let date = |key: &str| {
            input[key]
                .as_str()
                .filter(|s| s.len() == 10 && s.as_bytes()[4] == b'-' && s.as_bytes()[7] == b'-')
                .ok_or_else(|| invalid(format!("{key} must be a date in YYYY-MM-DD format")))
        };
        let since = date("sinceDay")?;
        let until = date("untilDay")?;
        if since > until {
            return Err(invalid(format!(
                "sinceDay '{since}' is after untilDay '{until}'"
            )));
        }
        let hours = if input["resolution"] == "hour" {
            let start = timestamp(&input["sinceTime"]);
            let end = timestamp(&input["untilTime"]);
            let (Some(start), Some(end)) = (start, end) else {
                return Err(invalid(
                    "Hourly usage requires valid sinceTime and untilTime instants",
                ));
            };
            if !(1..=DAY_MS).contains(&(end - start)) {
                return Err(invalid(
                    "Hourly usage window must be greater than zero and at most 24 hours",
                ));
            }
            Some((start, end))
        } else {
            None
        };
        let Some(start) = NaiveDate::parse_from_str(since, "%Y-%m-%d")
            .ok()
            .and_then(|date| date.and_hms_opt(0, 0, 0))
        else {
            return Err(invalid(format!("sinceDay '{since}' is not a valid date")));
        };
        let time_zone = input["timeZone"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| invalid("timeZone must be a non-empty string"))?;
        Ok(Self {
            since,
            until,
            time_zone,
            zone: time_zone.parse().unwrap_or(chrono_tz::UTC),
            hours,
            scan_since: hours
                .map_or_else(|| start.and_utc().timestamp_millis(), |(start, _)| start)
                - 36 * HOUR_MS,
        })
    }

    fn bucket(&self, ms: i64) -> Option<(String, String)> {
        let time = DateTime::from_timestamp_millis(ms)?;
        let date = time
            .with_timezone(&self.zone)
            .format("%Y-%m-%d")
            .to_string();
        let hour = if let Some((start, end)) = self.hours {
            if !(start..end).contains(&ms) {
                return None;
            }
            iso(start + ((ms - start) / HOUR_MS) * HOUR_MS)?
        } else {
            if !(self.since..=self.until).contains(&date.as_str()) {
                return None;
            }
            String::new()
        };
        Some((date, hour))
    }
}

pub(super) fn host_path() -> PathBuf {
    env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .unwrap_or_default()
}

pub(super) fn expand_home(path: &str) -> PathBuf {
    if let Some(relative) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        host_path().join(relative)
    } else if path == "~" {
        host_path()
    } else {
        PathBuf::from(path)
    }
}

pub(super) fn canonical_root(path: PathBuf) -> PathBuf {
    muse::canonical_root(std::path::absolute(&path).unwrap_or(path))
}

pub(super) fn instance_environment(instance: &Value, key: &str) -> Option<String> {
    let entry = instance["environment"]
        .as_array()
        .into_iter()
        .flatten()
        .rev()
        .find(|entry| {
            entry["name"].as_str().is_some_and(|name| {
                name == key || (cfg!(windows) && name.eq_ignore_ascii_case(key))
            })
        });
    match entry {
        Some(entry) => entry["value"].as_str().map(str::to_owned),
        None => env::var(key).ok(),
    }
}

pub(super) fn enabled(instance: &Value) -> bool {
    instance["enabled"] != false
        && instance["config"]["enabled"] != false
        && (!matches!(
            instance["driver"].as_str(),
            Some("pi" | "muse" | "antigravity")
        ) || instance["enabled"] == true
            || instance["config"]["enabled"] == true)
}

fn instances(settings: &Value, driver: &str) -> Vec<(String, Value)> {
    let configured = settings["providerInstances"].as_object();
    let mut entries: Vec<_> = configured
        .into_iter()
        .flatten()
        .filter(|(_, instance)| instance["driver"] == driver)
        .map(|(id, instance)| (id.clone(), instance.clone()))
        .collect();
    if configured.is_none_or(|items| !items.contains_key(driver)) {
        entries.push((driver.into(), json!({"driver":driver})));
    }
    entries
}

fn pi_launch_root(instance: &Value) -> Option<PathBuf> {
    let input = instance["config"]["launchArgs"].as_str()?.trim_start();
    let mut chars = input.chars().peekable();
    let mut args = Vec::new();
    let mut arg = String::new();
    let mut quote = None;
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(mark), c) if mark == c => quote = None,
            (None, '\'' | '"') => quote = Some(c),
            (None, c) if c.is_ascii_whitespace() => {
                if !arg.is_empty() {
                    args.push(std::mem::take(&mut arg));
                }
            }
            (None | Some('"'), '\\') => {
                let escaped = chars.next_if(|next| match quote {
                    None => next.is_whitespace() || matches!(next, '\'' | '"'),
                    _ => matches!(next, '"' | '\\' | '$' | '`'),
                });
                arg.push(escaped.unwrap_or(c));
            }
            _ => arg.push(c),
        }
    }
    if !arg.is_empty() {
        args.push(arg);
    }
    let mut args = args.iter();
    let mut root = None;
    while let Some(arg) = args.next() {
        if arg == "--" || arg == "--no-session" {
            return None;
        }
        if let Some(path) = arg.strip_prefix("--session-dir=") {
            root = Some(path);
        } else if arg == "--session-dir" {
            root = Some(args.next()?.as_str());
        } else if matches!(
            arg.as_str(),
            "--api-key"
                | "--append-system-prompt"
                | "--exclude-tools"
                | "-xt"
                | "--extension"
                | "-e"
                | "--model"
                | "--models"
                | "--name"
                | "-n"
                | "--prompt-template"
                | "--provider"
                | "--skill"
                | "--system-prompt"
                | "--theme"
                | "--thinking"
                | "--tools"
                | "-t"
                | "--tui-mode"
                | "--use-theme"
        ) {
            args.next()?;
        }
    }
    let path = root?;
    let home_key = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    let path = if let Some(relative) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\"))
    {
        instance_environment(instance, home_key)
            .map(PathBuf::from)
            .unwrap_or_else(host_path)
            .join(relative)
    } else {
        PathBuf::from(path)
    };
    path.is_absolute()
        .then(|| std::path::absolute(path).ok())
        .flatten()
}

fn provider_root(instance: &Value, provider: &str) -> Option<PathBuf> {
    let (default, key, subdir) = match provider {
        "claude" => (".claude", "CLAUDE_CONFIG_DIR", "projects"),
        "codex" => (".codex", "CODEX_HOME", "sessions"),
        "pi" => (".pi/agent", "PI_CODING_AGENT_DIR", "sessions"),
        _ => return None,
    };
    let home_key = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    let home = if provider == "pi" {
        instance_environment(instance, home_key)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(host_path)
    } else {
        host_path()
    };
    let expand = |path: &str| {
        if let Some(relative) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
            home.join(relative)
        } else if path == "~" {
            home.clone()
        } else {
            PathBuf::from(path)
        }
    };
    if provider == "pi" {
        if let Some(dir) =
            instance_environment(instance, "PI_CODING_AGENT_SESSION_DIR").filter(|s| !s.is_empty())
        {
            return std::path::absolute(expand(&dir)).ok();
        }
    }
    let configured = instance["config"]["homePath"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let inherited = || {
        if provider == "codex" && instance["config"]["setupMode"] == "managed" {
            return None;
        }
        instance_environment(instance, key).filter(|s| !s.trim().is_empty())
    };
    let path = if let Some(path) = configured {
        expand(path)
    } else if let Some(path) = inherited() {
        if provider == "pi" {
            expand(&path)
        } else {
            PathBuf::from(path.trim())
        }
    } else {
        if !home.is_absolute() {
            return None;
        }
        home.join(default)
    };
    std::path::absolute(path.join(subdir)).ok()
}

fn host_id(dir: &Path) -> String {
    if let Some(explicit) = env::var("T3CODE_HOST_ID")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
    {
        return explicit;
    }
    let hostname = env::var(if cfg!(windows) {
        "COMPUTERNAME"
    } else {
        "HOSTNAME"
    })
    .ok()
    .filter(|s| !s.is_empty())
    .or_else(|| {
        fs::read_to_string("/etc/hostname")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    })
    .unwrap_or_else(|| dir.display().to_string());
    let Some(base) = dir.parent() else {
        return hostname;
    };
    let identity = base.join("usage-host-id");
    if !identity.exists() {
        use std::io::Write as _;
        if let Ok(mut temp) = tempfile::NamedTempFile::new_in(base)
            && writeln!(temp, "{hostname}").is_ok()
            && temp.flush().is_ok()
        {
            let _ = temp.persist_noclobber(&identity);
        }
    }
    fs::read_to_string(identity)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or(hostname)
}

fn model_filter(filter: &Value) -> Value {
    let mut canonical = json!({});
    for key in ["include", "exclude"] {
        if let Some(selectors) = filter[key]
            .as_array()
            .filter(|list| key == "include" || !list.is_empty())
        {
            let selectors: BTreeMap<_, _> = selectors
                .iter()
                .filter_map(|selector| {
                    let model = selector["model"].as_str()?.trim();
                    let provider = selector["provider"].as_str().map(str::trim);
                    let mut value = json!({"model":model});
                    if let Some(provider) = provider {
                        value["provider"] = provider.into();
                    }
                    Some((json!([provider, model]).to_string(), value))
                })
                .collect();
            canonical[key] = json!(selectors.into_values().collect::<Vec<_>>());
        }
    }
    canonical
}

fn kept(filter: &Value, provider: &str, model: &str) -> bool {
    let matches = |selector: &Value| {
        selector["model"] == model && selector["provider"].as_str().is_none_or(|p| p == provider)
    };
    filter["include"]
        .as_array()
        .is_none_or(|list| list.iter().any(matches))
        && !filter["exclude"]
            .as_array()
            .is_some_and(|list| list.iter().any(matches))
}

fn alias<'a>(aliases: &'a Value, model: &'a str) -> &'a str {
    let mut seen = HashSet::new();
    let mut name = model;
    while let Some(target) = aliases[name].as_str() {
        if !seen.insert(name) {
            return model;
        }
        name = target;
    }
    name
}

#[derive(Default)]
struct Bucket {
    order: usize,
    totals: [u64; 5],
    categories: Option<[f64; 4]>,
    sessions: HashSet<String>,
    cost: f64,
    savings: f64,
    fast: f64,
    ultrafast: f64,
    speed_premium: f64,
    records: u64,
    unpriced: u64,
    unpriced_tokens: u64,
    reported: u64,
}

impl Bucket {
    fn add(&mut self, record: transcripts::Record, rates: Option<(pricing::Rate, pricing::Rate)>) {
        self.records += 1;
        if !record.session.is_empty() {
            self.sessions.insert(record.session);
        }
        for (total, count) in self.totals.iter_mut().zip(record.tokens) {
            *total = total.saturating_add(count);
        }
        let [input, read, write, output, _] = record.tokens.map(|n| n as f64);
        let mut cost = record.cost.unwrap_or_default();
        if let Some((rate, standard)) = rates {
            let one_hour = (record.one_hour as f64).min(write);
            let categories = |rate: pricing::Rate| {
                [
                    input * rate.input,
                    read * rate.read,
                    (write - one_hour) * rate.write + one_hour * rate.write_one_hour,
                    output * rate.output,
                ]
            };
            let list = categories(rate);
            let list_total: f64 = list.iter().sum();
            cost = record.cost.unwrap_or(list_total);
            if record.cost.is_none() || list_total > 0.0 {
                let scale = record.cost.map_or(1.0, |cost| cost / list_total);
                if record.fast || record.ultrafast {
                    self.speed_premium +=
                        (list_total - categories(standard).iter().sum::<f64>()) * scale;
                }
                let totals = self.categories.get_or_insert([0.0; 4]);
                for (total, part) in totals.iter_mut().zip(list) {
                    *total += part * scale;
                }
            }
            self.savings += read * (rate.input - rate.read);
        } else if record.cost.is_none() {
            self.unpriced += 1;
            self.unpriced_tokens = record.tokens[..4]
                .iter()
                .fold(self.unpriced_tokens, |sum, n| sum.saturating_add(*n));
        }
        self.cost += cost;
        self.reported += u64::from(record.cost.is_some());
        if record.fast {
            self.fast += cost;
        }
        if record.ultrafast {
            self.ultrafast += cost;
        }
    }

    fn value(self, day: &str, hour: &str, provider: &str, model: &str, path: &Path) -> Value {
        let [input, read, write, output, reasoning] = self.totals;
        let cost_source = if self.unpriced == self.records {
            "unpriced"
        } else if self.reported == self.records {
            "providerReported"
        } else {
            "modelPriced"
        };
        let mut value = json!({
            "day":day, "provider":provider, "model":model, "sourcePath":path,
            "totals":{"uncachedInputTokens":input,"cachedInputTokens":read,"cacheCreationTokens":write,"outputTokens":output,"reasoningTokens":reasoning},
            "costUsd":self.cost,"cacheSavingsUsd":self.savings,"costSource":cost_source,
            "records":self.records,"unpricedRecords":self.unpriced,"unpricedTokens":self.unpriced_tokens,
            "sessions":self.sessions.len(),
        });
        if !hour.is_empty() {
            value["hourStart"] = hour.into();
        }
        let rounded = |n: f64| (n * 1e6 + 0.5).floor() / 1e6;
        if let Some([input, read, write, output]) = self.categories.map(|cost| cost.map(rounded)) {
            value["categoryCostUsd"] =
                json!({"input":input,"cacheRead":read,"cacheWrite":write,"output":output});
        }
        if rounded(self.fast) != 0.0 {
            value["fastCostUsd"] = rounded(self.fast).into();
        }
        if rounded(self.ultrafast) != 0.0 {
            value["ultrafastCostUsd"] = rounded(self.ultrafast).into();
        }
        if rounded(self.speed_premium) != 0.0 {
            value["speedPremiumUsd"] = rounded(self.speed_premium).into();
        }
        value
    }
}

pub(super) fn refresh_rates(dir: &Path) -> Value {
    pricing::read(dir, Duration::from_secs(60)).value()
}

pub(super) fn summary(dir: &Path, input: &Value) -> Result<Value, Value> {
    let window = Window::read(input)?;
    let _scan = SCAN.lock().unwrap_or_else(|error| error.into_inner());
    let settings = match fs::read_to_string(dir.join("settings.json")) {
        Ok(text) => crate::theme_cli::parse_settings(&text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(json!({})),
        Err(_) => None,
    }.ok_or_else(|| json!({"_tag":"UsageReadError","reason":"scanFailed","detail":"Server settings could not be read."}))?;
    Ok(summarize(
        dir,
        input,
        &settings,
        &window,
        input["provisional"] == true && input["awaitRefresh"] != true,
    ))
}

fn summarize(
    dir: &Path,
    input: &Value,
    settings: &Value,
    window: &Window<'_>,
    provisional: bool,
) -> Value {
    let started = Instant::now();
    let filter = model_filter(&input["modelFilter"]);
    let mut sources = Vec::new();
    let mut supplemental_sources = Vec::new();
    let mut requests = Vec::new();
    let mut buckets = BTreeMap::new();
    let mut seen = HashSet::new();
    let mut volumes = BTreeMap::new();
    let mut pending = Vec::new();
    let host_id = host_id(dir);
    let physical_ids = source_id::SourceIds::read();
    let retention = settings["usageHistoryRetentionDays"].as_i64().unwrap_or(92);
    let retained_since = if settings["usageHistoryRetentionDays"] == "unlimited" {
        0
    } else {
        now()
            .saturating_sub(retention.max(0).saturating_mul(DAY_MS))
            .max(0)
    };
    let mut planned = Vec::new();
    for (driver, provider) in PROVIDERS.into_iter().chain([("grok", "grok")]) {
        let mut discovered = Vec::new();
        let mut allowed = Vec::new();
        let supplemental = matches!(provider, "opencode" | "antigravity" | "cursor");
        for (id, instance) in instances(settings, driver) {
            if !enabled(&instance) {
                continue;
            }
            let access = instance["usageAccess"].as_str();
            if access != Some("allowed") && !instance["usageAccess"].is_null() {
                continue;
            }
            if provider == "grok"
                && (access != Some("allowed")
                    || (instance["enabled"] != true && instance["config"]["enabled"] != true))
            {
                continue;
            }
            if supplemental {
                if access.is_none() {
                    requests.push(
                        json!({"instanceId":id,"driver":driver,"provider":provider,"paths":[]}),
                    );
                } else {
                    allowed.push((id, instance));
                }
                continue;
            }
            let mut roots = Vec::new();
            if provider == "pi" {
                roots.extend(pi_launch_root(&instance));
            }
            if provider == "grok" {
                let home = instance_environment(&instance, "GROK_HOME")
                    .filter(|path| !path.trim().is_empty())
                    .map_or_else(
                        || host_path().join(".grok"),
                        |path| expand_home(path.trim()),
                    );
                roots.push(canonical_root(home.join("sessions")));
            } else if provider == "muse" {
                let await_refresh = access == Some("allowed") && input["awaitRefresh"] == true;
                match muse::resolve(&instance, await_refresh) {
                    muse::Home::Found(path) => roots.push(path),
                    muse::Home::Pending(path)
                        if access == Some("allowed") && seen.insert((provider, path.clone())) =>
                    {
                        pending.push(json!({
                            "fingerprint":{"hostId":host_id,"provider":provider,"resolvedHomePath":path,"volumeId":""},
                            "status":"ok","scannedFiles":0,"skippedFiles":0,"malformedRecords":0,
                            "distinctSessions":0,"message":null,"refreshing":true,
                        }));
                    }
                    _ => {}
                }
            } else {
                roots.extend(provider_root(&instance, provider));
            }
            if access.is_none() {
                requests.push(
                    json!({"instanceId":id,"driver":driver,"provider":provider,"paths":roots}),
                );
                continue;
            }
            for root in roots {
                let (root, volume) = cache::source(dir, provider, root, retained_since);
                if seen.insert((provider, root.clone())) {
                    volumes.insert((provider, root.clone()), volume);
                    discovered.push(root);
                }
            }
        }
        planned.push((provider, supplemental, discovered, allowed));
    }
    let mut roots = HashSet::new();
    let from_memory = provisional
        && planned.iter().all(|(provider, _, paths, _)| {
            paths.iter().all(|path| {
                roots.insert(path) && cache::covers(dir, provider, path, window.scan_since)
            })
        })
        && !roots.is_empty();
    let mut rates = if from_memory {
        pricing::saved(dir)
    } else {
        pricing::read(dir, Duration::from_secs(86_400))
    };
    let await_refresh = input["awaitRefresh"] == true;
    let scanned: Vec<_> = std::thread::scope(|scope| {
        let handles: Vec<_> = planned
            .into_iter()
            .map(|(provider, supplemental, discovered, allowed)| {
                let settings_ref = &settings;
                scope.spawn(move || {
                    let scans: Vec<_> = match provider {
                        "cursor" => cursor::scan(
                            dir,
                            &allowed,
                            window.scan_since,
                            retained_since,
                            await_refresh,
                        ),
                        "antigravity" => antigravity::scan(
                            dir,
                            &allowed,
                            settings_ref,
                            window.scan_since,
                            window,
                        ),
                        "opencode" => {
                            let mut opencode_seen = HashSet::new();
                            allowed
                                .iter()
                                .flat_map(|(_, instance)| opencode::roots(instance))
                                .filter(|root| opencode_seen.insert(root.clone()))
                                .map(|root| {
                                    let scan =
                                        opencode::scan_root(&root, window.scan_since, window);
                                    (root, scan)
                                })
                                .collect()
                        }
                        _ => discovered
                            .into_iter()
                            .map(|root| {
                                let oldest = window.scan_since.max(retained_since);
                                let scan = if from_memory {
                                    transcripts::cached_scan(dir, provider, &root, oldest, window)
                                } else {
                                    transcripts::scan(
                                        dir,
                                        provider,
                                        &root,
                                        window.scan_since,
                                        oldest,
                                        window,
                                    )
                                };
                                (root, scan)
                            })
                            .collect(),
                    };
                    (provider, supplemental, scans)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("usage provider scan panicked"))
            .collect()
    });
    if !from_memory
        && scanned
            .iter()
            .flat_map(|(_, _, scans)| scans)
            .flat_map(|(_, scan)| &scan.records)
            .any(|record| {
                let model = alias(&settings["usageModelAliases"], &record.model);
                let price_model = if model == record.model {
                    record.rate_model.as_deref().unwrap_or(model)
                } else {
                    model
                };
                pricing::Rate::override_for(&settings["usagePriceOverrides"][model]).is_none()
                    && rates.is_unlisted(price_model)
            })
    {
        rates = pricing::read(dir, Duration::from_secs(60));
    }
    for (provider, supplemental, mut scans) in scanned {
        if matches!(provider, "muse" | "grok" | "opencode") {
            transcripts::merge_copies(&mut scans, provider, |record| {
                kept(&filter, provider, &record.model)
            });
        } else if matches!(provider, "claude" | "codex" | "pi") {
            dedupe::merge_copies(provider, &mut scans, |record| {
                kept(&filter, provider, &record.model)
            });
        }
        for (root, scan) in scans {
            let mut sessions = HashSet::new();
            let mut counted = false;
            for record in scan.records {
                if !kept(&filter, provider, &record.model) {
                    continue;
                }
                let Some((day, hour)) = window.bucket(record.timestamp) else {
                    continue;
                };
                counted = true;
                if !record.session.is_empty() {
                    sessions.insert(record.session.clone());
                }
                let model = alias(&settings["usageModelAliases"], &record.model).to_owned();
                let mut record = record;
                let override_rate =
                    pricing::Rate::override_for(&settings["usagePriceOverrides"][&model]);
                if override_rate.is_some() {
                    record.cost = None;
                }
                let rate = override_rate.map(|rate| (rate, rate)).or_else(|| {
                    let rate_model = record
                        .rate_model
                        .as_deref()
                        .filter(|_| model == record.model);
                    let pi_model = || model.split_once('/').map(|(_, bare)| bare);
                    let rate_model = rate_model.or_else(|| {
                        (provider == "pi" && model == record.model)
                            .then(pi_model)
                            .flatten()
                    });
                    let rate = rate_model
                        .and_then(|name| rates.rate(name))
                        .or_else(|| rates.rate(&model))
                        .or_else(|| match provider {
                            "pi" => pi_model().and_then(|name| rates.rate(name)),
                            "antigravity" if model != record.model => {
                                rates.rate(antigravity::rate_model(&model))
                            }
                            "cursor" if model != record.model => {
                                rates.rate(&cursor::rate_model(&model))
                            }
                            _ => None,
                        })?;
                    let prompt = record.tokens[..3].iter().map(|n| *n as f64).sum::<f64>()
                        / record.model_calls.max(1) as f64;
                    Some(rate.rates_at(prompt, record.fast, record.ultrafast))
                });
                let order = buckets.len();
                buckets
                    .entry((day, hour, provider, model, root.clone()))
                    .or_insert_with(|| Bucket {
                        order,
                        ..Bucket::default()
                    })
                    .add(record, rate);
            }
            let volume_id = scan
                .volume_id
                .or_else(|| volumes.remove(&(provider, root.clone())))
                .unwrap_or_else(|| transcripts::volume_id(&root));
            let mut source = json!({
                "fingerprint":{"hostId":scan.host_id.as_ref().unwrap_or(&host_id),"provider":provider,"resolvedHomePath":root,"volumeId":volume_id},
                "status":scan.status,"scannedFiles":scan.scanned,"skippedFiles":scan.skipped,
                "malformedRecords":scan.malformed,"distinctSessions":sessions.len(),"message":scan.message,
            });
            if let Some(id) = physical_ids.as_ref().and_then(|ids| ids.get(&root)) {
                source["fingerprint"]["physicalSourceId"] = id.into();
            }
            if scan.refreshing || (!supplemental && from_memory && counted) {
                source["refreshing"] = true.into();
            }
            if supplemental {
                supplemental_sources.push(source);
            } else {
                sources.push(source);
            }
        }
    }
    cache::prune(dir, retained_since);
    cache::save(dir);
    sources.extend(pending);
    sources.extend(supplemental_sources);
    if from_memory && !sources.iter().any(|source| source["refreshing"] == true) {
        return summarize(dir, input, settings, window, false);
    }
    let collator = icu_collator::Collator::try_new(Default::default(), Default::default()).ok();
    let mut buckets: Vec<_> = buckets.into_iter().collect();
    buckets.sort_by(
        |((day, hour, provider, model, _), bucket),
         ((b_day, b_hour, b_provider, b_model, _), other)| {
            (day, hour, provider)
                .cmp(&(b_day, b_hour, b_provider))
                .then_with(|| {
                    collator
                        .as_ref()
                        .map_or_else(|| model.cmp(b_model), |c| c.compare(model, b_model))
                })
                .then_with(|| bucket.order.cmp(&other.order))
        },
    );
    let mut result = json!({
        "contractVersion":6,"readAt":iso(now()),"timeZone":window.time_zone,"sinceDay":window.since,"untilDay":window.until,
        "sources":sources,"accessRequests":requests,"pricing":rates.value(),"scanDurationMs":started.elapsed().as_millis() as u64,
        "buckets":buckets.into_iter().map(|((day,hour,provider,model,path), bucket)| bucket.value(&day,&hour,provider,&model,&path)).collect::<Vec<_>>(),
    });
    if filter.as_object().is_some_and(|values| !values.is_empty()) {
        result["modelFilter"] = filter;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn provisional_usage_returns_saved_records_until_the_full_request() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("grok");
        let session = home.join("sessions/s");
        fs::create_dir_all(&session).unwrap();
        let state = temp.path().join("state");
        fs::create_dir_all(&state).unwrap();
        let settings = json!({"providerInstances":{"grok":{"driver":"grok","enabled":true,
            "usageAccess":"allowed","environment":[{"name":"GROK_HOME","value":home}]}}});
        fs::write(state.join("settings.json"), settings.to_string()).unwrap();
        let at = now();
        let rates = json!({"fetchedAtMs":at,"document":{"grok":{
            "input_cost_per_token":0.01,"output_cost_per_token":0.01
        }}});
        fs::write(state.join("usage-model-rates.json"), rates.to_string()).unwrap();
        let row = |id| {
            json!({"params":{"sessionId":"s","_meta":{"agentTimestampMs":at},
                "update":{"sessionUpdate":"turn_completed","prompt_id":id,"usage":{"inputTokens":10}}
            }})
        };
        let path = session.join("updates.jsonl");
        fs::write(&path, format!("{}\n", row("first"))).unwrap();

        let date = iso(at).unwrap();
        let mut request = json!({"sinceDay":&date[..10],"untilDay":&date[..10],"timeZone":"UTC","provisional":true});
        let seeded = summary(&state, &request).unwrap();
        assert_eq!(seeded["buckets"][0]["totals"]["uncachedInputTokens"], 10);
        assert!(seeded["sources"][0]["refreshing"].is_null());
        writeln!(
            fs::OpenOptions::new().append(true).open(path).unwrap(),
            "{}",
            row("second")
        )
        .unwrap();

        let provisional = summary(&state, &request).unwrap();
        assert_eq!(
            provisional["buckets"][0]["totals"]["uncachedInputTokens"],
            10
        );
        assert_eq!(provisional["sources"][0]["refreshing"], true);

        request["awaitRefresh"] = true.into();
        let final_result = summary(&state, &request).unwrap();
        assert_eq!(
            final_result["buckets"][0]["totals"]["uncachedInputTokens"],
            20
        );
        assert!(final_result["sources"][0]["refreshing"].is_null());
    }
}
