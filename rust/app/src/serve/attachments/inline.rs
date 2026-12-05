use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};

#[path = "../../../../imagemime-rs/src/image_format.rs"]
mod image_format;

fn stable_id(thread: &str, segment: &str, message: &str, index: usize, digest: &str) -> String {
    let key = format!("{message}:{index}:{digest}");
    let hash = Sha256::digest(json!([thread, key]).to_string().as_bytes());
    let uuid = Uuid::from_bytes(hash[..16].try_into().unwrap());
    format!("{segment}-{uuid}")
}

pub(super) fn matches_message(
    path: &std::path::Path,
    size: u64,
    id: &str,
    thread: &str,
    segment: &str,
    message: &str,
) -> bool {
    let mut digest = Sha256::new();
    let Ok(file) = fs::File::open(path) else {
        return false;
    };
    if std::io::copy(&mut file.take(size + 1), &mut digest).ok() != Some(size) {
        return false;
    }
    let digest = format!("{:x}", digest.finalize());
    (0..100).any(|index| id == stable_id(thread, segment, message, index, &digest))
}

pub(in crate::serve) fn persist(dir: &Path, input: &Value) -> std::result::Result<Value, String> {
    let identifier = |key| {
        input[key]
            .as_str()
            .filter(|id| !id.trim().is_empty())
            .map(str::trim)
    };
    let thread = identifier("threadId").ok_or("Invalid thread id")?;
    let message = identifier("messageId").ok_or("Invalid message id")?;
    let items = input["attachments"]
        .as_array()
        .ok_or("Invalid attachments")?;
    let dir = dir.join("attachments");
    let mut persisted = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let name = attachment_name(item["name"].as_str().unwrap_or_default(), false, "")
            .ok_or("Invalid image name")?;
        let mime = item["mimeType"]
            .as_str()
            .map(str::trim)
            .filter(|mime| {
                mime.encode_utf16().count() <= 100
                    && mime
                        .get(..6)
                        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("image/"))
            })
            .ok_or("Invalid image MIME type")?;
        let size = item["sizeBytes"]
            .as_u64()
            .filter(|size| *size <= MAX_IMAGE_BYTES)
            .ok_or("Invalid image size")?;
        let url = item["dataUrl"]
            .as_str()
            .map(str::trim)
            .filter(|url| url.len() <= 14_000_000 && item["type"] == "image");
        let (_, encoded) = url
            .and_then(image_format::parse_data_url)
            .filter(|(kind, _)| *kind == mime.to_lowercase())
            .ok_or_else(|| format!("Attachment {name} has an invalid image payload."))?;
        let bytes = STANDARD
            .decode(encoded)
            .map_err(|_| format!("Attachment {name} is not valid base64."))?;
        if bytes.len() as u64 != size {
            return Err(format!(
                "Attachment {name} size does not match its payload."
            ));
        }
        let segment = claims::thread_segment(thread)
            .map_err(|_| "Could not allocate an attachment identifier.")?;
        let digest = format!("{:x}", Sha256::digest(&bytes));
        let id = stable_id(thread, &segment, message, index, &digest);
        let ext = image_format::mime_extension(mime)
            .map(str::to_owned)
            .unwrap_or_else(|| image_format::filename_extension(&name));
        let write = || -> std::io::Result<()> {
            fs::create_dir_all(&dir)?;
            let mut staged = tempfile::Builder::new()
                .prefix(PART_PREFIX)
                .suffix(".part")
                .tempfile_in(&dir)?;
            staged.write_all(&bytes)?;
            staged
                .into_temp_path()
                .persist(dir.join(format!("{id}{ext}")))?;
            Ok(())
        };
        write().map_err(|_| format!("Could not persist attachment {name}."))?;
        persisted
            .push(json!({"type":"image","id":id,"name":name,"mimeType":mime,"sizeBytes":size}));
    }
    Ok(json!({"attachments":persisted}))
}
