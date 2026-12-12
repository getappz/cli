use super::grok::grok;
use super::{Window, cache, timestamp};
use memchr::memmem::Finder;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::UNIX_EPOCH,
};

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Record {
    pub timestamp: i64,
    pub session: String,
    pub model: String,
    #[serde(default)]
    pub rate_model: Option<String>,
    pub key: Option<String>,
    pub tokens: [u64; 5],
    pub one_hour: u64,
    pub cost: Option<f64>,
    pub fast: bool,
    #[serde(default)]
    pub ultrafast: bool,
    #[serde(default)]
    pub model_calls: u64,
}

pub(super) fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn trimmed(value: &Value) -> Option<&str> {
    value.as_str().map(str::trim).filter(|s| !s.is_empty())
}

pub(super) fn tokens(value: &Value) -> u64 {
    value
        .as_f64()
        .filter(|n| *n >= 0.0 && *n <= 9_007_199_254_740_991.0)
        .map(|n| n as u64)
        .unwrap_or_default()
}

fn claude(row: &Value) -> Vec<Record> {
    let message = &row["message"];
    let usage = &message["usage"];
    let Some(timestamp) = timestamp(&row["timestamp"]) else {
        return Vec::new();
    };
    let model = text(&message["model"]);
    if row["type"] != "assistant"
        || !usage.is_object()
        || model.trim().is_empty()
        || model == "<synthetic>"
    {
        return Vec::new();
    }
    let key = (message["id"].is_string() || row["requestId"].is_string())
        .then(|| format!("{}:{}", text(&message["id"]), text(&row["requestId"])));
    let record = |model: &str, usage: &Value, key, cost| Record {
        timestamp,
        session: text(&row["sessionId"]).to_owned(),
        model: model.trim().to_owned(),
        rate_model: None,
        key,
        tokens: [
            tokens(&usage["input_tokens"]),
            tokens(&usage["cache_read_input_tokens"]),
            tokens(&usage["cache_creation_input_tokens"]),
            tokens(&usage["output_tokens"]),
            0,
        ],
        one_hour: tokens(&usage["cache_creation"]["ephemeral_1h_input_tokens"]),
        cost,
        fast: message["usage"]["speed"] == "fast",
        ultrafast: false,
        model_calls: 0,
    };
    let mut records = vec![record(model, usage, key.clone(), row["costUSD"].as_f64())];
    for (index, advisor) in usage["iterations"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        let model = text(&advisor["model"]);
        if advisor["type"] == "advisor_message"
            && !model.trim().is_empty()
            && model != "<synthetic>"
        {
            records.push(record(
                model,
                advisor,
                key.as_ref().map(|id| format!("{id}:advisor:{index}")),
                None,
            ));
        }
    }
    records
}

fn pi(row: &Value, session: &mut String) -> Option<Record> {
    let nonblank = |value: &Value| value.as_str().is_some_and(|s| !s.trim().is_empty());
    let source = match row["type"].as_str()? {
        "session" => {
            if nonblank(&row["id"]) {
                *session = text(&row["id"]).to_owned();
            }
            return None;
        }
        "message"
            if matches!(
                row["message"]["role"].as_str(),
                Some("assistant" | "toolResult")
            ) =>
        {
            &row["message"]
        }
        "usage" | "compaction" | "branch_summary" => row,
        _ => return None,
    };
    let id = row["id"].as_str().filter(|id| !id.is_empty())?;
    let timestamp = timestamp(&row["timestamp"])?;
    let usage = &source["usage"];
    if !usage.is_object() {
        return None;
    }
    let (model, rate_model) = if row["type"] == "usage" || source["role"] == "assistant" {
        let provider = trimmed(&source["provider"])?;
        let model = trimmed(&source["model"])?;
        let rate_model = trimmed(&source["responseModel"]).unwrap_or(model);
        (
            format!("{provider}/{rate_model}"),
            Some(rate_model.to_owned()),
        )
    } else {
        ("Tools/summaries".to_owned(), None)
    };
    let output = tokens(&usage["output"]);
    let tokens = [
        tokens(&usage["input"]),
        tokens(&usage["cacheRead"]),
        tokens(&usage["cacheWrite"]),
        output,
        output.min(tokens(&usage["reasoning"])),
    ];
    let cost = usage["cost"]["total"].as_f64().filter(|n| *n > 0.0);
    if tokens == [0; 5] && cost.is_none() {
        return None;
    }
    Some(Record {
        timestamp,
        session: session.clone(),
        key: Some(serde_json::json!([id, row["timestamp"], model]).to_string()),
        model,
        rate_model,
        tokens,
        one_hour: 0,
        cost,
        fast: false,
        ultrafast: false,
        model_calls: 0,
    })
}

