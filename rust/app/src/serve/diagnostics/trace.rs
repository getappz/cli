use super::{iso_utc, now_millis, option_from, option_none, option_some};
use serde::Deserialize;
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::env;
use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};

const DEFAULT_SLOW_SPAN_THRESHOLD_MS: u64 = 1_000;
const DEFAULT_TRACE_MAX_FILES: usize = 10;
const TOP_LIMIT: usize = 10;
const RECENT_LIMIT: usize = 20;
const READ_BUFFER_BYTES: usize = 256 * 1024;

const STREAMING_RPC_METHODS: &[&str] = &[
    "orchestration.subscribeShell",
    "orchestration.subscribeThread",
    "orchestration.subscribeProjectRuns",
    "subscribeServerConfig",
    "subscribeServerLifecycle",
    "subscribeAuthAccess",
    "subscribeResourceTelemetry",
    "cloud.installRelayClient",
    "workflows.counts",
    "workflows.stream",
    "subscribeProjectClones",
];

fn is_streaming_rpc(method: Option<&str>) -> bool {
    method.is_some_and(|m| STREAMING_RPC_METHODS.contains(&m))
}

pub(crate) fn to_rotated_trace_paths(trace_file_path: &Path, max_files: usize) -> Vec<PathBuf> {
    let base = trace_file_path.to_string_lossy();
    let mut paths: Vec<PathBuf> = (0..max_files)
        .map(|index| PathBuf::from(format!("{base}.{}", max_files - index)))
        .collect();
    paths.push(trace_file_path.to_path_buf());
    paths
}

fn non_empty<'a>(value: Option<&'a Cow<'a, str>>) -> Option<&'a str> {
    value.map(Cow::as_ref).filter(|s| !s.trim().is_empty())
}

fn unix_nano_to_millis(value: Option<&str>) -> Option<i64> {
    let text = value.filter(|s| !s.trim().is_empty())?;
    if let Ok(nanos) = text.parse::<i128>() {
        return i64::try_from(nanos / 1_000_000).ok();
    }
    let float = text.parse::<f64>().ok()?;
    if !float.is_finite() {
        return None;
    }
    let millis = (float / 1e6).trunc();
    if millis.abs() > 8.64e15 {
        return None;
    }
    Some(millis as i64)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawSpan<'a> {
    #[serde(borrow)]
    name: Option<Cow<'a, str>>,
    #[serde(borrow)]
    trace_id: Option<Cow<'a, str>>,
    #[serde(borrow)]
    span_id: Option<Cow<'a, str>>,
    duration_ms: Option<f64>,
    #[serde(borrow)]
    start_time_unix_nano: Option<Cow<'a, str>>,
    #[serde(borrow)]
    end_time_unix_nano: Option<Cow<'a, str>>,
    #[serde(borrow)]
    exit: Option<RawExit<'a>>,
    #[serde(borrow)]
    status: Option<RawStatus<'a>>,
    #[serde(borrow)]
    attributes: Option<RawSpanAttributes<'a>>,
    #[serde(borrow)]
    events: Option<Vec<RawEvent<'a>>>,
}

#[derive(Deserialize)]
struct RawExit<'a> {
    #[serde(rename = "_tag", borrow)]
    tag: Option<Cow<'a, str>>,
    #[serde(borrow)]
    cause: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct RawStatus<'a> {
    #[serde(borrow)]
    code: Option<Cow<'a, str>>,
    #[serde(borrow)]
    message: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct RawSpanAttributes<'a> {
    #[serde(rename = "effect.fiber.interrupted")]
    interrupted: Option<bool>,
    #[serde(rename = "rpc.method", borrow)]
    rpc_method: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawEvent<'a> {
    #[serde(borrow)]
    name: Option<Cow<'a, str>>,
    #[serde(borrow)]
    time_unix_nano: Option<Cow<'a, str>>,
    #[serde(borrow)]
    attributes: Option<RawEventAttributes<'a>>,
}

#[derive(Deserialize)]
struct RawEventAttributes<'a> {
    #[serde(rename = "effect.logLevel", borrow)]
    log_level: Option<Cow<'a, str>>,
}

#[derive(Clone)]
struct SpanSummaryAcc {
    count: u64,
    failure_count: u64,
    total_duration_ms: f64,
    max_duration_ms: f64,
}

