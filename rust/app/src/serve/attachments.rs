use super::*;
use axum::body::HttpBody;
use std::{
    collections::HashMap,
    future::poll_fn,
    io::Read,
    pin::Pin,
    sync::{Mutex, atomic::{AtomicI64, Ordering}},
};
use tokio::io::AsyncWriteExt;
mod claims;
pub(crate) mod delivery;
#[cfg(test)]
mod delivery_tests;
pub(crate) use claims::{ClaimedAttachments, provider_inputs, thread_segment};
pub(crate) use claims::{pending_upload_problem, thread_attachment_is_pending};
pub(crate) use claims::{ReferenceFile, reference_file};
pub(super) mod inline;
mod document_text;
pub(crate) use document_text::run as extract_document_text;
mod view;
mod assets;
pub(super) use assets::{asset_scope, create_url};
pub(super) use view::{VIEW_PREFIX, issue_reference_view, issue_view, reference_view, view};

pub(super) const UPLOAD_PREFIX: &str = "/api/attachments/upload/";
const KIND: &str = "attachment-upload";
const UPLOAD_TTL_MS: i64 = 10 * 60_000;
const PENDING_TTL_SECS: u64 = 86_400;
pub(crate) const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
pub(crate) const MAX_FILE_BYTES: u64 = 50 * 1024 * 1024;
const IMAGE_TYPES: [(&str, &str); 4] = [
    ("image/gif", "gif"),
    ("image/jpeg", "jpg"),
    ("image/png", "png"),
    ("image/webp", "webp"),
];
const PART_PREFIX: &str = "native-upload-";
pub(crate) const INVALID_UPLOAD: &str = "Invalid attachment upload metadata.";

/// Whether these first bytes belong to one of `IMAGE_TYPES`. Providers refuse a whole turn
/// over an image they cannot decode, and every later turn on the thread sends it again.
fn is_image(path: &std::path::Path) -> io::Result<bool> {
    let mut head = Vec::new();
    fs::File::open(path)?.take(12).read_to_end(&mut head)?;
    Ok([&b"\x89PNG\r\n\x1a\n"[..], b"\xff\xd8\xff", b"GIF87a", b"GIF89a"]
        .iter()
        .any(|signature| head.starts_with(signature))
        || head.starts_with(b"RIFF") && head.get(8..12) == Some(b"WEBP"))
}

fn extension(mime: &str) -> Option<&'static str> {
    IMAGE_TYPES
        .into_iter()
        .find_map(|(kind, ext)| (kind == mime).then_some(ext))
}

pub(crate) fn image_mime(ext: &str) -> Option<&'static str> {
    IMAGE_TYPES
        .into_iter()
        .find_map(|(mime, suffix)| (suffix == ext).then_some(mime))
}

fn canonical_uuid(value: &str) -> bool {
    Uuid::parse_str(value).is_ok_and(|parsed| parsed.hyphenated().to_string() == value)
}

