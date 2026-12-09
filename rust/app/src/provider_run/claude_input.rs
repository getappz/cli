use crate::serve::attachments::{MAX_IMAGE_BYTES, image_mime};
use base64::{engine::general_purpose::STANDARD, write::EncoderWriter};
use serde_json::json;
use std::{
    fs::File,
    io::{self, BufRead, BufReader, Read, Write},
    path::PathBuf,
};

// Match the TypeScript Claude adapter's encoded attachment ceiling.
const MAX_INPUT_BYTES: u64 = 28 * 1024 * 1024;

pub(crate) fn check_image_budget(
    prompt: &str,
    sizes: impl IntoIterator<Item = u64>,
) -> Result<usize, String> {
    let mut total = serde_json::to_string(prompt)
        .map_err(|err| err.to_string())?
        .len() as u64
        + 128;
    for size in sizes {
        if !(1..=MAX_IMAGE_BYTES).contains(&size) {
            return Err("Invalid Claude image size".into());
        }
        total += 4 * size.div_ceil(3) + 128;
        if total > MAX_INPUT_BYTES {
            return Err("Claude image input exceeds 28 MiB after encoding".into());
        }
    }
    Ok(total as usize)
}

pub(super) fn detected_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    }
}

pub(crate) fn encode(prompt: &str, paths: &[PathBuf]) -> Result<Vec<u8>, String> {
    let read_error = |err| format!("Claude image read: {err}");
    let images = paths
        .iter()
        .map(|path| {
            let mime = path
                .extension()
                .and_then(|ext| ext.to_str())
                .and_then(image_mime)
                .ok_or("Unsupported Claude image type")?;
            let file = File::open(path).map_err(read_error)?;
            let size = file.metadata().map_err(read_error)?.len();
            Ok((file, size, mime))
        })
        .collect::<Result<Vec<_>, String>>()?;
    let capacity = check_image_budget(prompt, images.iter().map(|(_, size, _)| *size))?;
    let mut frame = Vec::with_capacity(capacity);
    frame.extend_from_slice(br#"{"type":"user","message":{"role":"user","content":["#);
    for (index, (file, size, declared_mime)) in images.into_iter().enumerate() {
        let mut reader = BufReader::new(file);
        let mime = detected_mime(reader.fill_buf().map_err(read_error)?).unwrap_or(declared_mime);
        if index != 0 {
            frame.push(b',');
        }
        write!(
            frame,
            r#"{{"type":"image","source":{{"type":"base64","media_type":"{mime}","data":""#
        )
        .map_err(|err| err.to_string())?;
        let mut encoder = EncoderWriter::new(&mut frame, &STANDARD);
        let copied = io::copy(&mut reader.take(size + 1), &mut encoder).map_err(read_error)?;
        encoder.finish().map_err(read_error)?;
        if copied != size {
            return Err("Claude image size changed before the turn started".into());
        }
        drop(encoder);
        frame.extend_from_slice(br#""}}"#);
    }
    if !prompt.trim().is_empty() {
        frame.push(b',');
        serde_json::to_writer(&mut frame, &json!({"type":"text","text":prompt}))
            .map_err(|err| err.to_string())?;
    }
    frame.extend_from_slice(b"]},\"parent_tool_use_id\":null}\n");
    Ok(frame)
}
