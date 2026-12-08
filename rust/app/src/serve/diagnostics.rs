use chrono::{DateTime, SecondsFormat};
use serde_json::{Value, json};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) mod process;
pub(crate) mod telemetry;
pub(crate) mod trace;

pub(crate) fn now_millis() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(i64::MAX)
}

pub(crate) fn iso_utc(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms)
        .map(|dt| dt.to_rfc3339_opts(SecondsFormat::Millis, true))
        .unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_owned())
}

pub(crate) fn option_none() -> Value {
    json!({"_id": "Option", "_tag": "None"})
}

pub(crate) fn option_some(value: Value) -> Value {
    json!({"_id": "Option", "_tag": "Some", "value": value})
}

pub(crate) fn option_from<T: Into<Value>>(value: Option<T>) -> Value {
    match value {
        Some(v) => option_some(v.into()),
        None => option_none(),
    }
}

pub(crate) fn trace_diagnostics(state_dir: &Path) -> Value {
    trace::read_trace_diagnostics(state_dir)
}

pub(crate) fn process_diagnostics() -> Value {
    telemetry::read_process_diagnostics()
}

pub(crate) fn process_resource_history(input: &Value) -> Value {
    telemetry::read_process_resource_history(input)
}

pub(crate) fn signal_process(input: &Value) -> Value {
    telemetry::signal_process(input)
}

pub(crate) fn resource_telemetry_snapshot() -> std::sync::Arc<Value> {
    telemetry::read_resource_telemetry_snapshot_arc()
}

pub(crate) fn resource_telemetry_history(input: &Value) -> Value {
    telemetry::read_resource_telemetry_history(input)
}

pub(crate) fn retry_resource_telemetry() -> Value {
    telemetry::retry_resource_telemetry()
}

pub(crate) fn host_resources(state_dir: &Path) -> Value {
    telemetry::read_host_resources(state_dir)
}