fn muse(row: &Value) -> Option<Record> {
    let payload = &row["payload"];
    let event = &payload["event"];
    let stream = &row["stream"];
    let session = stream["id"].as_str().filter(|id| !id.is_empty())?;
    let id = row["id"].as_str().filter(|id| !id.is_empty())?;
    let model = event["model"]
        .as_str()
        .or_else(|| event["model"]["model_id"].as_str())
        .map(str::trim)
        .filter(|model| !model.is_empty())?;
    let usage = &event["usage"];
    let version = row["payload_schema_version"].as_i64();
    if row["schema_version"] != 1
        || row["record_type"] != "event"
        || row["payload_type"] != "runtime.session"
        || !matches!(version, Some(1 | 3))
        || stream["kind"] != "session"
        || !matches!(
            event["kind"].as_str(),
            Some("model_completed" | "automated_review_completed")
        )
        || !usage.is_object()
    {
        return None;
    }
    let recorded_at = row["recorded_at"]
        .as_u64()
        .filter(|at| *at <= 9_007_199_254_740_991)?;
    let source = match payload.get("source_run_record_id") {
        Some(value) => value.as_str().filter(|id| !id.is_empty())?,
        None => id,
    };
    let input = tokens(&usage["input_tokens"]);
    let cached = input.min(tokens(
        ["cache_read_tokens", "cached_input_tokens", "cached_tokens"]
            .into_iter()
            .map(|name| &usage[name])
            .find(|value| !value.is_null())
            .unwrap_or(&Value::Null),
    ));
    let written = (input - cached).min(tokens(&usage["cache_write_tokens"]));
    let output = tokens(&usage["output_tokens"]);
    if input == 0 && output == 0 {
        return None;
    }
    Some(Record {
        timestamp: (recorded_at / 1_000) as i64,
        session: session.to_owned(),
        model: model.to_owned(),
        rate_model: None,
        key: Some(source.to_owned()),
        tokens: [
            input - cached - written,
            cached,
            written,
            output,
            output.min(tokens(&usage["reasoning_tokens"])),
        ],
        one_hour: 0,
        cost: None,
        fast: false,
        ultrafast: false,
        model_calls: 0,
    })
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Codex {
    session: Option<String>,
    model: String,
    last: Option<[u64; 6]>,
    cumulative: Option<[u64; 6]>,
    fork_anchor: Option<i64>,
    ledger: bool,
    fast: bool,
    #[serde(default)]
    ultrafast: bool,
}

fn codex_tokens(value: &Value) -> Option<[u64; 6]> {
    let get = |key: &str| {
        value[key]
            .as_f64()
            .filter(|n| *n >= 0.0 && *n <= 9_007_199_254_740_991.0 && n.fract() == 0.0)
            .map(|n| n as u64)
    };
    let input = get("input_tokens")?;
    let output = get("output_tokens")?;
    let optional = |key: &str, fallback| {
        if value.get(key).is_none() {
            Some(fallback)
        } else {
            get(key)
        }
    };
    let read = optional("cached_input_tokens", 0)?;
    let write = optional("cache_write_input_tokens", 0)?;
    let reason = optional("reasoning_output_tokens", 0)?;
    let total = optional("total_tokens", input + output)?;
    (read + write <= input && reason <= output)
        .then_some([input, read, write, output, reason, total])
}

impl Codex {
    fn read(&mut self, row: &Value) -> Result<Option<Record>, i64> {
        let payload = &row["payload"];
        let at = timestamp(&row["timestamp"]);
        match row["type"].as_str() {
            Some("session_meta") if self.session.is_none() => {
                self.session = Some(
                    payload["id"]
                        .as_str()
                        .unwrap_or_else(|| text(&payload["session_id"]))
                        .to_owned(),
                );
                if payload["forked_from_id"].is_string() || payload["forked_from"].is_string() {
                    self.fork_anchor = at;
                }
                return Ok(None);
            }
            Some("turn_context") => {
                if let Some(model) = payload["model"].as_str() {
                    self.model = model.trim().to_owned();
                }
                self.ledger = false;
                return Ok(None);
            }
            _ => {}
        }
        if let Some(tier) = payload["thread_settings"]["service_tier"].as_str() {
            self.fast = matches!(tier, "priority" | "fast");
            self.ultrafast = tier == "ultrafast";
        }
        let Some(at) = at.filter(|_| !self.model.is_empty()) else {
            return Ok(None);
        };
        let mut key = None;
        let last = if row["type"] == "token_usage_record" {
            if self.fork_anchor.is_some_and(|anchor| at < anchor) {
                return Ok(None);
            }
            let Some(response) = payload["response_id"].as_str().filter(|id| !id.is_empty()) else {
                return Ok(None);
            };
            let Some(last) = codex_tokens(&payload["usage"]) else {
                return Ok(None);
            };
            key = Some(
                serde_json::json!([self.session.as_deref().unwrap_or_default(), response])
                    .to_string(),
            );
            self.ledger = true;
            self.cumulative = self
                .cumulative
                .map(|previous| std::array::from_fn(|i| previous[i].saturating_add(last[i])))
                .or(Some(last));
            last
        } else if payload["type"] == "token_count" && payload["info"].is_object() {
            let info = &payload["info"];
            let cumulative = codex_tokens(&info["total_token_usage"]);
            let previous = self.cumulative;
            if cumulative.is_some() {
                self.cumulative = cumulative;
            }
            if self.ledger || self.fork_anchor.is_some_and(|anchor| at < anchor) {
                return Ok(None);
            }
            let last = codex_tokens(&info["last_token_usage"]).ok_or(at)?;
            if cumulative.is_none() && !info["total_token_usage"].is_null() {
                return Err(at);
            }
            if last[0] + last[3] == 0 {
                self.last = None;
                return Ok(None);
            }
            if cumulative.is_some_and(|total| Some(total) == previous)
                || (cumulative.is_none() && self.last == Some(last))
            {
                return Ok(None);
            }
            if last[5] != last[0] + last[3] {
                return Err(at);
            }
            if let Some(total) = cumulative {
                let baseline = previous.unwrap_or_default();
                let rewind = (0..6).any(|i| total[i] < baseline[i]);
                if total != last
                    && !(0..6).all(|i| {
                        if rewind || previous.is_none() {
                            total[i] >= last[i]
                        } else {
                            total[i] - baseline[i] == last[i]
                        }
                    })
                {
                    return Err(at);
                }
            } else {
                self.cumulative = Some(std::array::from_fn(|i| {
                    previous.unwrap_or_default()[i].saturating_add(last[i])
                }));
            }
            self.last = Some(last);
            last
        } else {
            return Ok(None);
        };
        let [input, read, write, output, reasoning, _] = last;
        Ok(Some(Record {
            timestamp: at,
            session: self.session.clone().unwrap_or_default(),
            model: self.model.clone(),
            rate_model: None,
            key,
            tokens: [input - read - write, read, write, output, reasoning],
            one_hour: 0,
            cost: None,
            fast: self.fast,
            ultrafast: self.ultrafast,
            model_calls: 0,
        }))
    }
}

/// What a run of transcript lines produced, before any window is applied.
#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Parsed {
    pub records: Vec<Record>,
    /// Timestamps of Codex usage rows that failed validation.
    pub errors: Vec<i64>,
    /// A line was too long or the file failed mid-read.
    pub partial: bool,
}

