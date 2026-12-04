//! Bridge verification for the approval card formatter in `src/state/threadRequests.ts`.
#![forbid(unsafe_code)]

#[path = "display.rs"]
pub mod display;

use crate::js;
use display::{Limit, Part, with_limit};
use serde_json::{Value, json};

fn number(value: Option<&Value>) -> f64 {
    let Some(value) = value else {
        return f64::NAN;
    };
    js::as_number(value).unwrap_or_else(|| match value {
        Value::Null => 0.0,
        Value::Bool(value) => f64::from(u8::from(*value)),
        Value::String(value) if value.trim().is_empty() => 0.0,
        Value::String(value) => value.trim().parse().unwrap_or(f64::NAN),
        _ => f64::NAN,
    })
}

fn named_runs(value: Option<&Value>) -> usize {
    value
        .and_then(js::as_number)
        .filter(|count| count.is_finite() && *count >= 0.0 && count.fract() == 0.0)
        .map_or(usize::MAX, |count| count as usize)
}

fn parts(value: Vec<Part>) -> Vec<Value> {
    value
        .into_iter()
        .map(|part| {
            if part.named {
                json!({ "text": part.text, "named": true })
            } else {
                json!({ "text": part.text })
            }
        })
        .collect()
}

pub fn approval_text_parts(text: String, limit: Option<Value>) -> Result<Value, String> {
    let limit = match limit.as_ref() {
        None => Limit::default(),
        Some(value) if js::is_undefined(value) => Limit::default(),
        Some(value) => Limit {
            length: number(value.get("length")),
            named_runs: named_runs(value.get("namedRuns")),
            tail_length: number(value.get("tailLength")),
            tail_named_runs: named_runs(value.get("tailNamedRuns")),
        },
    };
    let (scan, shown_length, length, hidden) = with_limit(&text, limit);
    let hidden_length = if hidden.fract() == 0.0 {
        json!(scan.hidden_length)
    } else {
        js::number(hidden)
    };
    Ok(json!({
        "parts": parts(scan.parts),
        "tail": parts(scan.tail),
        "shownLength": shown_length,
        "hiddenLength": hidden_length,
        "length": length,
    }))
}
