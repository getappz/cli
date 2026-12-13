//! Node's `WireProjection.ts` for work items: thread snapshots withhold command and tool output
//! (`outputOmitted`) and file diffs, and `orchestration.getTurnItem` returns them bounded.
use super::Value;

#[path = "tool_output.rs"]
mod tool_metadata;
pub(in crate::serve) use tool_metadata::calls_t3_tool;
pub(crate) use tool_metadata::{compact, tool_attachment};

const MAX_DETAIL_STRING_BYTES: usize = 32_768;
const MAX_DYNAMIC_VALUE_BYTES: usize = 16_384;
const MAX_ON_DEMAND_BYTES: usize = 256 * 1024;
const TRUNCATION_MARKER: &str = "\n\u{2026} output truncated for transport";

pub(crate) fn truncate(value: &str, max: usize) -> String {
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
            if json.len() <= max {
                value.clone()
            } else {
                truncate(&json, max).into()
            }
        }
    }
}

pub(super) fn cap_checkpoint(value: &mut Value) {
    if value.get("filesTotal").is_some() {
        return;
    }
    let Some(files) = value.get_mut("files").and_then(Value::as_array_mut) else {
        return;
    };
    if files.len() <= 200 {
        return;
    }
    let count = files.len();
    let (additions, deletions) = files.iter().fold((0_u64, 0_u64), |(a, d), file| {
        (
            a.saturating_add(file["additions"].as_u64().unwrap_or(0)),
            d.saturating_add(file["deletions"].as_u64().unwrap_or(0)),
        )
    });
    files.truncate(200);
    value["filesTotal"] =
        serde_json::json!({"count":count,"additions":additions,"deletions":deletions});
}

pub(super) fn cap_handoff(value: &mut Value) {
    if let Some(fields) = value.as_object_mut() {
        fields.remove("history");
        fields.remove("delivery");
        fields.insert("summaryText".into(), "".into());
    }
}

fn truncate_fields(fields: &mut serde_json::Map<String, Value>, keys: &[&str], max: usize) {
    for key in keys {
        if let Some(value) = fields.get_mut(*key)
            && let Some(text) = value.as_str()
        {
            *value = truncate(text, max).into();
        }
    }
}

pub(super) fn item(mut item: Value) -> Value {
    let Some(fields) = item.as_object_mut() else {
        return item;
    };
    match fields.get("type").and_then(Value::as_str) {
        Some("checkpoint") => cap_checkpoint(&mut item),
        Some("handoff") => {
            fields.remove("summary");
        }
        Some("subagent") => {
            fields.entry("progress").or_insert(Value::Null);
            truncate_fields(
                fields,
                &["prompt", "progress", "result"],
                MAX_DETAIL_STRING_BYTES,
            );
        }
        Some("notification")
            if fields
                .get("source")
                .is_some_and(|source| source["kind"] == "command") =>
        {
            if let Some(detail) = fields.get("detail").and_then(Value::as_str)
                && detail.len() > MAX_DETAIL_STRING_BYTES
            {
                let detail = truncate(detail, MAX_DETAIL_STRING_BYTES);
                fields.insert("detail".into(), detail.into());
                fields.insert("detailTruncated".into(), true.into());
            }
        }
        Some("command_execution") => {
            let output = fields.remove("output");
            if tool_metadata::command_failed(fields, output.as_ref()) {
                fields.insert("outputIndicatesFailure".into(), true.into());
            }
            if output
                .as_ref()
                .and_then(Value::as_str)
                .is_some_and(|text| !text.trim().is_empty())
            {
                fields.insert("outputOmitted".into(), true.into());
            }
        }
        Some("file_change") => {
            let diff = fields.remove("diffStr");
            fields.remove("oldStr");
            fields.remove("newStr");
            if fields.get("status").and_then(Value::as_str) == Some("failed")
                && let Some(diff) = diff
                    .as_ref()
                    .and_then(Value::as_str)
                    .filter(|d| !d.trim().is_empty())
            {
                fields.insert(
                    "diffStr".into(),
                    truncate(diff, MAX_DETAIL_STRING_BYTES).into(),
                );
            }
        }
        Some("dynamic_tool") => {
            let output = fields.remove("output").unwrap_or(Value::Null);
            if let Some(input) = fields.get_mut("input")
                && input.to_string().len() > MAX_DYNAMIC_VALUE_BYTES
            {
                let text = input
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| input.to_string());
                let mut summary = String::new();
                let mut pending_space = false;
                let mut length = 0;
                let mut ellipsis_boundary = 0;
                for ch in text
                    .trim_start()
                    .split('\n')
                    .next()
                    .unwrap_or_default()
                    .chars()
                {
                    if ch.is_whitespace() {
                        pending_space = true;
                        continue;
                    }
                    if pending_space {
                        summary.push(' ');
                        length += 1;
                        pending_space = false;
                    }
                    summary.push(ch);
                    length += ch.len_utf16();
                    if length <= 159 {
                        ellipsis_boundary = summary.len();
                    } else if length > 160 {
                        break;
                    }
                }
                if summary.is_empty() {
                    summary = "Large tool output".into();
                } else if length > 160 {
                    summary = format!("{}\u{2026}", summary[..ellipsis_boundary].trim_end());
                }
                *input = serde_json::json!({"summary":summary,"truncated":true});
            }
            let omitted = has_value(&output);
            if let Some(output) =
                tool_metadata::compact(output, fields.get("toolName").and_then(Value::as_str))
            {
                fields.insert("output".into(), output);
            }
            if omitted {
                fields.insert("outputOmitted".into(), true.into());
            }
        }
        _ => {}
    }
    item
}