/// State carried from one transcript line to the next.
#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Parser {
    codex: Codex,
    pi_session: String,
}

impl Parser {
    pub(super) fn markers(provider: &str) -> Vec<Finder<'static>> {
        let markers: &[&str] = match provider {
            "claude" => &["\"usage\""],
            "pi" => &["\"usage\"", "\"session\""],
            "muse" => &["\"model_completed\"", "\"automated_review_completed\""],
            "grok" => &["\"turn_completed\""],
            _ => &[
                "\"session_meta\"",
                "\"turn_context\"",
                "\"token_count\"",
                "\"token_usage_record\"",
                "\"thread_settings\"",
            ],
        };
        markers
            .iter()
            .map(|marker| Finder::new(marker.as_bytes()).into_owned())
            .collect()
    }

    pub(super) fn line(
        &mut self,
        provider: &str,
        line: &[u8],
        markers: &[Finder<'_>],
        out: &mut Parsed,
    ) {
        if !markers.iter().any(|marker| marker.find(line).is_some()) {
            return;
        }
        let Ok(row) = serde_json::from_slice::<Value>(line) else {
            return;
        };
        match provider {
            "claude" => out.records.extend(claude(&row)),
            "pi" => out.records.extend(pi(&row, &mut self.pi_session)),
            "muse" => out.records.extend(muse(&row)),
            "grok" => out.records.extend(grok(&row)),
            _ => match self.codex.read(&row) {
                Ok(record) => out.records.extend(record),
                Err(at) => out.errors.push(at),
            },
        }
    }
}

