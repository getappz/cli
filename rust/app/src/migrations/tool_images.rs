use rusqlite::{
    Transaction,
    types::{FromSql, ToSql},
};
use serde_json::Value;

const PAGE_SIZE: usize = 200;
const MAX_PREVIEW_IMAGES: usize = 8;
const MAX_IMAGE_BASE64: usize = (10_usize * 1024 * 1024).div_ceil(3) * 4;

pub(super) fn apply(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    rewrite(
        tx,
        String::new(),
        "SELECT turn_item_id FROM orchestration_v2_projection_turn_items
         WHERE turn_item_id > ?1 AND type = 'dynamic_tool'
           AND instr(payload_json, 'image') > 0 AND json_valid(payload_json)
         ORDER BY turn_item_id LIMIT ?2",
        "SELECT payload_json FROM orchestration_v2_projection_turn_items WHERE turn_item_id = ?1",
        "UPDATE orchestration_v2_projection_turn_items SET payload_json = ?2 WHERE turn_item_id = ?1",
    )?;
    rewrite(
        tx, 0_i64,
        "SELECT sequence FROM orchestration_events
         WHERE sequence > ?1 AND application_event_version = 2 AND aggregate_kind = 'thread'
           AND event_type = 'turn-item.updated' AND instr(payload_json, 'image') > 0
           AND CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.type') = 'dynamic_tool' ELSE 0 END
         ORDER BY sequence LIMIT ?2",
        "SELECT payload_json FROM orchestration_events WHERE sequence = ?1",
        "UPDATE orchestration_events SET payload_json = ?2 WHERE sequence = ?1",
    )
}