#[derive(Clone)]
struct FailureSummaryAcc {
    name: String,
    cause: String,
    count: u64,
    last_seen_ms: i64,
    trace_id: String,
    span_id: String,
}

#[derive(Clone)]
struct RecentFailureAcc {
    name: String,
    cause: String,
    duration_ms: f64,
    ended_ms: i64,
    trace_id: String,
    span_id: String,
}

#[derive(Clone)]
struct SpanOccurrenceAcc {
    name: String,
    duration_ms: f64,
    ended_ms: i64,
    trace_id: String,
    span_id: String,
}

#[derive(Clone)]
struct LogEventAcc {
    span_name: String,
    level: String,
    message: String,
    seen_ms: i64,
    trace_id: String,
    span_id: String,
}

pub(crate) struct TraceAggregator {
    slow_span_threshold_ms: u64,
    parse_error_count: u64,
    record_count: u64,
    failure_count: u64,
    interruption_count: u64,
    slow_span_count: u64,
    first_span_ms: Option<i64>,
    last_span_ms: Option<i64>,
    spans_by_name: HashMap<String, SpanSummaryAcc>,
    failures_by_key: HashMap<(String, String), FailureSummaryAcc>,
    latest_failures: Vec<RecentFailureAcc>,
    slowest_spans: Vec<SpanOccurrenceAcc>,
    latest_logs: Vec<LogEventAcc>,
    log_level_counts: BTreeMap<String, u64>,
}

impl TraceAggregator {
    pub(crate) fn new(slow_span_threshold_ms: u64) -> Self {
        Self {
            slow_span_threshold_ms,
            parse_error_count: 0,
            record_count: 0,
            failure_count: 0,
            interruption_count: 0,
            slow_span_count: 0,
            first_span_ms: None,
            last_span_ms: None,
            spans_by_name: HashMap::new(),
            failures_by_key: HashMap::new(),
            latest_failures: Vec::with_capacity(RECENT_LIMIT),
            slowest_spans: Vec::with_capacity(TOP_LIMIT),
            latest_logs: Vec::with_capacity(RECENT_LIMIT),
            log_level_counts: BTreeMap::new(),
        }
    }

    pub(crate) fn add_line(&mut self, line: &str) {
        if line.trim().is_empty() {
            return;
        }
        let Ok(parsed) = serde_json::from_str::<RawSpan<'_>>(line) else {
            self.parse_error_count += 1;
            return;
        };

        let name = non_empty(parsed.name.as_ref());
        let trace_id = non_empty(parsed.trace_id.as_ref());
        let span_id = non_empty(parsed.span_id.as_ref());
        let duration_ms = parsed.duration_ms.filter(|d| d.is_finite());
        let ended_ms = unix_nano_to_millis(non_empty(parsed.end_time_unix_nano.as_ref()));
        let started_ms = unix_nano_to_millis(non_empty(parsed.start_time_unix_nano.as_ref()));

        let (Some(name), Some(trace_id), Some(span_id), Some(duration_ms), Some(ended_ms)) =
            (name, trace_id, span_id, duration_ms, ended_ms)
        else {
            self.parse_error_count += 1;
            return;
        };

        self.record_count += 1;
        if let Some(started) = started_ms {
            self.first_span_ms = Some(self.first_span_ms.map_or(started, |f| f.min(started)));
        }
        self.last_span_ms = Some(self.last_span_ms.map_or(ended_ms, |l| l.max(ended_ms)));

        let exit_tag = parsed.exit.as_ref().and_then(|e| non_empty(e.tag.as_ref()));
        let status_code = parsed.status.as_ref().and_then(|s| s.code.as_deref());
        let status_message = parsed
            .status
            .as_ref()
            .and_then(|s| non_empty(s.message.as_ref()));

        let is_failure = exit_tag == Some("Failure") || status_code == Some("2");
        let is_interrupted = exit_tag == Some("Interrupted")
            || parsed.attributes.as_ref().and_then(|a| a.interrupted) == Some(true)
            || (status_code == Some("1") && status_message == Some("Interrupted"));

        if is_failure {
            self.failure_count += 1;
        }
        if is_interrupted {
            self.interruption_count += 1;
        }

