use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
pub const PILL_RADIUS: &str = "9999px";
pub fn normalize_radius(input: &str) -> String {
    let raw = input.trim();
    if raw.is_empty() || raw.contains('%') {
        return raw.into();
    }
    let parts: Vec<_> = raw
        .split_whitespace()
        .map(|p| {
            if designflare_model::normalize::parse_float(p).is_some_and(|n| n >= 9999.0) {
                PILL_RADIUS
            } else {
                p
            }
        })
        .collect();
    if parts.iter().all(|p| *p == PILL_RADIUS) {
        PILL_RADIUS.into()
    } else {
        parts.join(" ")
    }
}
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RadiusValue {
    pub value: String,
    #[serde(default)]
    pub count: u64,
    #[serde(default)]
    pub elements: Vec<String>,
    #[serde(default)]
    pub confidence: String,
    #[serde(default)]
    pub numeric_value: f64,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}
pub fn normalize_radius_values(values: &[RadiusValue]) -> Vec<RadiusValue> {
    let mut merged: Vec<RadiusValue> = vec![];
    for entry in values {
        let value = normalize_radius(&entry.value);
        if let Some(found) = merged.iter_mut().find(|e| e.value == value) {
            // Counts beyond the integer representation remain high confidence instead of wrapping.
            found.count = found.count.saturating_add(entry.count);
            for context in &entry.elements {
                if !found.elements.contains(context) {
                    found.elements.push(context.clone());
                }
            }
        } else {
            let mut first = entry.clone();
            first.value = value;
            first.numeric_value =
                designflare_model::normalize::parse_float(&first.value).unwrap_or(0.0);
            first.elements.clear();
            for context in &entry.elements {
                if !first.elements.contains(context) {
                    first.elements.push(context.clone());
                }
            }
            merged.push(first);
        }
    }
    for entry in &mut merged {
        entry.elements.truncate(5);
        entry.confidence = if entry.count > 10 {
            "high"
        } else if entry.count > 3 {
            "medium"
        } else {
            "low"
        }
        .into();
    }
    merged.sort_by(|a, b| {
        a.value
            .contains('%')
            .cmp(&b.value.contains('%'))
            .then_with(|| {
                a.numeric_value
                    .partial_cmp(&b.numeric_value)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });
    merged
}