pub(super) struct Scan {
    pub records: Vec<Record>,
    pub file_starts: Vec<usize>,
    pub status: &'static str,
    pub message: Option<String>,
    pub scanned: usize,
    pub skipped: usize,
    pub malformed: usize,
    pub host_id: Option<String>,
    pub volume_id: Option<String>,
    pub refreshing: bool,
}

impl Default for Scan {
    fn default() -> Self {
        Self {
            records: Vec::new(),
            file_starts: Vec::new(),
            status: "ok",
            message: None,
            scanned: 0,
            skipped: 0,
            malformed: 0,
            host_id: None,
            volume_id: None,
            refreshing: false,
        }
    }
}

fn merge_record(held: &mut Record, copy: &Record, smaller: bool) {
    let choose = if smaller { u64::min } else { u64::max };
    held.tokens = std::array::from_fn(|i| choose(held.tokens[i], copy.tokens[i]));
    held.one_hour = choose(held.one_hour, copy.one_hour);
    held.model_calls = match (held.model_calls, copy.model_calls) {
        (0, value) | (value, 0) => value,
        (a, b) => choose(a, b),
    };
    held.cost = match (held.cost, copy.cost) {
        (Some(a), Some(b)) => Some(if smaller { a.min(b) } else { a.max(b) }),
        (a, b) => a.or(b),
    };
}

pub(super) fn merge_copies(
    scans: &mut [(PathBuf, Scan)],
    provider: &str,
    keep: impl Fn(&Record) -> bool,
) {
    let mut keyed = HashMap::<String, (usize, usize)>::new();
    for source in 0..scans.len() {
        let (earlier, current) = scans.split_at_mut(source);
        let records = &mut current[0].1.records;
        let mut merged: Vec<Record> = Vec::with_capacity(records.len());
        for record in std::mem::take(records).into_iter().filter(&keep) {
            let Some(key) = &record.key else {
                merged.push(record);
                continue;
            };
            if let Some(&(held_source, index)) = keyed.get(key) {
                let held = if held_source == source {
                    &mut merged[index]
                } else {
                    &mut earlier[held_source].1.records[index]
                };
                merge_record(held, &record, provider == "grok");
            } else {
                keyed.insert(key.clone(), (source, merged.len()));
                merged.push(record);
            }
        }
        *records = merged;
    }
}