pub(super) fn provider_session_defaults(value: &mut Value) {
    if let Some(fields) = value.as_object_mut() {
        fields
            .entry("extensionStatuses")
            .or_insert_with(|| serde_json::json!([]));
    }
}

pub(super) fn provider_thread_defaults(value: &mut Value) {
    if let Some(fields) = value.as_object_mut() {
        fields
            .entry("pendingBackgroundTasks")
            .or_insert_with(|| serde_json::json!([]));
        for key in ["contextUsage", "nativeMetadata", "goal"] {
            fields.entry(key).or_insert(Value::Null);
        }
    }
}

pub(super) fn items(items: Vec<Value>) -> Vec<Value> {
    items.into_iter().map(item).collect()
}

fn tool_output(mut output: Value) -> Value {
    if let Some(app) = tool_metadata::app_reference(&output["t3McpApp"])
        && let Some(result) = output.get_mut("result").map(Value::take)
    {
        let bounded = bound(&result, MAX_ON_DEMAND_BYTES);
        let result = if bounded == result {
            result
        } else {
            bound_tool_result(result)
        };
        return serde_json::json!({"t3McpApp":app,"result":result});
    }
    bound_tool_result(output)
}

fn bound_tool_result(mut output: Value) -> Value {
    let mut images = Vec::new();
    let mut omit_image = |block: &mut Value| {
        if block["type"] != "image" {
            return;
        }
        let (mime, data) = if block["source"].is_object() {
            if block["source"]["type"] != "base64" {
                return;
            }
            (&block["source"]["media_type"], &block["source"]["data"])
        } else {
            (&block["mimeType"], &block["data"])
        };
        let Some(mime) = mime.as_str().map(str::to_ascii_lowercase).filter(|mime| {
            matches!(
                mime.as_str(),
                "image/gif" | "image/jpeg" | "image/png" | "image/webp"
            )
        }) else {
            return;
        };
        let marker = serde_json::json!({"type":"image","mimeType":mime});
        if images.len() < 8 {
            images.push(marker.clone());
        }
        if data.is_string() {
            *block = marker;
        }
    };
    if let Some(content) = output.as_array_mut() {
        content.iter_mut().for_each(&mut omit_image);
    } else if let Some(content) = output.get_mut("content").and_then(Value::as_array_mut) {
        content.iter_mut().for_each(&mut omit_image);
    } else {
        omit_image(&mut output);
    }
    let bounded = bound(&output, MAX_ON_DEMAND_BYTES);
    if !images.is_empty() && bounded.is_string() && !output.is_string() {
        images.insert(0, serde_json::json!({"type":"text","text":bounded}));
        images.into()
    } else {
        bounded
    }
}