fn rewrite<K: FromSql + ToSql>(
    tx: &Transaction<'_>,
    mut after: K,
    select: &str,
    read: &str,
    update: &str,
) -> rusqlite::Result<()> {
    let mut keys = tx.prepare(select)?;
    let mut read = tx.prepare(read)?;
    let mut update = tx.prepare(update)?;
    loop {
        // The page holds only keys because individual tool outputs can be large.
        let mut page: Vec<K> = keys
            .query_map(rusqlite::params![after, PAGE_SIZE as i64], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for key in &page {
            let payload: String = read.query_row([key], |row| row.get(0))?;
            // Preserve stored data that exceeds the JSON parser's limits.
            if let Ok(mut item) = serde_json::from_str::<Value>(&payload)
                && strip_item(&mut item)
            {
                update.execute(rusqlite::params![key, item.to_string()])?;
            }
        }
        if page.len() < PAGE_SIZE {
            return Ok(());
        }
        after = page.pop().expect("full migration page");
    }
}

fn strip_item(item: &mut Value) -> bool {
    if item["type"] != "dynamic_tool" {
        return false;
    }
    let mut previews = if item["viewedImagePath"].as_str().is_some_and(viewed_image) {
        0
    } else {
        MAX_PREVIEW_IMAGES
    };
    item.get_mut("output")
        .is_some_and(|output| strip(output, None, 0, Layout::Output, &mut previews))
}

pub(crate) fn viewed_image(path: &str) -> bool {
    let path =
        path.trim_matches(|ch: char| ch == '\u{feff}' || (ch.is_whitespace() && ch != '\u{85}'));
    if path.encode_utf16().count() > 4096 || path.contains(['\r', '\n']) {
        return false;
    }
    if let Some((scheme, _)) = path.split_once("://")
        && !scheme.eq_ignore_ascii_case("file")
        && scheme
            .as_bytes()
            .split_first()
            .is_some_and(|(first, rest)| {
                first.is_ascii_alphabetic()
                    && rest
                        .iter()
                        .all(|ch| ch.is_ascii_alphanumeric() || b"+.-".contains(ch))
            })
    {
        return false;
    }
    path.rsplit_once('.').is_some_and(|(_, extension)| {
        matches!(
            extension.to_ascii_lowercase().as_str(),
            "avif"
                | "bmp"
                | "gif"
                | "ico"
                | "heic"
                | "heif"
                | "jpeg"
                | "jpg"
                | "png"
                | "svg"
                | "tif"
                | "tiff"
                | "webp"
        )
    })
}

/// Node's `stripUnservedToolOutputImageBytes` for a new tool result.
pub(crate) fn strip_output_images(output: &mut Value) {
    strip(output, None, 0, Layout::Output, &mut { MAX_PREVIEW_IMAGES });
}

/// Whether Node's `toolOutputImages` finds a renderable image.
pub(crate) fn has_output_image(output: &Value) -> bool {
    let blocks = output.as_array().or_else(|| output["content"].as_array());
    blocks.map_or_else(
        || served_image(output).is_some(),
        |blocks| blocks.iter().any(|block| served_image(block).is_some()),
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Layout {
    Output,
    Blocks,
    Block,
    Nested,
}

fn served_image(value: &Value) -> Option<Option<&str>> {
    if value["type"] != "image" {
        return None;
    }
    let (mime, data) = if let Some(source) = value
        .get("source")
        .filter(|source| source.is_object() || source.is_array())
    {
        if source["type"] != "base64" {
            return None;
        }
        (&source["media_type"], &source["data"])
    } else {
        (&value["mimeType"], &value["data"])
    };
    matches!(
        mime.as_str()?.to_ascii_lowercase().as_str(),
        "image/gif" | "image/jpeg" | "image/png" | "image/webp"
    )
    .then(|| data.as_str())
}

fn image_mime(value: &Value) -> bool {
    value
        .as_str()
        .and_then(|mime| mime.get(..6))
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("image/"))
}

fn decoded_length(value: &Value) -> Option<usize> {
    let encoded = value.as_str()?;
    let body = encoded.trim_end_matches('=');
    (encoded.len() >= 64
        && encoded.len() - body.len() <= 2
        && body
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || b"+/_-".contains(&ch)))
    .then(|| body.len() * 3 / 4)
}

fn strip(
    value: &mut Value,
    key: Option<&str>,
    depth: usize,
    mut layout: Layout,
    previews: &mut usize,
) -> bool {
    if depth > 32 {
        return false;
    }
    if layout == Layout::Output {
        if value.is_array() {
            layout = Layout::Blocks;
        } else if !value["content"].is_array() {
            layout = Layout::Block;
        }
    }
    if layout == Layout::Block
        && *previews > 0
        && let Some(data) = served_image(value)
    {
        *previews -= 1;
        if data.is_none_or(|data| data.encode_utf16().count() <= MAX_IMAGE_BASE64) {
            return false;
        }
    }
    let mut changed = false;
    match value {
        Value::Array(items) => {
            let child_layout = if layout == Layout::Blocks {
                Layout::Block
            } else {
                Layout::Nested
            };
            for item in items {
                changed |= strip(item, None, depth + 1, child_layout, previews);
            }
        }
        Value::Object(record) => {
            let kind = record.get("type");
            let image = kind.is_some_and(|kind| kind == "image")
                || key == Some("image")
                || (["mimeType", "mime_type", "media_type", "type"]
                    .iter()
                    .any(|key| record.get(*key).is_some_and(image_mime))
                    && kind.is_none_or(|kind| kind == "base64" || image_mime(kind)));
            let mut removed = None;
            record.retain(|key, entry| {
                if image
                    && matches!(key.as_str(), "data" | "blob" | "base64")
                    && let Some(size) = decoded_length(entry)
                {
                    removed = Some(size);
                    return false;
                }
                let child_layout = if layout == Layout::Output && key == "content" {
                    Layout::Blocks
                } else {
                    Layout::Nested
                };
                changed |= strip(entry, Some(key), depth + 1, child_layout, previews);
                true
            });
            if let Some(size) = removed {
                record.insert("sizeBytes".into(), size.into());
                changed = true;
            }
        }
        _ => {}
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn keeps_the_first_eight_renderable_images_and_leaves_text_untouched() {
        let data = "A".repeat(64);
        let preview = json!({"type": "image", "mimeType": "IMAGE/PNG", "data": data});
        let text = json!({"type": "text", "text": data});
        let mut blocks = vec![preview.clone(); 9];
        blocks.insert(0, text.clone());
        let mut item = json!({"type":"dynamic_tool", "viewedImagePath":"https://example.invalid/shot.png",
            "output":{"content": blocks}});
        assert!(strip_item(&mut item));
        let content = item["output"]["content"].as_array().unwrap();
        assert_eq!(content[0], text);
        assert!(content[1..9].iter().all(|value| value == &preview));
        assert_eq!(
            content[9],
            json!({"type":"image", "mimeType":"IMAGE/PNG", "sizeBytes":48})
        );
        assert!(!strip_item(&mut item));
    }
}
