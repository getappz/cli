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

mod cache;
mod consent;
mod limits;
mod muse;
mod pricing;
mod transcripts;

pub(super) use consent::{client_instances, client_providers, is_consent_request, save_consent};
pub(crate) use limits::{exhausted_codex_window, refresh_codex_limits};

const PROVIDERS: [(&str, &str); 4] = [
    ("claudeAgent", "claude"),
    ("codex", "codex"),
    ("pi", "pi"),
    ("muse", "muse"),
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

fn host_path() -> PathBuf {
    env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .unwrap_or_default()
}

fn instance_environment(instance: &Value, key: &str) -> Option<String> {
    let entry = instance["environment"]
        .as_array()
        .into_iter()
        .flatten()
        .rev()
        .find(|entry| entry["name"] == key);
    match entry {
        Some(entry) => entry["value"].as_str().map(str::to_owned),
        None => env::var(key).ok(),
    }
}

fn enabled(instance: &Value) -> bool {
    instance["enabled"] != false
        && instance["config"]["enabled"] != false
        && (!matches!(instance["driver"].as_str(), Some("pi" | "muse"))
            || instance["enabled"] == true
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
    env::var("T3CODE_HOST_ID")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            fs::read_to_string(dir.parent()?.join("usage-host-id"))
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            env::var(if cfg!(windows) {
                "COMPUTERNAME"
            } else {
                "HOSTNAME"
            })
            .ok()
            .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| dir.display().to_string())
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
    totals: [u64; 5],
    categories: Option<[f64; 4]>,
    sessions: HashSet<String>,
    cost: f64,
    savings: f64,
    fast: f64,
    records: u64,
    unpriced: u64,
    unpriced_tokens: u64,
    reported: u64,
}

impl Bucket {
    fn add(&mut self, record: transcripts::Record, rate: Option<pricing::Rate>) {
        self.records += 1;
        if !record.session.is_empty() {
            self.sessions.insert(record.session);
        }
        for (total, count) in self.totals.iter_mut().zip(record.tokens) {
            *total = total.saturating_add(count);
        }
        let [input, read, write, output, _] = record.tokens.map(|n| n as f64);
        let mut cost = record.cost.unwrap_or_default();
        if let Some(rate) = rate {
            let one_hour = (record.one_hour as f64).min(write);
            let list = [
                input * rate.input,
                read * rate.read,
                (write - one_hour) * rate.write + one_hour * rate.write_one_hour,
                output * rate.output,
            ];
            let list_total: f64 = list.iter().sum();
            cost = record.cost.unwrap_or(list_total);
            if record.cost.is_none() || list_total > 0.0 {
                let scale = record.cost.map_or(1.0, |cost| cost / list_total);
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
        value
    }
}

pub(super) fn refresh_rates(dir: &Path) -> Value {
    pricing::read(dir, Duration::from_secs(60)).value()
}

pub(super) fn summary(dir: &Path, input: &Value) -> Result<Value, Value> {
    let window = Window::read(input)?;
    let _scan = SCAN.lock().unwrap_or_else(|error| error.into_inner());
    let started = Instant::now();
    let settings = match fs::read_to_string(dir.join("settings.json")) {
        Ok(text) => crate::theme_cli::parse_settings(&text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(json!({})),
        Err(_) => None,
    }.ok_or_else(|| json!({"_tag":"UsageReadError","reason":"scanFailed","detail":"Server settings could not be read."}))?;
    let rates = pricing::read(dir, Duration::from_secs(86_400));
    let filter = model_filter(&input["modelFilter"]);
    let mut sources = Vec::new();
    let mut requests = Vec::new();
    let mut buckets = BTreeMap::new();
    let mut seen = HashSet::new();
    let mut pending = Vec::new();
    let host_id = host_id(dir);
    let retention = settings["usageHistoryRetentionDays"].as_i64().unwrap_or(92);
    let retained_since = if settings["usageHistoryRetentionDays"] == "unlimited" {
        0
    } else {
        now()
            .saturating_sub(retention.max(0).saturating_mul(DAY_MS))
            .max(0)
    };
    for (driver, provider) in PROVIDERS {
        let mut discovered = Vec::new();
        for (id, instance) in instances(&settings, driver) {
            if !enabled(&instance) {
                continue;
            }
            let access = instance["usageAccess"].as_str();
            if access != Some("allowed") && !instance["usageAccess"].is_null() {
                continue;
            }
            let mut roots = Vec::new();
            if provider == "pi" {
                roots.extend(pi_launch_root(&instance));
            }
            if provider == "muse" {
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
                let root = if provider == "muse" {
                    muse::canonical_root(root)
                } else {
                    root
                };
                if seen.insert((provider, root.clone())) {
                    discovered.push(root);
                }
            }
        }
        let mut scans = discovered.into_iter().map(|root| {
            let scan = transcripts::scan(
                dir,
                provider,
                &root,
                window.scan_since.max(retained_since),
                &window,
            );
            (root, scan)
        });
        let mut muse_scans = Vec::new();
        if provider == "muse" {
            muse_scans.extend(scans.by_ref());
            transcripts::merge_muse_copies(&mut muse_scans, |record| {
                kept(&filter, provider, &record.model)
            });
        }
        for (root, scan) in muse_scans.into_iter().chain(scans) {
            let mut sessions = HashSet::new();
            for record in scan.records {
                if !kept(&filter, provider, &record.model) {
                    continue;
                }
                let Some((day, hour)) = window.bucket(record.timestamp) else {
                    continue;
                };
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
                let rate = override_rate.or_else(|| {
                    rates.rate(&model).or_else(|| {
                        (provider == "pi")
                            .then(|| model.split_once('/'))
                            .flatten()
                            .and_then(|(_, bare)| rates.rate(bare))
                    })
                });
                buckets
                    .entry((day, hour, provider, model, root.clone()))
                    .or_insert_with(Bucket::default)
                    .add(record, rate);
            }
            sources.push(json!({
                "fingerprint":{"hostId":host_id,"provider":provider,"resolvedHomePath":root,"volumeId":transcripts::volume_id(&root)},
                "status":scan.status,"scannedFiles":scan.scanned,"skippedFiles":scan.skipped,
                "malformedRecords":scan.malformed,"distinctSessions":sessions.len(),"message":scan.message,
            }));
        }
    }
    cache::save(dir);
    sources.extend(pending);
    let mut result = json!({
        "contractVersion":6,"readAt":iso(now()),"timeZone":window.time_zone,"sinceDay":window.since,"untilDay":window.until,
        "sources":sources,"accessRequests":requests,"pricing":rates.value(),"scanDurationMs":started.elapsed().as_millis() as u64,
        "buckets":buckets.into_iter().map(|((day,hour,provider,model,path), bucket)| bucket.value(&day,&hour,provider,&model,&path)).collect::<Vec<_>>(),
    });
    if filter.as_object().is_some_and(|values| !values.is_empty()) {
        result["modelFilter"] = filter;
    }
    Ok(result)
}
