//! Node's `WireProjection.ts` for work items: thread snapshots withhold command and tool output
//! (`outputOmitted`) and file diffs, and `orchestration.getTurnItem` returns them bounded.
use super::{Connection, OptionalExtension, Result, Value};

const MAX_DETAIL_STRING_BYTES: usize = 32_768;
const MAX_DYNAMIC_VALUE_BYTES: usize = 16_384;
const MAX_ON_DEMAND_BYTES: usize = 256 * 1024;
const TRUNCATION_MARKER: &str = "\n… output truncated for transport";

fn truncate(value: &str, max: usize) -> String {
    if value.len() <= max {
        return value.to_owned();
    }
    let mut end = max.saturating_sub(TRUNCATION_MARKER.len());
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{TRUNCATION_MARKER}", &value[..end])
}

fn has_value(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::String(text) => !text.trim().is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
        _ => true,
    }
}

fn bound(value: &Value, max: usize) -> Value {
    match value {
        Value::String(text) => truncate(text, max).into(),
        _ => {
            let json = value.to_string();
            if json.len() <= max { value.clone() } else { truncate(&json, max).into() }
        }
    }
}

pub(super) fn item(mut item: Value) -> Value {
    let Some(fields) = item.as_object_mut() else { return item };
    match fields.get("type").and_then(Value::as_str) {
        Some("command_execution") => {
            let output = fields.remove("output");
            if fields.get("exitCode").and_then(Value::as_i64).is_some_and(|code| code != 0) {
                fields.insert("outputIndicatesFailure".into(), true.into());
            }
            if output.as_ref().and_then(Value::as_str).is_some_and(|text| !text.trim().is_empty()) {
                fields.insert("outputOmitted".into(), true.into());
            }
        }
        Some("file_change") => {
            let diff = fields.remove("diffStr");
            fields.remove("oldStr");
            fields.remove("newStr");
            if fields.get("status").and_then(Value::as_str) == Some("failed")
                && let Some(diff) = diff.as_ref().and_then(Value::as_str).filter(|d| !d.trim().is_empty())
            {
                fields.insert("diffStr".into(), truncate(diff, MAX_DETAIL_STRING_BYTES).into());
            }
        }
        Some("dynamic_tool") => {
            let output = fields.remove("output").unwrap_or(Value::Null);
            if let Some(input) = fields.get_mut("input") {
                *input = bound(input, MAX_DYNAMIC_VALUE_BYTES);
            }
            if has_value(&output) {
                fields.insert("outputOmitted".into(), true.into());
            }
        }
        _ => {}
    }
    item
}

pub(super) fn items(items: Vec<Value>) -> Vec<Value> {
    items.into_iter().map(item).collect()
}

fn detail(mut item: Value) -> Value {
    let Some(fields) = item.as_object_mut() else { return item };
    match fields.get("type").and_then(Value::as_str) {
        Some("command_execution" | "dynamic_tool") => {
            for key in ["input", "output"] {
                if let Some(value) = fields.get_mut(key) {
                    *value = bound(value, MAX_ON_DEMAND_BYTES);
                }
            }
            item
        }
        Some("file_change") => {
            let mut projected = self::item(item.clone());
            for key in ["diffStr", "oldStr", "newStr"] {
                if let Some(text) = item[key].as_str()
                    && (key == "diffStr" || item["diffStr"].as_str().is_none_or(|d| d.trim().is_empty()))
                {
                    projected[key] = truncate(text, MAX_ON_DEMAND_BYTES).into();
                }
            }
            projected
        }
        _ => item,
    }
}

/// `orchestration.getTurnItem`: one item of a thread with its bounded body, or null.
pub(crate) fn get(db: &Connection, thread: &str, id: &str) -> Result<Value> {
    // A deleted thread is missing here too, as it is for its projection.
    db.query_row("SELECT 1 FROM orchestration_v2_projection_threads WHERE thread_id=?1 AND deleted_at IS NULL",
        [thread], |_| Ok(()))?;
    let raw: Option<String> = db.query_row(
        "SELECT json_set(payload_json,'$.id',turn_item_id,'$.ordinal',ordinal) FROM orchestration_v2_projection_turn_items
         WHERE thread_id=?1 AND turn_item_id=?2",
        [thread, id], |row| row.get(0)).optional()?;
    Ok(serde_json::json!({"item": raw.map(|raw| serde_json::from_str(&raw).map(detail)).transpose()?}))
}