pub(super) fn detail(mut item: Value) -> Value {
    let Some(fields) = item.as_object_mut() else {
        return item;
    };
    match fields.get("type").and_then(Value::as_str) {
        Some("handoff") => self::item(item),
        Some("subagent") => {
            fields.entry("progress").or_insert(Value::Null);
            truncate_fields(
                fields,
                &["prompt", "progress", "result"],
                MAX_ON_DEMAND_BYTES,
            );
            item
        }
        Some("notification")
            if fields
                .get("source")
                .is_some_and(|source| source["kind"] == "command") =>
        {
            truncate_fields(fields, &["detail"], MAX_ON_DEMAND_BYTES);
            item
        }
        Some("dynamic_tool") => {
            if let Some(value) = fields.get_mut("input") {
                *value = bound(value, MAX_ON_DEMAND_BYTES);
            }
            if let Some(value) = fields.get_mut("output") {
                *value = tool_output(std::mem::take(value));
            }
            item
        }
        Some("command_execution") => {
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
                    && (key == "diffStr"
                        || item["diffStr"].as_str().is_none_or(|d| d.trim().is_empty()))
                {
                    projected[key] = truncate(text, MAX_ON_DEMAND_BYTES).into();
                }
            }
            projected
        }
        _ => item,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn compacts_nested_thread_read_results_without_emitting_the_transcript() {
        let output = json!({
            "structuredContent":{"thread":{"threadId":"one","title":" A thread ","link":"link"},
                "items":[{"text":"full transcript"}]},
            "content":[{"type":"text","text":"duplicated transcript"}],
        });
        let projected = item(
            json!({"type":"dynamic_tool","toolName":"t3-code-direct \u{b7} t3_thread_read","input":{},"output":output}),
        );
        assert_eq!(
            projected["output"],
            json!({"thread":{"threadId":"one","title":"A thread","link":"link"}})
        );
        assert_eq!(projected["outputOmitted"], true);
    }

    #[test]
    fn detail_replaces_inline_raster_image_data_with_a_marker() {
        let projected = detail(json!({
            "type":"dynamic_tool","input":null,"output":{"content":[{
                "type":"image","source":{"type":"base64","media_type":"IMAGE/PNG","data":"AAAA"},
            }]}
        }));
        assert_eq!(
            projected["output"]["content"],
            json!([{"type":"image","mimeType":"image/png"}])
        );
    }

    #[test]
    fn bounded_tool_text_uses_the_node_truncation_markers() {
        let clipped = truncate(&"\u{e9}".repeat(32), 47);
        assert_eq!(
            clipped,
            format!(
                "{}\n\u{2026} output truncated for transport",
                "\u{e9}".repeat(6)
            )
        );

        for (first_line, expected) in [
            ("x".repeat(160), "x".repeat(160)),
            ("x".repeat(161), format!("{}\u{2026}", "x".repeat(159))),
            (
                format!("{}\u{1f9ea}!", "x".repeat(158)),
                format!("{}\u{2026}", "x".repeat(158)),
            ),
        ] {
            let output = item(json!({
                "type":"dynamic_tool", "input":format!("{first_line}\n{}", "x".repeat(16_384)),
            }));
            assert_eq!(
                output["input"],
                json!({"summary":expected,"truncated":true})
            );
        }
    }

    #[test]
    fn detects_failure_text_when_command_exit_code_is_unavailable() {
        let command =
            json!({"type":"command_execution","input":"missing","output":"Command not found"});
        let projected = item(command.clone());
        assert_eq!(projected["outputIndicatesFailure"], true);
        assert_eq!(projected["outputOmitted"], true);
        assert!(projected.get("output").is_none());
        for exit_code in [json!(0), json!(0.0)] {
            let mut succeeded = command.clone();
            succeeded["exitCode"] = exit_code;
            assert!(item(succeeded).get("outputIndicatesFailure").is_none());
        }
    }
}
