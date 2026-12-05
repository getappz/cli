//! The attachment data URL parser from `apps/server/src/imageMime.ts`.

#![forbid(unsafe_code)]

use serde_json::{Value, json};

#[path = "image_format.rs"]
mod image_format;

pub fn infer_image_extension(input: Value) -> Result<String, String> {
    let mime_type = input
        .get("mimeType")
        .and_then(Value::as_str)
        .ok_or_else(|| "TypeError: mimeType must be a string".to_owned())?;
    if let Some(extension) = image_format::mime_extension(mime_type) {
        return Ok(extension.to_owned());
    }

    let file_name = match input.get("fileName") {
        None | Some(Value::Null) => "",
        Some(value) if crate::js::is_undefined(value) => "",
        Some(Value::String(name)) => name,
        _ => return Err("TypeError: fileName must be a string".to_owned()),
    };
    Ok(image_format::filename_extension(file_name))
}

pub fn parse_base64_data_url(data_url: String) -> Result<Option<Value>, String> {
    Ok(image_format::parse_data_url(&data_url)
        .map(|(mime_type, base64)| json!({ "mimeType": mime_type, "base64": base64 })))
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