pub(super) fn scan(
    dir: &Path,
    provider: &str,
    root: &Path,
    since: i64,
    retained_since: i64,
    window: &Window<'_>,
) -> Scan {
    let mut scan = Scan::default();
    let mut listed = HashSet::new();
    let mut files = Vec::new();
    let mut pending = vec![root.to_owned()];
    while let Some(folder) = pending.pop() {
        let entries = match fs::read_dir(&folder) {
            Ok(entries) => entries,
            Err(error) => {
                scan.status = if folder == root && error.kind() == io::ErrorKind::NotFound {
                    "missing"
                } else {
                    "partial"
                };
                scan.message = Some(if scan.status == "missing" {
                    "No transcript directory on this environment.".into()
                } else {
                    "Some transcript paths could not be read.".into()
                });
                continue;
            }
        };
        let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
        entries.sort_by_key(|entry| entry.file_name());
        let nested = pending.len();
        for entry in entries {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() && !kind.is_symlink() {
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    if entry
                        .metadata()
                        .is_ok_and(|meta| meta.file_attributes() & 0x400 != 0)
                    {
                        continue;
                    }
                }
                pending.push(path);
                continue;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if provider == "muse" && name != "session.jsonl" {
                continue;
            }
            if provider == "grok" && name != "updates.jsonl" {
                continue;
            }
            let compressed = name.ends_with(".jsonl.zst");
            if !kind.is_file() || !(compressed || name.ends_with(".jsonl")) {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            listed.insert(path.clone());
            let mtime = meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok());
            if mtime.is_some_and(|time| (time.as_millis() as i64) < since) {
                continue;
            }
            let mtime = mtime.map_or(0, |time| time.as_nanos() as u64);
            files.push((path, compressed, meta.len(), mtime));
        }
        if provider == "muse" {
            pending[nested..].reverse();
        }
    }

    let paths: Vec<_> = files.iter().map(|(path, ..)| path.as_path()).collect();
    let mut entries = cache::lookup(dir, provider, &paths);
    let stale: Vec<_> = (0..files.len())
        .filter(|&i| {
            let (_, _, size, mtime) = files[i];
            entries[i]
                .as_ref()
                .is_none_or(|entry| !entry.current(size, mtime))
        })
        .collect();
    let next = AtomicUsize::new(0);
    let workers = thread::available_parallelism()
        .map_or(4, |n| n.get())
        .clamp(1, 8)
        .min(stale.len());
    let parsed: Vec<_> = thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(|| {
                    let mut done = Vec::new();
                    while let Some(&i) = stale.get(next.fetch_add(1, Ordering::Relaxed)) {
                        let (path, compressed, size, mtime) = &files[i];
                        let prior = entries[i].as_deref();
                        done.push((
                            i,
                            cache::read(provider, path, *compressed, *size, *mtime, prior),
                        ));
                    }
                    done
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| handle.join().unwrap_or_default())
            .collect()
    });
    let mut fresh = Vec::new();
    for (i, result) in parsed {
        entries[i] = result.ok().map(Arc::new);
        if let Some(entry) = &entries[i] {
            fresh.push((files[i].0.clone(), entry.clone()));
        }
    }
    let retained = cache::update_and_retain(dir, provider, root, &listed, fresh, retained_since);
    if scan.status != "partial"
        && entries.iter().all(|entry| {
            entry
                .as_ref()
                .is_some_and(|entry| !entry.done.partial && !entry.tail.partial)
        })
    {
        cache::cover(dir, provider, root, since);
    }
    aggregate(
        scan,
        provider,
        window,
        entries
            .into_iter()
            .map(|entry| (true, entry))
            .chain(retained.into_iter().map(|entry| (false, Some(entry)))),
    )
}

