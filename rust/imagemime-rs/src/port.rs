//! The attachment data URL parser from `apps/server/src/imageMime.ts`.

#![forbid(unsafe_code)]

use serde_json::{Value, json};

pub fn infer_image_extension(input: Value) -> Result<String, String> {
    let mime_type = input
        .get("mimeType")
        .and_then(Value::as_str)
        .ok_or_else(|| "TypeError: mimeType must be a string".to_owned())?
        .to_lowercase();
    let essence = trim_js(
        mime_type
            .split_once(';')
            .map_or(&mime_type, |(base, _)| base),
    );
    // The exact aliases run first. Effect's default `tif` is outside the image allowlist.
    let extension = match (mime_type.as_str(), essence) {
        ("image/tiff", _) => Some(".tiff"),
        ("image/jpg", _) | (_, "image/jpeg") => Some(".jpg"),
        (_, "image/avif") => Some(".avif"),
        (_, "image/bmp") => Some(".bmp"),
        (_, "image/gif") => Some(".gif"),
        (_, "image/heic") => Some(".heic"),
        (_, "image/heif") => Some(".heif"),
        (_, "image/png") => Some(".png"),
        (_, "image/svg+xml") => Some(".svg"),
        (_, "image/webp") => Some(".webp"),
        _ => None,
    };
    if let Some(extension) = extension {
        return Ok(extension.to_owned());
    }

    let file_name = match input.get("fileName") {
        None | Some(Value::Null) => "",
        Some(value) if crate::js::is_undefined(value) => "",
        Some(Value::String(name)) => name,
        _ => return Err("TypeError: fileName must be a string".to_owned()),
    };
    let suffix = trim_js(file_name)
        .rsplit_once('.')
        .map(|(_, suffix)| suffix.to_ascii_lowercase());
    Ok(match suffix.as_deref() {
        Some(
            extension @ ("avif" | "bmp" | "gif" | "heic" | "heif" | "ico" | "jpeg" | "jpg" | "png"
            | "svg" | "tiff" | "webp"),
        ) => format!(".{extension}"),
        _ => ".bin".to_owned(),
    })
}

pub fn parse_base64_data_url(data_url: String) -> Result<Option<Value>, String> {
    Ok(parse(&data_url))
}

fn parse(data_url: &str) -> Option<Value> {
    let trimmed = trim_js(data_url);
    let (header, payload) = trimmed.split_once(',')?;
    if !header.get(..5)?.eq_ignore_ascii_case("data:") {
        return None;
    }
    let mut parts = header[5..]
        .split(';')
        .map(trim_js)
        .filter(|part| !part.is_empty());
    let mime_type = parts.next()?.to_lowercase();
    if !parts.next_back()?.eq_ignore_ascii_case("base64") {
        return None;
    }

    let mut base64 = String::with_capacity(payload.len());
    for byte in payload.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'=') {
            base64.push(char::from(byte));
        } else if !matches!(byte, b'\t' | b'\n' | b'\x0c' | b'\r' | b' ') {
            return None;
        }
    }
    if base64.is_empty() || !base64.len().is_multiple_of(4) {
        return None;
    }
    let unpadded = base64.trim_end_matches('=');
    if base64.len() - unpadded.len() > 2 || unpadded.contains('=') {
        return None;
    }

    Some(json!({ "mimeType": mime_type, "base64": base64 }))
}

fn trim_js(value: &str) -> &str {
    // ECMAScript String.trim includes BOM and excludes NEL (U+0085).
    value.trim_matches(|character| {
        matches!(
            character,
            '\t'..='\r' | ' ' | '\u{00a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}'
            | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}'
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_mime_and_filename_precedence() {
        for (mime_type, name, extension) in [
            ("IMAGE/TIFF", "photo.jpg", ".tiff"),
            ("image/tiff; profile=1", "photo.jpg", ".jpg"),
            (" IMAGE/PNG ; profile=1", "photo.webp", ".png"),
            ("image/vnd.microsoft.icon", "photo.ICO", ".ico"),
            ("application/octet-stream", "photo.htm", ".bin"),
        ] {
            assert_eq!(
                infer_image_extension(json!({"mimeType": mime_type, "fileName": name})).unwrap(),
                extension,
            );
        }
    }

    #[test]
    fn parses_large_payloads_and_preserves_padding_and_whitespace_rules() {
        let base64 = "ZGF0".repeat(256 * 1024) + "YQ==";
        assert_eq!(
            parse_base64_data_url(format!("\u{feff}DATA: IMAGE/PNG; ; BASE64,{base64}\n")).unwrap(),
            Some(json!({ "mimeType": "image/png", "base64": base64 })),
        );
        for payload in ["YQ=A", "====", "Y\u{a0}Q=="] {
            assert_eq!(
                parse_base64_data_url(format!("data:image/png;base64,{payload}")).unwrap(),
                None,
            );
        }
    }
}
