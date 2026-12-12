use super::process::{self, TreeProcessSample};
use super::{iso_utc, now_millis, option_from, option_none, option_some};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Instant;

const SAMPLE_INTERVAL_MS: u64 = 2_000;
const MAX_HISTORY_SAMPLES: usize = 1_800; // 1 hour at 2s intervals
const MAX_HISTORY_WINDOW_MS: u64 = 60 * 60_000;

#[derive(Clone)]
struct ProcessTrack {
    first_seen_ms: i64,
    prev_cpu_time_ms: u64,
    prev_io_read_bytes: u64,
    prev_io_write_bytes: u64,
    peak_resident_bytes: u64,
}

struct ProcessEntry {
    pid: u32,
    ppid: u32,
    start_time_ms: u64,
    run_time_ms: u64,
    depth: u32,
    child_pids: Vec<u32>,
    name: String,
    command: String,
    status: String,
    category: &'static str,
    cpu_percent: f64,
    cpu_time_ms: u64,
    delta_cpu_time_ms: u64,
    resident_bytes: u64,
    peak_resident_bytes: u64,
    virtual_bytes: u64,
    io_read_bytes: u64,
    io_write_bytes: u64,
    delta_io_read_bytes: u64,
    delta_io_write_bytes: u64,
    io_read_per_sec: f64,
    io_write_per_sec: f64,
    io_semantics: &'static str,
    first_seen_ms: i64,
    last_seen_ms: i64,
}

impl ProcessEntry {
    fn to_telemetry_json(&self) -> Value {
        json!({
            "identity": {
                "pid": self.pid,
                "startTimeMs": self.start_time_ms,
            },
            "ppid": self.ppid,
            "childPids": self.child_pids,
            "depth": self.depth,
            "name": self.name,
            "command": self.command,
            "status": self.status,
            "category": self.category,
            "cpuPercent": self.cpu_percent,
            "cpuTimeMs": self.cpu_time_ms,
            "residentBytes": self.resident_bytes,
            "peakResidentBytes": self.peak_resident_bytes,
            "virtualBytes": self.virtual_bytes,
            "ioReadBytes": self.io_read_bytes,
            "ioWriteBytes": self.io_write_bytes,
            "ioReadBytesPerSecond": self.io_read_per_sec,
            "ioWriteBytesPerSecond": self.io_write_per_sec,
            "ioSemantics": self.io_semantics,
            "runTimeMs": self.run_time_ms,
            "firstSeenAt": iso_utc(self.first_seen_ms),
            "lastSeenAt": iso_utc(self.last_seen_ms),
        })
    }
}

struct CapturedSample {
    sampled_at_ms: i64,
    collection_duration_micros: u64,
    scanned_count: usize,
    inaccessible_count: usize,
    processes: Vec<ProcessEntry>,
    error: Option<String>,
    snapshot_json: Arc<Value>,
}

struct TelemetryState {
    tracks: HashMap<(u32, u64), ProcessTrack>,
    history: VecDeque<Arc<CapturedSample>>,
    last_sample_ms: Option<i64>,
    total_starts: u64,
    total_exits: u64,
}

impl TelemetryState {
    fn new() -> Self {
        Self {
            tracks: HashMap::new(),
            history: VecDeque::with_capacity(256),
            last_sample_ms: None,
            total_starts: 0,
            total_exits: 0,
        }
    }