        if let Some(summary) = self.spans_by_name.get_mut(name) {
            summary.count += 1;
            summary.total_duration_ms += duration_ms;
            if duration_ms > summary.max_duration_ms {
                summary.max_duration_ms = duration_ms;
            }
            if is_failure {
                summary.failure_count += 1;
            }
        } else {
            self.spans_by_name.insert(
                name.to_owned(),
                SpanSummaryAcc {
                    count: 1,
                    failure_count: u64::from(is_failure),
                    total_duration_ms: duration_ms,
                    max_duration_ms: duration_ms,
                },
            );
        }

        let rpc_method = parsed
            .attributes
            .as_ref()
            .and_then(|a| non_empty(a.rpc_method.as_ref()));
        let is_closed_subscription = is_interrupted && is_streaming_rpc(rpc_method);
        if !is_closed_subscription {
            if duration_ms >= self.slow_span_threshold_ms as f64 {
                self.slow_span_count += 1;
            }
            if self.slowest_spans.len() < TOP_LIMIT
                || duration_ms > self.slowest_spans[self.slowest_spans.len() - 1].duration_ms
            {
                insert_bounded(
                    &mut self.slowest_spans,
                    SpanOccurrenceAcc {
                        name: name.to_owned(),
                        duration_ms,
                        ended_ms,
                        trace_id: trace_id.to_owned(),
                        span_id: span_id.to_owned(),
                    },
                    TOP_LIMIT,
                    |a, b| b.duration_ms.total_cmp(&a.duration_ms),
                );
            }
        }

        if is_failure {
            let cause = if exit_tag == Some("Failure") {
                parsed
                    .exit
                    .as_ref()
                    .and_then(|e| non_empty(e.cause.as_ref()))
                    .map(str::trim)
                    .unwrap_or("Failure")
            } else {
                status_message.map(str::trim).unwrap_or("Failure")
            };

            if self.latest_failures.len() < RECENT_LIMIT
                || ended_ms > self.latest_failures[self.latest_failures.len() - 1].ended_ms
            {
                insert_bounded(
                    &mut self.latest_failures,
                    RecentFailureAcc {
                        name: name.to_owned(),
                        cause: cause.to_owned(),
                        duration_ms,
                        ended_ms,
                        trace_id: trace_id.to_owned(),
                        span_id: span_id.to_owned(),
                    },
                    RECENT_LIMIT,
                    |a, b| b.ended_ms.cmp(&a.ended_ms),
                );
            }

            let key = (name.to_owned(), cause.to_owned());
            self.failures_by_key
                .entry(key)
                .and_modify(|existing| {
                    existing.count += 1;
                    if ended_ms > existing.last_seen_ms {
                        existing.last_seen_ms = ended_ms;
                        existing.trace_id = trace_id.to_owned();
                        existing.span_id = span_id.to_owned();
                    }
                })
                .or_insert_with(|| FailureSummaryAcc {
                    name: name.to_owned(),
                    cause: cause.to_owned(),
                    count: 1,
                    last_seen_ms: ended_ms,
                    trace_id: trace_id.to_owned(),
                    span_id: span_id.to_owned(),
                });
        }