pub(super) fn cached_scan(
    dir: &Path,
    provider: &str,
    root: &Path,
    retained_since: i64,
    window: &Window<'_>,
) -> Scan {
    let mut scan = Scan::default();
    if !root.exists() {
        scan.status = "missing";
        scan.message = Some("No transcript directory on this environment.".into());
    }
    let entries = cache::update_and_retain(
        dir,
        provider,
        root,
        &HashSet::new(),
        Vec::new(),
        retained_since,
    );
    aggregate(
        scan,
        provider,
        window,
        entries.into_iter().map(|entry| (false, Some(entry))),
    )
}

fn aggregate(
    mut scan: Scan,
    provider: &str,
    window: &Window<'_>,
    entries: impl IntoIterator<Item = (bool, Option<Arc<cache::Entry>>)>,
) -> Scan {
    for (live, entry) in entries {
        let Some(entry) = entry else {
            scan.status = "partial";
            continue;
        };
        if live && (entry.done.partial || entry.tail.partial) {
            scan.status = "partial";
        }
        let malformed = entry
            .done
            .errors
            .iter()
            .chain(&entry.tail.errors)
            .filter(|at| window.bucket(**at).is_some())
            .count();
        scan.malformed += malformed;
        let mut found = false;
        let mut keyed = HashMap::<&str, usize>::new();
        let start = scan.records.len();
        for (index, record) in entry
            .done
            .records
            .iter()
            .chain(&entry.tail.records)
            .enumerate()
        {
            if record.key.is_none() && window.bucket(record.timestamp).is_none() {
                continue;
            }
            found = true;
            if provider == "muse" {
                scan.records.push(record.clone());
                continue;
            }
            if index < entry.done.records.len()
                && let Some(key) = record.key.as_deref()
            {
                if let Some(&index) = keyed.get(key) {
                    let held = &mut scan.records[index];
                    merge_record(held, record, false);
                    continue;
                }
                keyed.insert(key, scan.records.len());
            }
            scan.records.push(record.clone());
        }
        if provider == "codex" && scan.records.len() > start {
            scan.file_starts.push(start);
        }
        scan.scanned += usize::from(found);
        scan.skipped += usize::from(malformed > 0 && !found);
    }
    if scan.status == "missing" && scan.scanned > 0 {
        scan.status = "ok";
    }
    if scan.malformed > 0 {
        scan.status = "partial";
        let warning = format!(
            "{} malformed usage {} skipped.",
            scan.malformed,
            if scan.malformed == 1 {
                "record"
            } else {
                "records"
            }
        );
        scan.message = Some(
            scan.message
                .map_or_else(|| warning.clone(), |message| format!("{message} {warning}")),
        );
    }
    scan
}

#[cfg(unix)]
pub(super) fn volume_id(path: &Path) -> String {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(path)
        .ok()
        .map(|meta| format!("{}:{}", meta.dev() as f64, meta.ino() as f64))
        .unwrap_or_default()
}