    fn record_scan(
        &mut self,
        root_pid: u32,
        now_ms: i64,
        duration_micros: u64,
        scan: Result<process::ProcessTreeScan, String>,
    ) -> Arc<CapturedSample> {
        let elapsed_ms = self
            .last_sample_ms
            .map(|prev| (now_ms - prev).max(1) as f64)
            .unwrap_or(SAMPLE_INTERVAL_MS as f64);
        let elapsed_secs = (elapsed_ms / 1_000.0).max(0.001);

        let (scanned_count, inaccessible_count, raw_tree, error) = match scan {
            Ok(s) => (s.scanned_count, s.inaccessible_count, s.processes, None),
            Err(err) => (0, 0, Vec::new(), Some(err)),
        };

        let mut new_tracks = HashMap::with_capacity(raw_tree.len());
        let mut entries = Vec::with_capacity(raw_tree.len());
        let mut starts = 0u64;

        for TreeProcessSample {
            raw,
            depth,
            child_pids,
        } in raw_tree
        {
            let key = (raw.pid, raw.start_time_ms);
            let prev = self.tracks.get(&key);
            if prev.is_none() && self.last_sample_ms.is_some() {
                starts += 1;
            }
            let first_seen_ms = prev.map_or(now_ms, |p| p.first_seen_ms);
            let delta_cpu = prev.map_or(0, |p| raw.cpu_time_ms.saturating_sub(p.prev_cpu_time_ms));
            let delta_io_r = prev.map_or(0, |p| {
                raw.io_read_bytes.saturating_sub(p.prev_io_read_bytes)
            });
            let delta_io_w = prev.map_or(0, |p| {
                raw.io_write_bytes.saturating_sub(p.prev_io_write_bytes)
            });
            let cpu_percent = if prev.is_some() {
                (delta_cpu as f64 / elapsed_ms) * 100.0
            } else {
                0.0
            };
            let peak_resident_bytes = prev.map_or(raw.resident_bytes, |p| {
                p.peak_resident_bytes.max(raw.resident_bytes)
            });
            let run_time_ms = if raw.start_time_ms > 0 && now_ms > 0 {
                (now_ms as u64).saturating_sub(raw.start_time_ms)
            } else {
                0
            };
            let category = if raw.pid == root_pid {
                "server"
            } else {
                "server-child"
            };

            new_tracks.insert(
                key,
                ProcessTrack {
                    first_seen_ms,
                    prev_cpu_time_ms: raw.cpu_time_ms,
                    prev_io_read_bytes: raw.io_read_bytes,
                    prev_io_write_bytes: raw.io_write_bytes,
                    peak_resident_bytes,
                },
            );

            entries.push(ProcessEntry {
                pid: raw.pid,
                ppid: raw.ppid,
                start_time_ms: raw.start_time_ms,
                run_time_ms,
                depth,
                child_pids,
                name: raw.name,
                command: raw.command,
                status: if raw.status.trim().is_empty() {
                    "Unknown".to_owned()
                } else {
                    raw.status
                },
                category,
                cpu_percent,
                cpu_time_ms: raw.cpu_time_ms,
                delta_cpu_time_ms: delta_cpu,
                resident_bytes: raw.resident_bytes,
                peak_resident_bytes,
                virtual_bytes: raw.virtual_bytes,
                io_read_bytes: raw.io_read_bytes,
                io_write_bytes: raw.io_write_bytes,
                delta_io_read_bytes: delta_io_r,
                delta_io_write_bytes: delta_io_w,
                io_read_per_sec: if prev.is_some() {
                    delta_io_r as f64 / elapsed_secs
                } else {
                    0.0
                },
                io_write_per_sec: if prev.is_some() {
                    delta_io_w as f64 / elapsed_secs
                } else {
                    0.0
                },
                io_semantics: raw.io_semantics,
                first_seen_ms,
                last_seen_ms: now_ms,
            });
        }

        let exits = if self.last_sample_ms.is_some() {
            self.tracks
                .keys()
                .filter(|k| !new_tracks.contains_key(*k))
                .count() as u64
        } else {
            0
        };
        self.total_starts += starts;
        self.total_exits += exits;
        self.tracks = new_tracks;
        self.last_sample_ms = Some(now_ms);

        let snapshot_json = Arc::new(build_snapshot_json(
            now_ms,
            duration_micros,
            scanned_count,
            inaccessible_count,
            &entries,
            self.total_starts,
            self.total_exits,
            error.as_deref(),
        ));

        let sample = Arc::new(CapturedSample {
            sampled_at_ms: now_ms,
            collection_duration_micros: duration_micros,
            scanned_count,
            inaccessible_count,
            processes: entries,
            error,
            snapshot_json,
        });
        self.history.push_back(Arc::clone(&sample));
        while self.history.len() > MAX_HISTORY_SAMPLES {
            self.history.pop_front();
        }
        sample
    }
}

static STATE: LazyLock<Mutex<TelemetryState>> = LazyLock::new(|| Mutex::new(TelemetryState::new()));