        if let Some(events) = parsed.events {
            for ev in events {
                let Some(level) = ev
                    .attributes
                    .as_ref()
                    .and_then(|a| non_empty(a.log_level.as_ref()))
                else {
                    continue;
                };
                if let Some(count) = self.log_level_counts.get_mut(level) {
                    *count += 1;
                } else {
                    self.log_level_counts.insert(level.to_owned(), 1);
                }
                if !(level.eq_ignore_ascii_case("warning")
                    || level.eq_ignore_ascii_case("warn")
                    || level.eq_ignore_ascii_case("error")
                    || level.eq_ignore_ascii_case("fatal"))
                {
                    continue;
                }
                let seen_ms =
                    unix_nano_to_millis(non_empty(ev.time_unix_nano.as_ref())).unwrap_or(ended_ms);
                if self.latest_logs.len() < RECENT_LIMIT
                    || seen_ms > self.latest_logs[self.latest_logs.len() - 1].seen_ms
                {
                    let message = non_empty(ev.name.as_ref())
                        .map(str::trim)
                        .unwrap_or("Log event");
                    insert_bounded(
                        &mut self.latest_logs,
                        LogEventAcc {
                            span_name: name.to_owned(),
                            level: level.to_owned(),
                            message: message.to_owned(),
                            seen_ms,
                            trace_id: trace_id.to_owned(),
                            span_id: span_id.to_owned(),
                        },
                        RECENT_LIMIT,
                        |a, b| b.seen_ms.cmp(&a.seen_ms),
                    );
                }
            }
        }
    }

    pub(crate) fn finish(
        self,
        trace_file_path: &Path,
        scanned_paths: &[PathBuf],
        read_at_ms: i64,
        partial_failure: bool,
        error: Option<(&str, &str)>,
    ) -> Value {
        let mut top_spans: Vec<_> = self.spans_by_name.into_iter().collect();
        top_spans.sort_by(|a, b| {
            b.1.count
                .cmp(&a.1.count)
                .then_with(|| b.1.max_duration_ms.total_cmp(&a.1.max_duration_ms))
        });
        top_spans.truncate(TOP_LIMIT);

        let mut common_failures: Vec<_> = self.failures_by_key.into_values().collect();
        common_failures.sort_by(|a, b| {
            b.count
                .cmp(&a.count)
                .then_with(|| b.last_seen_ms.cmp(&a.last_seen_ms))
        });
        common_failures.truncate(TOP_LIMIT);

        json!({
            "traceFilePath": trace_file_path.to_string_lossy(),
            "scannedFilePaths": scanned_paths.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>(),
            "readAt": iso_utc(read_at_ms),
            "recordCount": self.record_count,
            "parseErrorCount": self.parse_error_count,
            "firstSpanAt": option_from(self.first_span_ms.map(iso_utc)),
            "lastSpanAt": option_from(self.last_span_ms.map(iso_utc)),
            "failureCount": self.failure_count,
            "interruptionCount": self.interruption_count,
            "slowSpanThresholdMs": self.slow_span_threshold_ms,
            "slowSpanCount": self.slow_span_count,
            "logLevelCounts": self.log_level_counts,
            "topSpansByCount": top_spans.into_iter().map(|(name, s)| json!({
                "name": name,
                "count": s.count,
                "failureCount": s.failure_count,
                "totalDurationMs": s.total_duration_ms,
                "averageDurationMs": if s.count > 0 { s.total_duration_ms / s.count as f64 } else { 0.0 },
                "maxDurationMs": s.max_duration_ms,
            })).collect::<Vec<_>>(),
            "slowestSpans": self.slowest_spans.into_iter().map(|s| json!({
                "name": s.name,
                "durationMs": s.duration_ms,
                "endedAt": iso_utc(s.ended_ms),
                "traceId": s.trace_id,
                "spanId": s.span_id,
            })).collect::<Vec<_>>(),
            "commonFailures": common_failures.into_iter().map(|f| json!({
                "name": f.name,
                "cause": f.cause,
                "count": f.count,
                "lastSeenAt": iso_utc(f.last_seen_ms),
                "traceId": f.trace_id,
                "spanId": f.span_id,
            })).collect::<Vec<_>>(),
            "latestFailures": self.latest_failures.into_iter().map(|f| json!({
                "name": f.name,
                "cause": f.cause,
                "durationMs": f.duration_ms,
                "endedAt": iso_utc(f.ended_ms),
                "traceId": f.trace_id,
                "spanId": f.span_id,
            })).collect::<Vec<_>>(),
            "latestWarningAndErrorLogs": self.latest_logs.into_iter().map(|l| json!({
                "spanName": l.span_name,
                "level": l.level,
                "message": l.message,
                "seenAt": iso_utc(l.seen_ms),
                "traceId": l.trace_id,
                "spanId": l.span_id,
            })).collect::<Vec<_>>(),
            "partialFailure": if partial_failure { option_some(Value::Bool(true)) } else { option_none() },
            "error": match error {
                Some((kind, message)) => option_some(json!({ "kind": kind, "message": message })),
                None => option_none(),
            },
        })
    }
}

fn insert_bounded<T, F>(items: &mut Vec<T>, item: T, limit: usize, cmp: F)
where
    F: Fn(&T, &T) -> std::cmp::Ordering,
{
    items.push(item);
    items.sort_by(cmp);
    if items.len() > limit {
        items.truncate(limit);
    }
}

