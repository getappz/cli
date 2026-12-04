//! Single byte-range handling for asset responses.

#![forbid(unsafe_code)]

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::{Value, json};

const MAX_SAFE_OFFSET: i128 = (1 << 53) - 1;
const FILENAME_ENCODING: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'!')
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

pub fn asset_byte_range(header: String, size: Value) -> Result<Value, String> {
    let header = trim_header(&header);
    let Some((unit, range)) = header.split_once('=') else {
        return Ok(Value::Null);
    };
    let Some((first, last)) = range.split_once('-') else {
        return Ok(Value::Null);
    };
    if !unit.eq_ignore_ascii_case("bytes")
        || (first.is_empty() && last.is_empty())
        || !first
            .bytes()
            .chain(last.bytes())
            .all(|byte| byte.is_ascii_digit())
    {
        return Ok(Value::Null);
    }

    let first = digits(first);
    let last = digits(last);
    // Compare decimal bounds before saturating so even oversized reversed ranges are ignored.
    if let (Some(first), Some(last)) = (first, last)
        && (last.len(), last) < (first.len(), first)
    {
        return Ok(Value::Null);
    }
    let size_text = size["$bigint"]
        .as_str()
        .ok_or_else(|| "TypeError: file size must be a bigint".to_owned())?;
    let size = saturating_decimal(size_text);
    let first = first.map(saturating_decimal);
    let last = last.map(saturating_decimal);
    if size == 0 || first.is_some_and(|start| start >= size) || (first.is_none() && last == Some(0))
    {
        return Ok(json!({"_tag":"Unsatisfiable"}));
    }

    let last_byte = size.saturating_sub(1);
    let (start, end) = match first {
        Some(start) => (start, last.map_or(last_byte, |end| end.min(last_byte))),
        None => (
            size.saturating_sub(last.unwrap_or_default()).max(0),
            last_byte,
        ),
    };
    if !(-MAX_SAFE_OFFSET..=MAX_SAFE_OFFSET).contains(&start)
        || !(-MAX_SAFE_OFFSET..=MAX_SAFE_OFFSET).contains(&end)
    {
        return Ok(json!({"_tag":"Unsatisfiable"}));
    }

    Ok(json!({
        "_tag": "Range",
        "offset": {"$bigint": start.to_string()},
        "bytesToRead": {"$bigint": (end - start + 1).to_string()},
        "contentRange": format!("bytes {start}-{end}/{size_text}")
    }))
}

fn digits(input: &str) -> Option<&str> {
    (!input.is_empty()).then(|| {
        let significant = input.trim_start_matches('0');
        if significant.is_empty() {
            "0"
        } else {
            significant
        }
    })
}

fn saturating_decimal(input: &str) -> i128 {
    // Only JavaScript-safe offsets reach the streamer, so overflow can saturate here.
    input.parse().unwrap_or_else(|_| {
        if input.starts_with('-') {
            i128::MIN
        } else {
            i128::MAX
        }
    })
}

pub fn download_content_disposition(file_name: String) -> String {
    let sanitized: String = file_name
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '"' | '\\') {
                '_'
            } else {
                c
            }
        })
        .collect();
    if sanitized.is_ascii() {
        return format!("attachment; filename=\"{sanitized}\"");
    }

    // JavaScript replaces each UTF-16 code unit, including both halves of a surrogate pair.
    let fallback: String = sanitized
        .encode_utf16()
        .map(|unit| {
            if (0x20..=0x7e).contains(&unit) {
                char::from(unit as u8)
            } else {
                '_'
            }
        })
        .collect();
    let encoded = utf8_percent_encode(&sanitized, FILENAME_ENCODING);
    format!("attachment; filename=\"{fallback}\"; filename*=UTF-8''{encoded}")
}

pub fn matches_static_etag(if_none_match: String, opaque_tag: String) -> bool {
    if_none_match.split(',').any(|value| {
        let candidate = trim_header(value);
        let candidate_tag = candidate
            .strip_prefix("W/")
            .or_else(|| candidate.strip_prefix("w/"))
            .unwrap_or(candidate);
        candidate == "*" || (!opaque_tag.is_empty() && candidate_tag == opaque_tag)
    })
}

fn trim_header(value: &str) -> &str {
    value.trim_matches(|c: char| c == '\u{feff}' || (c != '\u{85}' && c.is_whitespace()))
}

pub fn immutable_manifest_assets(source: String) -> Value {
    read_manifest(&source).unwrap_or(Value::Null)
}

fn read_manifest(source: &str) -> Option<Value> {
    let manifest: Value = serde_json::from_str(source).ok()?;
    let mut paths = Vec::new();
    for entry in manifest.as_object()?.values() {
        let entry = entry.as_object()?;
        paths.push(entry.get("file")?.as_str()?);
        for field in ["css", "assets"] {
            if let Some(files) = entry.get(field) {
                for file in files.as_array()? {
                    paths.push(file.as_str()?);
                }
            }
        }
    }
    paths.retain(|path| is_fingerprinted_asset(path));
    paths.sort_unstable_by(|left, right| left.encode_utf16().cmp(right.encode_utf16()));
    paths.dedup();
    Some(json!(paths))
}

fn is_fingerprinted_asset(path: &str) -> bool {
    let Some(path) = path.strip_prefix("assets/") else {
        return false;
    };
    let filename_start = path.rfind('/').map_or(0, |slash| slash + 1);
    let prefix_end = path
        .find(['\n', '\r', '\u{2028}', '\u{2029}'])
        .unwrap_or(path.len());
    let bytes = path.as_bytes();
    path.match_indices('.').any(|(dot, _)| {
        let Some(dash) = dot.checked_sub(9) else {
            return false;
        };
        dot >= filename_start
            && dot + 1 < bytes.len()
            && dash > 0
            && dash <= prefix_end
            && bytes[dash] == b'-'
            && bytes[dash + 1..dot]
                .iter()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn distinguishes_ignored_ranges_from_unsatisfiable_ranges() {
        let size = json!({"$bigint":"10"});
        assert_eq!(
            asset_byte_range("bytes=8-7".into(), size.clone()).unwrap(),
            json!(null)
        );
        assert_eq!(
            asset_byte_range("bytes=10-".into(), size.clone()).unwrap(),
            json!({"_tag":"Unsatisfiable"})
        );
        assert_eq!(
            asset_byte_range("BYTES=-3".into(), size).unwrap(),
            json!({"_tag":"Range","offset":{"$bigint":"7"},"bytesToRead":{"$bigint":"3"},"contentRange":"bytes 7-9/10"}),
        );
    }
}