#[cfg(windows)]
pub(super) fn volume_id(path: &Path) -> String {
    use std::{
        mem::MaybeUninit,
        os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    };
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, GetFileInformationByHandle,
    };
    let Ok(file) = fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
    else {
        return String::new();
    };
    let mut info = MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // The handle is live, and Windows initializes the structure on success.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
        return String::new();
    }
    let info = unsafe { info.assume_init() };
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    format!("{}:{}", info.dwVolumeSerialNumber, index as f64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn grok_allocates_unitemized_cost_to_the_remaining_models() {
        let row = json!({"timestamp":1_700_000_000,"params":{"sessionId":"s1","update":{
            "sessionUpdate":"turn_completed","prompt_id":"p1","usage":{
                "costUsdTicks":5_000_000_000_u64,"modelUsage":{
                    "grok-a":{"inputTokens":10,"cachedReadTokens":3,"outputTokens":2,
                        "reasoningTokens":4,"costUsdTicks":1_000_000_000,"modelCalls":2},
                    "grok-b":{"inputTokens":20,"outputTokens":5}
                }
            }
        }}});
        let mut parsed = Parsed::default();
        Parser::default().line(
            "grok",
            &serde_json::to_vec(&row).unwrap(),
            &Parser::markers("grok"),
            &mut parsed,
        );
        let [first, second] = parsed.records.as_slice() else {
            panic!("expected two Grok model usage records");
        };
        assert_eq!(first.model, "grok-a");
        assert_eq!(first.tokens, [7, 3, 0, 2, 2]);
        assert_eq!(first.cost, Some(0.1));
        assert_eq!(second.cost, Some(0.4));
    }

    #[test]
    fn grok_merges_growing_rows_before_counting_the_smaller_file_copy() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sessions");
        let row = |input| {
            json!({"timestamp":1_700_000_000,"params":{"sessionId":"s","update":{
                "sessionUpdate":"turn_completed","prompt_id":"p","usage":{"inputTokens":input}
            }}})
            .to_string()
        };
        for (session, rows) in [("a", vec![row(10), row(25)]), ("b", vec![row(20)])] {
            let folder = root.join(session);
            fs::create_dir_all(&folder).unwrap();
            fs::write(folder.join("updates.jsonl"), rows.join("\n") + "\n").unwrap();
            fs::write(folder.join("unrelated.jsonl"), row(5)).unwrap();
        }
        let args = json!({"sinceDay":"2023-11-14","untilDay":"2023-11-14","timeZone":"UTC"});
        let mut scans = [(
            root.clone(),
            scan(
                dir.path(),
                "grok",
                &root,
                0,
                0,
                &Window::read(&args).unwrap(),
            ),
        )];
        merge_copies(&mut scans, "grok", |_| true);
        let scan = &scans[0].1;
        assert_eq!(scan.scanned, 2);
        assert_eq!(scan.records.len(), 1);
        assert_eq!(scan.records[0].tokens[0], 20);
    }

    fn pi_row(provider: &str, model: &str, response_model: &str) -> Value {
        json!({
            "type":"usage","id":"u1","timestamp":"2026-12-05T01:02:03.000Z",
            "provider":provider,"model":model,"responseModel":response_model,
            "usage":{"input":1,"output":2},
        })
    }

    #[test]
    fn pi_model_names_are_trimmed_and_blank_ones_are_skipped() {
        let mut session = String::new();
        let record = pi(&pi_row(" acme ", " base ", " fancy "), &mut session).unwrap();
        assert_eq!(record.model, "acme/fancy");
        let record = pi(&pi_row("acme", " base ", "  "), &mut session).unwrap();
        assert_eq!(record.model, "acme/base");
        assert!(pi(&pi_row("acme", "  ", ""), &mut session).is_none());
        assert!(pi(&pi_row("  ", "base", ""), &mut session).is_none());
    }

    fn muse_row(model: Value) -> Value {
        json!({
            "schema_version":1,"record_type":"event","payload_type":"runtime.session",
            "payload_schema_version":1,"id":"r1","recorded_at":1_700_000_000_000_u64,
            "stream":{"kind":"session","id":"s1"},
            "payload":{"event":{"kind":"model_completed","model":model,
                "usage":{"input_tokens":3,"output_tokens":4}}},
        })
    }

    #[test]
    fn muse_model_names_are_trimmed_and_blank_ones_are_skipped() {
        assert_eq!(muse(&muse_row(json!(" m1 "))).unwrap().model, "m1");
        assert_eq!(
            muse(&muse_row(json!({"model_id":" m2 "}))).unwrap().model,
            "m2"
        );
        assert!(muse(&muse_row(json!("   "))).is_none());
        assert!(muse(&muse_row(json!({"model_id":" "}))).is_none());
    }
}
