#![forbid(unsafe_code)]

pub(super) fn mime_extension(mime_type: &str) -> Option<&'static str> {
    let mime_type = mime_type.to_lowercase();
    let essence = trim_js(
        mime_type
            .split_once(';')
            .map_or(&mime_type, |(base, _)| base),
    );
    // The exact aliases run first. Effect's default `tif` is outside the image allowlist.
    match (mime_type.as_str(), essence) {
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
    }
}

pub(super) fn filename_extension(file_name: &str) -> String {
    let suffix = trim_js(file_name)
        .rsplit_once('.')
        .map(|(_, suffix)| suffix.to_ascii_lowercase());
    match suffix.as_deref() {
        Some(
            extension @ ("avif" | "bmp" | "gif" | "heic" | "heif" | "ico" | "jpeg" | "jpg" | "png"
            | "svg" | "tiff" | "webp"),
        ) => format!(".{extension}"),
        _ => ".bin".to_owned(),
    }
}

pub(super) fn parse_data_url(data_url: &str) -> Option<(String, String)> {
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
    Some((mime_type, base64))
}

fn trim_js(value: &str) -> &str {
    // ECMAScript String.trim includes BOM and excludes NEL (U+0085).
    value.trim_matches(|character| {
        matches!(character, '\t'..='\r' | ' ' | '\u{00a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}'
            | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
    })
}