fn capture_now() -> Arc<CapturedSample> {
    let root_pid = std::process::id();
    let started = Instant::now();
    let scan = process::scan_process_tree(root_pid);
    let duration_micros = started.elapsed().as_micros() as u64;
    let now_ms = now_millis();
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    guard.record_scan(root_pid, now_ms, duration_micros, scan)
}

fn latest_or_capture(max_age_ms: i64) -> Arc<CapturedSample> {
    let now_ms = now_millis();
    {
        let guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(last) = guard.history.back()
            && now_ms - last.sampled_at_ms < max_age_ms
        {
            return Arc::clone(last);
        }
    }
    capture_now()
}

fn aggregate_json(entries: &[&ProcessEntry], process_starts: u64, process_exits: u64) -> Value {
    let mut cpu_pct = 0.0;
    let mut cpu_ms = 0u64;
    let mut rss = 0u64;
    let mut peak_rss = 0u64;
    let mut io_r = 0u64;
    let mut io_w = 0u64;
    let mut io_r_ps = 0.0;
    let mut io_w_ps = 0.0;
    for e in entries {
        cpu_pct += e.cpu_percent;
        cpu_ms += e.cpu_time_ms;
        rss += e.resident_bytes;
        peak_rss += e.peak_resident_bytes;
        io_r += e.io_read_bytes;
        io_w += e.io_write_bytes;
        io_r_ps += e.io_read_per_sec;
        io_w_ps += e.io_write_per_sec;
    }
    json!({
        "processCount": entries.len(),
        "currentCpuPercent": cpu_pct,
        "cpuTimeMs": cpu_ms,
        "currentRssBytes": rss,
        "peakRssBytes": peak_rss,
        "ioReadBytes": io_r,
        "ioWriteBytes": io_w,
        "ioReadBytesPerSecond": io_r_ps,
        "ioWriteBytesPerSecond": io_w_ps,
        "processStarts": process_starts,
        "processExits": process_exits,
    })
}