fn valid_file_extension(ext: &str) -> bool {
    (1..=10).contains(&ext.len())
        && ext != "part"
        && ext
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

fn attachment_id(id: &str) -> Option<(&str, Option<&str>)> {
    fn segment(id: &str) -> Option<&str> {
        let (segment, uuid) = id.split_at_checked(id.len().checked_sub(37)?)?;
        (!segment.is_empty()
            && segment.len() <= 80
            && segment
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
            && uuid.strip_prefix('-').is_some_and(canonical_uuid))
        .then_some(segment)
    }
    if let Some(segment) = segment(id) {
        return Some((segment, None));
    }
    let (id, ext) = id.rsplit_once('-')?;
    valid_file_extension(ext).then_some((segment(id)?, Some(ext)))
}

fn attachment_name(name: &str, file: bool, mime: &str) -> Option<String> {
    let name = name.trim();
    if name.is_empty() || name.encode_utf16().count() > 255 {
        return None;
    }
    if file
        && mime.eq_ignore_ascii_case("image/svg+xml")
        && !name.to_ascii_lowercase().ends_with(".svg")
    {
        let name = format!("{name}.svg");
        return (name.encode_utf16().count() <= 255).then_some(name);
    }
    Some(name.into())
}

fn file_extension(name: &str) -> String {
    let name = name.rsplit(['/', '\\']).next().unwrap_or_default();
    name.rsplit_once('.')
        .filter(|(stem, _)| !stem.is_empty())
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .filter(|ext| valid_file_extension(ext))
        .unwrap_or_else(|| "bin".into())
}

pub(super) fn issue(authority: &auth::Authority, session: &str, input: &Value) -> Option<Value> {
    let file = match input.get("type") {
        None => false,
        Some(kind) if kind == "image" => false,
        Some(kind) if kind == "file" => true,
        _ => return None,
    };
    let mime = input["mimeType"].as_str()?.trim();
    let name = attachment_name(input["name"].as_str()?, file, mime)?;
    let size = input["sizeBytes"].as_u64()?;
    let (ext, limit) = if file {
        if mime.is_empty() || mime.encode_utf16().count() > 100 {
            return None;
        }
        (file_extension(&name), MAX_FILE_BYTES)
    } else {
        (extension(mime)?.into(), MAX_IMAGE_BYTES)
    };
    if !(1..=limit).contains(&size) {
        return None;
    }
    let now = auth::millis();
    sweep(&authority.dir().join("attachments"), now);
    let exp = now + UPLOAD_TTL_MS;
    let mut id = format!("pending-{}", Uuid::new_v4());
    if file {
        id.push('-');
        id.push_str(&ext);
    }
    let token = authority.sign(&json!({"v":1,"kind":KIND,"sid":session,"iat":now,"exp":exp,
        "id":id,"ext":ext,"size":size}));
    Some(json!({"attachmentId":id,"relativeUrl":format!("{UPLOAD_PREFIX}{token}"),"expiresAt":exp}))
}

fn sweep(dir: &Path, now: i64) {
    static NEXT_SWEEP: AtomicI64 = AtomicI64::new(0);
    if NEXT_SWEEP
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
            (now >= next).then_some(now + 15 * 60_000)
        })
        .is_err()
    {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some((id, ext)) = name.to_str().and_then(|name| name.rsplit_once('.')) else {
            continue;
        };
        let pending = match attachment_id(id) {
            Some(("pending", Some(suffix))) => ext == suffix,
            Some(("pending", None)) => image_mime(ext).is_some(),
            _ => false,
        };
        let max_age = if pending {
            Duration::from_secs(PENDING_TTL_SECS)
        } else if ext == "part" && id.starts_with(PART_PREFIX) {
            Duration::from_secs(3_600)
        } else {
            continue;
        };
        if entry
            .metadata()
            .and_then(|info| info.modified())
            .and_then(|time| time.elapsed().map_err(io::Error::other))
            .is_ok_and(|age| age > max_age)
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// The stored file of a pending upload; `None` when `id` does not name one.
pub(crate) fn pending_upload_file(dir: &Path, id: &str) -> Option<Option<PathBuf>> {
    let Some(("pending", suffix)) = attachment_id(id) else {
        return None;
    };
    let dir = dir.join("attachments");
    let extensions: Vec<&str> = match suffix {
        Some(ext) => vec![ext],
        None => IMAGE_TYPES.iter().map(|(_, ext)| *ext).collect(),
    };
    Some(
        extensions
            .into_iter()
            .map(|ext| dir.join(format!("{id}.{ext}")))
            .find(|path| path.is_file()),
    )
}

pub(super) fn delete(authority: &auth::Authority, input: &Value) {
    if let Some(id) = input["attachmentId"].as_str().map(str::trim) {
        delete_pending(authority.dir(), id);
    }
}

pub(crate) fn delete_pending(dir: &Path, id: &str) {
    if attachment_segment(id) == Some("pending") {
        let _ = delete_stored(dir, id);
    }
}

/// The thread segment of a well-formed attachment id.
pub(crate) fn attachment_segment(id: &str) -> Option<&str> {
    attachment_id(id).map(|(segment, _)| segment)
}

/// Removes an attachment's stored file and its extracted text.
pub(crate) fn delete_stored(dir: &Path, id: &str) -> std::io::Result<()> {
    let Some((_, suffix)) = attachment_id(id) else {
        return Ok(());
    };
    let dir = dir.join("attachments");
    // An image id carries no extension, so each stored image type is tried.
    let extensions: Vec<&str> = match suffix {
        Some(ext) => vec![ext],
        None => IMAGE_TYPES.iter().map(|(_, ext)| *ext).collect(),
    };
    let mut result = Ok(());
    for ext in extensions {
        for name in [format!("{id}.{ext}"), format!("{id}.{ext}.txt")] {
            if let Err(error) = fs::remove_file(dir.join(name))
                && error.kind() != std::io::ErrorKind::NotFound
            {
                result = Err(error);
            }
        }
    }
    result
}

#[derive(PartialEq, Eq)]
enum UploadOwner {
    Thread(String),
    Session(String),
}

struct OwnedUpload {
    owner: UploadOwner,
    discard_until: i64,
}

#[derive(Default)]
pub(super) struct McpUploads(Mutex<HashMap<String, OwnedUpload>>);

pub(crate) fn mcp_call(
    authority: &auth::Authority,
    principal: &auth::McpPrincipal,
    prepare: bool,
    input: &Value,
    origin: Option<&str>,
) -> std::result::Result<Value, String> {
    let owner = match &principal.thread_id {
        Some(thread) => UploadOwner::Thread(thread.clone()),
        None => UploadOwner::Session(principal.session_id.clone()),
    };
    let mut uploads = authority
        .mcp_uploads
        .0
        .lock()
        .map_err(|_| "Pending uploads are unavailable.")?;
    let now = auth::millis();
    uploads.retain(|_, upload| upload.discard_until > now);
    if prepare {
        let mut result = issue(authority, &principal.session_id, &input["upload"])
            .ok_or(INVALID_UPLOAD)?;
        uploads.insert(
            result["attachmentId"].as_str().expect("issued attachment ID").into(),
            OwnedUpload {
                owner,
                // A pending file may arrive just before its signed URL expires.
                discard_until: result["expiresAt"].as_i64().expect("issued expiry")
                    + PENDING_TTL_SECS as i64 * 1000,
            },
        );
        if let Some(origin) = origin {
            let relative = result["relativeUrl"].as_str().expect("issued relative URL");
            result["uploadUrl"] = json!(format!("{origin}{relative}"));
        }
        return Ok(result);
    }
    let id = input["attachmentId"].as_str().map(str::trim)
        .filter(|id| !id.is_empty() && id.encode_utf16().count() <= 256)
        .ok_or("Invalid attachment ID.")?;
    if !uploads.get(id).is_some_and(|upload| upload.owner == owner) {
        return Err("Only the caller that prepared a pending upload can discard it.".into());
    }
    // Claiming copies to a thread-owned ID. Delete only the original pending path.
    delete(authority, input);
    uploads.remove(id);
    Ok(json!({}))
}

pub(super) async fn receive(authority: Arc<auth::Authority>, request: Request) -> Response {
    let (parts, mut body) = request.into_parts();
    let status = match receive_status(authority, &parts, &mut body).await {
        Ok(status) => status,
        Err(status) => {
            // Read what the client is still sending before answering: closing a socket
            // with unread bytes resets it, and the client then never sees this status.
            let mut drained = 0;
            while drained <= MAX_FILE_BYTES {
                match poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await {
                    Some(Ok(frame)) => {
                        drained += frame.data_ref().map_or(0, |bytes| bytes.len() as u64)
                    }
                    _ => break,
                }
            }
            status
        }
    };
    (status, [(header::CACHE_CONTROL, "no-store")]).into_response()
}

async fn receive_status(
    authority: Arc<auth::Authority>,
    request: &axum::http::request::Parts,
    body: &mut axum::body::Body,
) -> std::result::Result<StatusCode, StatusCode> {
    use StatusCode as Status;

    let token = request
        .uri
        .path()
        .strip_prefix(UPLOAD_PREFIX)
        .filter(|token| token.len() <= 4096)
        .ok_or(Status::NOT_FOUND)?;
    let claims = authority
        .verify(token, KIND)
        .map_err(|_| Status::NOT_FOUND)?;
    let session = claims["sid"].as_str().ok_or(Status::NOT_FOUND)?.to_owned();
    let id = claims["id"].as_str().ok_or(Status::NOT_FOUND)?;
    let Some(("pending", suffix)) = attachment_id(id) else {
        return Err(Status::NOT_FOUND);
    };
    let ext = claims["ext"].as_str().ok_or(Status::NOT_FOUND)?;
    let limit = match suffix {
        Some(suffix) if suffix == ext => MAX_FILE_BYTES,
        None if image_mime(ext).is_some() => MAX_IMAGE_BYTES,
        _ => return Err(Status::NOT_FOUND),
    };
    let size = claims["size"]
        .as_u64()
        .filter(|size| (1..=limit).contains(size))
        .ok_or(Status::NOT_FOUND)?;
    let exp = claims["exp"].as_i64().ok_or(Status::NOT_FOUND)?;
    // A file upload carries its extension in the id; an image upload does not.
    let image = suffix.is_none();
    if request
        .headers
        .get(header::CONTENT_LENGTH)
        .is_some_and(|value| value.to_str().ok().and_then(|s| s.parse::<u64>().ok()) != Some(size))
    {
        return Err(Status::BAD_REQUEST);
    }
    let dir = authority.dir().join("attachments");
    let target = dir.join(format!("{id}.{ext}"));
    let a = authority.clone();
    let sid = session.clone();
    let (file, part) = tokio::task::spawn_blocking(move || {
        if !a.has_scope(&sid, OPERATE_SCOPE) {
            return Err(Status::NOT_FOUND);
        }
        fs::create_dir_all(&dir).map_err(|_| Status::INTERNAL_SERVER_ERROR)?;
        tempfile::Builder::new()
            .prefix(PART_PREFIX)
            .suffix(".part")
            .tempfile_in(dir)
            .map(tempfile::NamedTempFile::into_parts)
            .map_err(|_| Status::INTERNAL_SERVER_ERROR)
    })
    .await
    .map_err(|_| Status::INTERNAL_SERVER_ERROR)??;

    let mut file = tokio::fs::File::from_std(file);
    let mut digest = Sha256::new();
    let mut received = 0;
    while let Some(frame) = poll_fn(|cx| Pin::new(&mut *body).poll_frame(cx)).await {
        if let Ok(bytes) = frame.map_err(|_| Status::BAD_REQUEST)?.into_data() {
            received += bytes.len() as u64;
            if received > size {
                return Err(Status::BAD_REQUEST);
            }
            digest.update(&bytes);
            file.write_all(&bytes)
                .await
                .map_err(|_| Status::INTERNAL_SERVER_ERROR)?;
        }
    }
    if received != size {
        return Err(Status::BAD_REQUEST);
    }
    file.flush()
        .await
        .map_err(|_| Status::INTERNAL_SERVER_ERROR)?;
    drop(file);

    tokio::task::spawn_blocking(move || {
        if exp <= auth::millis() || !authority.has_scope(&session, OPERATE_SCOPE) {
            return Err(Status::NOT_FOUND);
        }
        if image && !is_image(&part).map_err(|_| Status::INTERNAL_SERVER_ERROR)? {
            return Err(Status::BAD_REQUEST);
        }
        match part.persist_noclobber(&target) {
            Ok(()) => Ok(Status::NO_CONTENT),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                let existing = fs::symlink_metadata(&target).map_err(|_| Status::CONFLICT)?;
                if !existing.is_file() || existing.len() != size {
                    return Err(Status::CONFLICT);
                }
                let mut file = fs::File::open(&target)
                    .map_err(|_| Status::CONFLICT)?
                    .take(size + 1);
                let mut hash = Sha256::new();
                io::copy(&mut file, &mut hash).map_err(|_| Status::CONFLICT)?;
                if hash.finalize() == digest.finalize() {
                    Ok(Status::NO_CONTENT)
                } else {
                    Err(Status::CONFLICT)
                }
            }
            Err(_) => Err(Status::INTERNAL_SERVER_ERROR),
        }
    })
    .await
    .map_err(|_| Status::INTERNAL_SERVER_ERROR)?
}