pub(crate) fn read_trace_diagnostics(state_dir: &Path) -> Value {
    let trace_file_path = env::var_os("T3CODE_SERVER_TRACE_PATH")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| state_dir.join("logs").join("server.trace.ndjson"));
    let max_files = env::var("T3CODE_TRACE_MAX_FILES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(DEFAULT_TRACE_MAX_FILES);

    let read_at_ms = now_millis();
    let paths = to_rotated_trace_paths(&trace_file_path, max_files);
    let mut agg = TraceAggregator::new(DEFAULT_SLOW_SPAN_THRESHOLD_MS);
    let mut found_file = false;
    let mut read_failure_message: Option<String> = None;
    let mut line = String::with_capacity(4096);

    for path in &paths {
        match File::open(path) {
            Ok(file) => {
                found_file = true;
                let mut reader = BufReader::with_capacity(READ_BUFFER_BYTES, file);
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) => break,
                        Ok(_) => agg.add_line(&line),
                        Err(err) => {
                            if read_failure_message.is_none() {
                                read_failure_message = Some(format!(
                                    "Failed to read local trace file '{}': {err}",
                                    path.display()
                                ));
                            }
                            break;
                        }
                    }
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(_) => {
                if read_failure_message.is_none() {
                    read_failure_message = Some(format!(
                        "Failed to read local trace file '{}'.",
                        path.display()
                    ));
                }
            }
        }
    }

    if !found_file {
        let empty = TraceAggregator::new(DEFAULT_SLOW_SPAN_THRESHOLD_MS);
        let err = match read_failure_message.as_deref() {
            Some(msg) => ("trace-file-read-failed", msg),
            None => ("trace-file-not-found", "No local trace files were found."),
        };
        return empty.finish(&trace_file_path, &paths, read_at_ms, false, Some(err));
    }

    let partial = read_failure_message.is_some();
    let err = read_failure_message
        .as_deref()
        .map(|msg| ("trace-file-read-failed", msg));
    agg.finish(&trace_file_path, &paths, read_at_ms, partial, err)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ns(ms: i64) -> String {
        (i128::from(ms) * 1_000_000).to_string()
    }

    #[test]
    fn aggregates_spans_failures_and_logs() {
        let mut agg = TraceAggregator::new(1_000);
        agg.add_line(
            &json!({
                "name": "rpc.ok",
                "traceId": "t1",
                "spanId": "s1",
                "startTimeUnixNano": ns(1_000),
                "endTimeUnixNano": ns(1_050),
                "durationMs": 50.0,
                "exit": { "_tag": "Success" },
                "events": [{
                    "name": "Slow query",
                    "timeUnixNano": ns(1_020),
                    "attributes": { "effect.logLevel": "Warning" }
                }]
            })
            .to_string(),
        );
        agg.add_line(
            &json!({
                "name": "rpc.fail",
                "traceId": "t2",
                "spanId": "s2",
                "startTimeUnixNano": ns(2_000),
                "endTimeUnixNano": ns(3_500),
                "durationMs": 1_500.0,
                "exit": { "_tag": "Failure", "cause": "boom" },
                "events": []
            })
            .to_string(),
        );
        agg.add_line(
            &json!({
                "name": "subscribeResourceTelemetry",
                "traceId": "t3",
                "spanId": "s3",
                "startTimeUnixNano": ns(1_000),
                "endTimeUnixNano": ns(91_000),
                "durationMs": 90_000.0,
                "attributes": { "rpc.method": "subscribeResourceTelemetry" },
                "exit": { "_tag": "Interrupted" }
            })
            .to_string(),
        );

        let result = agg.finish(
            Path::new("/tmp/server.trace.ndjson"),
            &[],
            100_000,
            false,
            None,
        );
        assert_eq!(result["recordCount"], 3);
        assert_eq!(result["failureCount"], 1);
        assert_eq!(result["interruptionCount"], 1);
        assert_eq!(result["slowSpanCount"], 1);
        assert_eq!(result["slowestSpans"][0]["name"], "rpc.fail");
        assert_eq!(result["commonFailures"][0]["cause"], "boom");
        assert_eq!(result["latestWarningAndErrorLogs"][0]["level"], "Warning");
        assert_eq!(result["error"]["_tag"], "None");
    }
}