fn health_json_parts(
    sampled_at_ms: i64,
    collection_duration_micros: u64,
    scanned_count: usize,
    retained_count: usize,
    inaccessible_count: usize,
    error: Option<&str>,
) -> Value {
    let ts = iso_utc(sampled_at_ms);
    json!({
        "native": {
            "status": if error.is_some() { "degraded" } else { "healthy" },
            "lastSampleAt": option_some(Value::String(ts)),
            "lastError": option_from(error.map(str::to_owned)),
        },
        "desktop": {
            "status": "unavailable",
            "lastSampleAt": option_none(),
            "lastError": option_none(),
        },
        "sidecarVersion": option_some(Value::String(env!("CARGO_PKG_VERSION").to_owned())),
        "sidecarPid": option_some(Value::from(std::process::id())),
        "restartCount": 0,
        "collectionDurationMicros": collection_duration_micros,
        "scannedProcessCount": scanned_count,
        "retainedProcessCount": retained_count,
        "inaccessibleProcessCount": inaccessible_count,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_snapshot_json(
    sampled_at_ms: i64,
    collection_duration_micros: u64,
    scanned_count: usize,
    inaccessible_count: usize,
    processes: &[ProcessEntry],
    process_starts: u64,
    process_exits: u64,
    error: Option<&str>,
) -> Value {
    let ts = iso_utc(sampled_at_ms);
    let backend: Vec<&ProcessEntry> = processes.iter().collect();
    let empty: Vec<&ProcessEntry> = Vec::new();
    let backend_agg = aggregate_json(&backend, process_starts, process_exits);
    let empty_agg = aggregate_json(&empty, 0, 0);

    json!({
        "readAt": ts,
        "sampleIntervalMs": SAMPLE_INTERVAL_MS,
        "processes": processes.iter().map(ProcessEntry::to_telemetry_json).collect::<Vec<_>>(),
        "groups": {
            "backend": backend_agg,
            "electron": empty_agg,
            "monitor": empty_agg,
            "allT3": backend_agg,
        },
        "power": {
            "source": "unknown",
            "idle": "unknown",
            "idleSeconds": Value::Null,
            "locked": "unknown",
            "suspended": false,
            "onBattery": "unknown",
            "lowPowerMode": "unknown",
            "thermalState": "unknown",
            "stale": true,
            "updatedAt": ts,
        },
        "speedLimitPercent": option_none(),
        "attribution": {
            "readAt": ts,
            "entries": [],
        },
        "health": health_json_parts(
            sampled_at_ms,
            collection_duration_micros,
            scanned_count,
            processes.len(),
            inaccessible_count,
            error,
        ),
    })
}

fn format_elapsed(run_time_ms: u64) -> String {
    let total_seconds = run_time_ms / 1_000;
    let hours = total_seconds / 3_600;
    let minutes = (total_seconds % 3_600) / 60;
    let seconds = total_seconds % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

fn can_signal_category(category: &str) -> bool {
    matches!(category, "server-child" | "provider-root" | "terminal-root")
}

pub(crate) fn read_process_diagnostics() -> Value {
    let sample = latest_or_capture(1_500);
    let processes: Vec<Value> = sample
        .processes
        .iter()
        .filter(|p| can_signal_category(p.category))
        .map(|p| {
            let cmd = if !p.command.trim().is_empty() {
                p.command.as_str()
            } else if !p.name.trim().is_empty() {
                p.name.as_str()
            } else {
                "unknown"
            };
            json!({
                "pid": p.pid,
                "startTimeMs": p.start_time_ms,
                "ppid": p.ppid,
                "pgid": option_none(),
                "status": p.status,
                "cpuPercent": p.cpu_percent,
                "rssBytes": p.resident_bytes,
                "elapsed": format_elapsed(p.run_time_ms),
                "command": cmd,
                "depth": p.depth.saturating_sub(1),
                "childPids": p.child_pids,
            })
        })
        .collect();
    let total_rss: u64 = sample
        .processes
        .iter()
        .filter(|p| can_signal_category(p.category))
        .map(|p| p.resident_bytes)
        .sum();
    let total_cpu: f64 = sample
        .processes
        .iter()
        .filter(|p| can_signal_category(p.category))
        .map(|p| p.cpu_percent)
        .sum();

    json!({
        "serverPid": std::process::id(),
        "readAt": iso_utc(sample.sampled_at_ms),
        "processCount": processes.len(),
        "totalRssBytes": total_rss,
        "totalCpuPercent": total_cpu,
        "processes": processes,
        "error": match &sample.error {
            Some(message) => option_some(json!({ "message": message })),
            None => option_none(),
        },
    })
}

pub(crate) fn signal_process(input: &Value) -> Value {
    let pid = input["pid"]
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0);
    let start_time_ms = input["startTimeMs"].as_u64().unwrap_or(0);
    let signal = input["signal"].as_str().unwrap_or("");

    if pid == 0 || !matches!(signal, "SIGINT" | "SIGKILL") {
        return json!({
            "pid": pid.max(1),
            "signal": if signal == "SIGKILL" { "SIGKILL" } else { "SIGINT" },
            "signaled": false,
            "message": option_some(Value::String("Invalid process signal request.".to_owned())),
        });
    }

    if pid == std::process::id() {
        return json!({
            "pid": pid,
            "signal": signal,
            "signaled": false,
            "message": option_some(Value::String("Refusing to signal the T3 server process.".to_owned())),
        });
    }

    let sample = capture_now();
    let Some(target) = sample
        .processes
        .iter()
        .find(|p| p.pid == pid && p.start_time_ms == start_time_ms)
    else {
        return json!({
            "pid": pid,
            "signal": signal,
            "signaled": false,
            "message": option_some(Value::String(format!("Process {pid} no longer matches the selected process identity."))),
        });
    };

    if !can_signal_category(target.category) {
        return json!({
            "pid": pid,
            "signal": signal,
            "signaled": false,
            "message": option_some(Value::String(format!("Process {pid} is not a signalable T3 backend descendant."))),
        });
    }

    match process::signal_pid(pid, signal) {
        Ok(()) => json!({
            "pid": pid,
            "signal": signal,
            "signaled": true,
            "message": option_none(),
        }),
        Err(err) => json!({
            "pid": pid,
            "signal": signal,
            "signaled": false,
            "message": option_some(Value::String(err)),
        }),
    }
}

pub(crate) fn read_resource_telemetry_snapshot_arc() -> Arc<Value> {
    Arc::clone(&latest_or_capture(1_500).snapshot_json)
}

pub(crate) fn retry_resource_telemetry() -> Value {
    let sample = capture_now();
    json!({
        "accepted": true,
        "snapshot": sample.snapshot_json.as_ref(),
    })
}

fn normalize_history_window(input: &Value) -> (u64, u64) {
    let raw_window = input["windowMs"].as_u64().unwrap_or(15 * 60_000);
    let raw_bucket = input["bucketMs"].as_u64().unwrap_or(60_000);
    let window_ms = raw_window.clamp(1_000, MAX_HISTORY_WINDOW_MS);
    let bucket_ms = raw_bucket.clamp(1_000, window_ms);
    (window_ms, bucket_ms)
}

struct HistoryComputed {
    read_at_ms: i64,
    window_ms: u64,
    bucket_ms: u64,
    retained_sample_count: usize,
    buckets: Vec<Value>,
    top_processes: Vec<ProcessSummaryRow>,
    health: Value,
    last_error: Option<String>,
}

struct ProcessSummaryRow {
    pid: u32,
    ppid: u32,
    start_time_ms: u64,
    depth: u32,
    name: String,
    command: String,
    category: &'static str,
    first_seen_ms: i64,
    last_seen_ms: i64,
    current_cpu_percent: f64,
    avg_cpu_percent: f64,
    max_cpu_percent: f64,
    cpu_time_ms: u64,
    current_rss_bytes: u64,
    peak_rss_bytes: u64,
    io_read_bytes: u64,
    io_write_bytes: u64,
    io_semantics: &'static str,
    sample_count: usize,
}

fn compute_history(input: &Value) -> HistoryComputed {
    let (window_ms, bucket_ms) = normalize_history_window(input);
    let latest = latest_or_capture(1_500);
    let read_at_ms = now_millis();
    let window_start_ms = read_at_ms - window_ms as i64;

    let (retained_sample_count, in_window): (usize, Vec<Arc<CapturedSample>>) = {
        let guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
        let retained = guard.history.len();
        let filtered = guard
            .history
            .iter()
            .filter(|s| s.sampled_at_ms >= window_start_ms && s.sampled_at_ms <= read_at_ms)
            .map(Arc::clone)
            .collect();
        (retained, filtered)
    };

    let mut buckets = Vec::new();
    let mut idx = 0usize;
    let mut started_ms = window_start_ms;
    while started_ms < read_at_ms {
        let ended_ms = (started_ms + bucket_ms as i64).min(read_at_ms);
        let is_last = ended_ms == read_at_ms;
        while idx < in_window.len() && in_window[idx].sampled_at_ms < started_ms {
            idx += 1;
        }
        let mut count = 0usize;
        let mut cpu_total = 0.0;
        let mut max_cpu = 0.0f64;
        let mut max_rss = 0u64;
        let mut max_procs = 0usize;
        let mut io_read = 0u64;
        let mut io_write = 0u64;
        while idx < in_window.len() {
            let s = &in_window[idx];
            if if is_last {
                s.sampled_at_ms > ended_ms
            } else {
                s.sampled_at_ms >= ended_ms
            } {
                break;
            }
            count += 1;
            let sample_cpu: f64 = s.processes.iter().map(|p| p.cpu_percent).sum();
            let sample_rss: u64 = s.processes.iter().map(|p| p.resident_bytes).sum();
            let sample_io_r: u64 = s.processes.iter().map(|p| p.delta_io_read_bytes).sum();
            let sample_io_w: u64 = s.processes.iter().map(|p| p.delta_io_write_bytes).sum();
            cpu_total += sample_cpu;
            max_cpu = max_cpu.max(sample_cpu);
            max_rss = max_rss.max(sample_rss);
            max_procs = max_procs.max(s.processes.len());
            io_read += sample_io_r;
            io_write += sample_io_w;
            idx += 1;
        }
        buckets.push(json!({
            "startedAt": iso_utc(started_ms),
            "endedAt": iso_utc(ended_ms),
            "avgCpuPercent": if count == 0 { 0.0 } else { cpu_total / count as f64 },
            "maxCpuPercent": if count == 0 { 0.0 } else { max_cpu },
            "maxRssBytes": max_rss,
            "ioReadBytes": io_read,
            "ioWriteBytes": io_write,
            "maxProcessCount": max_procs,
        }));
        started_ms += bucket_ms as i64;
    }

    let mut by_proc: HashMap<(u32, u64), Vec<&ProcessEntry>> = HashMap::new();
    for s in &in_window {
        for p in &s.processes {
            by_proc.entry((p.pid, p.start_time_ms)).or_default().push(p);
        }
    }

    let mut top_processes: Vec<ProcessSummaryRow> = by_proc
        .into_values()
        .filter_map(|group| {
            let first = group.first()?;
            let last = group.last()?;
            let cpu_sum: f64 = group.iter().map(|p| p.cpu_percent).sum();
            let max_cpu = group.iter().map(|p| p.cpu_percent).fold(0.0f64, f64::max);
            let cpu_time_ms: u64 = group.iter().map(|p| p.delta_cpu_time_ms).sum();
            let peak_rss = group.iter().map(|p| p.resident_bytes).max().unwrap_or(0);
            let io_read_bytes: u64 = group.iter().map(|p| p.delta_io_read_bytes).sum();
            let io_write_bytes: u64 = group.iter().map(|p| p.delta_io_write_bytes).sum();
            Some(ProcessSummaryRow {
                pid: last.pid,
                ppid: last.ppid,
                start_time_ms: last.start_time_ms,
                depth: last.depth,
                name: last.name.clone(),
                command: last.command.clone(),
                category: last.category,
                first_seen_ms: first.first_seen_ms,
                last_seen_ms: last.last_seen_ms,
                current_cpu_percent: last.cpu_percent,
                avg_cpu_percent: cpu_sum / group.len() as f64,
                max_cpu_percent: max_cpu,
                cpu_time_ms,
                current_rss_bytes: last.resident_bytes,
                peak_rss_bytes: peak_rss,
                io_read_bytes,
                io_write_bytes,
                io_semantics: last.io_semantics,
                sample_count: group.len(),
            })
        })
        .collect();

    top_processes.sort_by(|a, b| {
        b.cpu_time_ms
            .cmp(&a.cpu_time_ms)
            .then_with(|| b.peak_rss_bytes.cmp(&a.peak_rss_bytes))
    });

    HistoryComputed {
        read_at_ms,
        window_ms,
        bucket_ms,
        retained_sample_count,
        buckets,
        top_processes,
        health: health_json_parts(
            latest.sampled_at_ms,
            latest.collection_duration_micros,
            latest.scanned_count,
            latest.processes.len(),
            latest.inaccessible_count,
            latest.error.as_deref(),
        ),
        last_error: latest.error.clone(),
    }
}

pub(crate) fn read_resource_telemetry_history(input: &Value) -> Value {
    let h = compute_history(input);
    let top_processes: Vec<Value> = h
        .top_processes
        .iter()
        .map(|p| {
            json!({
                "identity": { "pid": p.pid, "startTimeMs": p.start_time_ms },
                "ppid": p.ppid,
                "depth": p.depth,
                "name": p.name,
                "command": p.command,
                "category": p.category,
                "firstSeenAt": iso_utc(p.first_seen_ms),
                "lastSeenAt": iso_utc(p.last_seen_ms),
                "currentCpuPercent": p.current_cpu_percent,
                "avgCpuPercent": p.avg_cpu_percent,
                "maxCpuPercent": p.max_cpu_percent,
                "cpuTimeMs": p.cpu_time_ms,
                "currentRssBytes": p.current_rss_bytes,
                "peakRssBytes": p.peak_rss_bytes,
                "ioReadBytes": p.io_read_bytes,
                "ioWriteBytes": p.io_write_bytes,
                "ioSemantics": p.io_semantics,
                "sampleCount": p.sample_count,
            })
        })
        .collect();

    json!({
        "readAt": iso_utc(h.read_at_ms),
        "windowMs": h.window_ms,
        "bucketMs": h.bucket_ms,
        "sampleIntervalMs": SAMPLE_INTERVAL_MS,
        "retainedSampleCount": h.retained_sample_count,
        "buckets": h.buckets,
        "topProcesses": top_processes,
        "health": h.health,
    })
}

pub(crate) fn read_process_resource_history(input: &Value) -> Value {
    let h = compute_history(input);
    let mut total_cpu_seconds = 0.0;
    let top_processes: Vec<Value> = h
        .top_processes
        .iter()
        .map(|p| {
            let cpu_secs = p.cpu_time_ms as f64 / 1_000.0;
            total_cpu_seconds += cpu_secs;
            let cmd = if !p.command.trim().is_empty() {
                p.command.as_str()
            } else if !p.name.trim().is_empty() {
                p.name.as_str()
            } else {
                "unknown"
            };
            json!({
                "processKey": format!("{}:{}", p.pid, p.start_time_ms),
                "pid": p.pid,
                "ppid": p.ppid,
                "command": cmd,
                "depth": p.depth,
                "isServerRoot": p.category == "server",
                "firstSeenAt": iso_utc(p.first_seen_ms),
                "lastSeenAt": iso_utc(p.last_seen_ms),
                "currentCpuPercent": p.current_cpu_percent,
                "avgCpuPercent": p.avg_cpu_percent,
                "maxCpuPercent": p.max_cpu_percent,
                "cpuSecondsApprox": cpu_secs,
                "currentRssBytes": p.current_rss_bytes,
                "maxRssBytes": p.peak_rss_bytes,
                "sampleCount": p.sample_count,
            })
        })
        .collect();

    let buckets: Vec<Value> = h
        .buckets
        .into_iter()
        .map(|b| {
            json!({
                "startedAt": b["startedAt"],
                "endedAt": b["endedAt"],
                "avgCpuPercent": b["avgCpuPercent"],
                "maxCpuPercent": b["maxCpuPercent"],
                "maxRssBytes": b["maxRssBytes"],
                "maxProcessCount": b["maxProcessCount"],
            })
        })
        .collect();

    json!({
        "readAt": iso_utc(h.read_at_ms),
        "windowMs": h.window_ms,
        "bucketMs": h.bucket_ms,
        "sampleIntervalMs": SAMPLE_INTERVAL_MS,
        "retainedSampleCount": h.retained_sample_count,
        "totalCpuSecondsApprox": total_cpu_seconds,
        "buckets": buckets,
        "topProcesses": top_processes,
        "error": match h.last_error {
            Some(message) => option_some(json!({
                "failureTag": "ProcessDiagnosticsQueryFailedError",
                "message": message,
            })),
            None => option_none(),
        },
    })
}

pub(crate) fn read_host_resources(state_dir: &Path) -> Value {
    let metrics = process::sample_host_metrics(state_dir);
    json!({
        "sampledAt": now_millis().max(0) as u64,
        "cpuUtilization": metrics.cpu_utilization,
        "cpuCount": metrics.cpu_count,
        "availableMemoryBytes": metrics.available_memory_bytes,
        "totalMemoryBytes": metrics.total_memory_bytes,
        "diskFreeBytes": metrics.disk_free_bytes,
        "diskTotalBytes": metrics.disk_total_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn submillisecond_cached_telemetry_and_history() {
        let _ = capture_now();
        let t0 = Instant::now();
        let snap = read_resource_telemetry_snapshot_arc();
        let cached_ns = t0.elapsed().as_nanos();
        assert_eq!(snap["health"]["native"]["status"], "healthy");

        let t1 = Instant::now();
        let hist =
            read_resource_telemetry_history(&json!({ "windowMs": 60_000, "bucketMs": 15_000 }));
        let hist_us = t1.elapsed().as_micros();
        assert!(hist["retainedSampleCount"].as_u64().unwrap() >= 1);

        let t2 = Instant::now();
        let _ = process::scan_process_tree(std::process::id()).unwrap();
        let scan_us = t2.elapsed().as_micros();

        eprintln!(
            "diag_bench cached_snapshot={}ns history={}us process_tree_scan={}us",
            cached_ns, hist_us, scan_us
        );
    }
}
