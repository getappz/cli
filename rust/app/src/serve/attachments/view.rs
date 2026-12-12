use super::*;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};

pub(in crate::serve) const VIEW_PREFIX: &str = "/api/assets/";
const IMAGE_VIEW: &str = "attachment-image-view";
const FILE_VIEW: &str = "attachment-file-view";
const REFERENCE_VIEW: &str = "attachment-project-reference-view";
const HTML_MIME: &str = "text/html; charset=utf-8";
const SVG_MIME: &str = "image/svg+xml";

pub(in crate::serve) fn issue_reference_view(
    authority: &auth::Authority,
    sid: &str,
    path: &str,
) -> Value {
    let now = auth::millis();
    let exp = now + 120_000;
    let token = authority
        .sign(&json!({"v":1,"kind":REFERENCE_VIEW,"sid":sid,"iat":now,"exp":exp,"path":path}));
    json!({"downloadPath":path,"relativeUrl":format!("{path}?access={token}"),"expiresAt":exp})
}

pub(in crate::serve) async fn reference_view(
    authority: Arc<auth::Authority>,
    request: Request,
) -> Response {
    let path = request.uri().path().to_owned();
    let ticket = request
        .uri()
        .query()
        .and_then(|q| q.strip_prefix("access="))
        .filter(|t| t.len() <= 4096)
        .map(str::to_owned);
    let bearer = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_owned);
    let file = tokio::task::spawn_blocking(move || {
        let allowed = match (bearer, ticket) {
            (Some(token), None) => authority.bearer(&token).ok().is_some_and(|grant| {
                grant["permissions"]
                    .as_array()
                    .is_some_and(|scopes| scopes.iter().any(|s| s == READ_SCOPE))
            }),
            (None, Some(token)) => {
                authority
                    .verify(&token, REFERENCE_VIEW)
                    .ok()
                    .is_some_and(|claims| {
                        claims["path"] == path
                            && claims["sid"]
                                .as_str()
                                .is_some_and(|sid| authority.has_scope(sid, READ_SCOPE))
                    })
            }
            _ => false,
        };
        if !allowed {
            return None;
        }
        let db = shell::open(authority.dir()).ok()?;
        let tx = db.unchecked_transaction().ok()?;
        crate::project_coordination::references::download(authority.dir(), &tx, &path)
    })
    .await
    .ok()
    .flatten();
    let Some(file) = file else {
        return (StatusCode::NOT_FOUND, [(header::CACHE_CONTROL, "no-store")]).into_response();
    };
    let label = utf8_percent_encode(&file.name, NON_ALPHANUMERIC);
    let Ok(disposition) = format!("attachment; filename*=UTF-8''{label}").parse() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    serve_file(file.path, "application/octet-stream", disposition, request).await
}

pub(super) fn file_delivery(ext: &str, requested: &str) -> (&'static str, &'static str) {
    if requested != "inline" {
        return ("application/octet-stream", "attachment");
    }
    // Only passive formats, and documents that `serve_file` sandboxes, may be served inline.
    // The client cannot supply the response MIME type.
    let mime = match ext {
        "html" | "htm" => HTML_MIME,
        "svg" => SVG_MIME,
        "pdf" => "application/pdf",
        "txt" | "log" | "md" | "markdown" | "json" | "jsonl" | "csv" | "tsv" | "yaml" | "yml"
        | "toml" => "text/plain; charset=utf-8",
        "avi" => "video/x-msvideo",
        "m4v" | "mp4" => "video/mp4",
        "mkv" => "video/x-matroska",
        "mov" => "video/quicktime",
        "ogv" => "video/ogg",
        "webm" => "video/webm",
        "aac" => "audio/aac",
        "aiff" => "audio/aiff",
        "flac" => "audio/flac",
        "m4a" => "audio/mp4",
        "mp3" => "audio/mpeg",
        "oga" | "ogg" | "opus" => "audio/ogg",
        "wav" => "audio/wav",
        "weba" => "audio/webm",
        "avif" => "image/avif",
        "bmp" => "image/bmp",
        "heic" => "image/heic",
        "heif" => "image/heif",
        "ico" => "image/x-icon",
        "jpeg" => "image/jpeg",
        "tif" | "tiff" => "image/tiff",
        ext => match image_mime(ext) {
            Some(mime) => mime,
            None => return ("application/octet-stream", "attachment"),
        },
    };
    (mime, "inline")
}

pub(in crate::serve) fn issue_view(
    authority: &auth::Authority,
    session: &str,
    resource: &Value,
) -> Option<Value> {
    let id = resource["attachmentId"].as_str()?.trim();
    let (_, suffix) = attachment_id(id)?;
    if resource.get("renderIntent").is_some() {
        return None;
    }
    let disposition = match resource.get("disposition") {
        None => "attachment",
        Some(value) => value
            .as_str()
            .filter(|value| matches!(*value, "inline" | "attachment"))?,
    };
    let dir = authority.dir().join("attachments");
    let exists = |file: &str, limit| {
        fs::symlink_metadata(dir.join(file))
            .is_ok_and(|info| info.is_file() && (1..=limit).contains(&info.len()))
    };
    let (file, kind, disposition) = if let Some(ext) = suffix {
        let file = format!("{id}.{ext}");
        if !exists(&file, MAX_FILE_BYTES) {
            return None;
        }
        (file, FILE_VIEW, file_delivery(ext, disposition).1)
    } else {
        let file = IMAGE_TYPES
            .into_iter()
            .map(|(_, ext)| format!("{id}.{ext}"))
            .find(|file| exists(file, MAX_IMAGE_BYTES))?;
        (file, IMAGE_VIEW, disposition)
    };
    let label = resource["fileName"]
        .as_str()
        .map(str::trim)
        .filter(|name| {
            !name.is_empty() && name.encode_utf16().count() <= 255 && !name.contains(['/', '\\'])
        })
        .unwrap_or(&file);
    let now = auth::millis();
    let exp = now + 60 * 60_000;
    let token = authority.sign(&json!({"v":1,"kind":kind,"sid":session,"iat":now,"exp":exp,
        "file":file,"disposition":disposition,"label":label}));
    let mut result = json!({"relativeUrl":format!("{VIEW_PREFIX}{token}/{file}"),"expiresAt":exp});
    if kind == IMAGE_VIEW
        && let Ok(path) = dir.join(&file).canonicalize()
        && path.parent() == dir.canonicalize().ok().as_deref()
        && let Ok(f) = workspace_files::open(&path)
        && let Some(dim) = super::assets::image_dimensions::from_file(&f)
    {
        result["imageDimensions"] = dim;
    }
    Some(result)
}

pub(in crate::serve) async fn view(authority: Arc<auth::Authority>, request: Request) -> Response {
    if let Some(response) = super::assets::serve(
        authority.clone(),
        request.uri().path().to_owned(),
        request.method().clone(),
        request.headers().clone(),
    )
    .await
    {
        return response;
    }
    let Some((path, mime, disposition)) = authorize_view(authority, request.uri().path()).await
    else {
        return (StatusCode::NOT_FOUND, [(header::CACHE_CONTROL, "no-store")]).into_response();
    };
    serve_file(path, mime, disposition, request).await
}

async fn serve_file(
    path: PathBuf,
    mime: &'static str,
    disposition: header::HeaderValue,
    request: Request,
) -> Response {
    let result = match ServeFile::new(path).oneshot(request).await {
        Ok(result) => result,
        Err(never) => match never {},
    };
    let mut response = result.map(Body::new);
    let headers = response.headers_mut();
    let inline = disposition.as_bytes().starts_with(b"inline");
    headers.insert(header::CONTENT_TYPE, header::HeaderValue::from_static(mime));
    headers.insert(header::CONTENT_DISPOSITION, disposition);
    headers.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("private, no-store"),
    );
    headers.insert(
        "x-content-type-options",
        header::HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        "content-security-policy",
        // A page runs its scripts in an opaque origin, without cookies, storage or API access.
        // An SVG is a document too: it gets no scripts and no loads.
        header::HeaderValue::from_static(match mime {
            HTML_MIME if inline => "sandbox allow-scripts allow-forms allow-popups allow-downloads",
            SVG_MIME => "default-src 'none'; style-src 'unsafe-inline'; sandbox",
            _ => "sandbox",
        }),
    );
    response
}

async fn authorize_view(
    authority: Arc<auth::Authority>,
    path: &str,
) -> Option<(PathBuf, &'static str, header::HeaderValue)> {
    let (token, file) = path.strip_prefix(VIEW_PREFIX)?.split_once('/')?;
    if token.len() > 4096 {
        return None;
    }
    let (id, ext) = file.rsplit_once('.')?;
    let (_, suffix) = attachment_id(id)?;
    let (kind, limit) = match suffix {
        Some(suffix) if suffix == ext => (FILE_VIEW, MAX_FILE_BYTES),
        None => (IMAGE_VIEW, MAX_IMAGE_BYTES),
        _ => return None,
    };
    let claims = authority.verify(token, kind).ok()?;
    if claims["file"] != file {
        return None;
    }
    let label = utf8_percent_encode(claims["label"].as_str()?, NON_ALPHANUMERIC);
    let requested = claims["disposition"].as_str()?;
    let (mime, disposition) = if kind == FILE_VIEW {
        file_delivery(ext, requested)
    } else {
        (image_mime(ext)?, requested)
    };
    let disposition = format!("{disposition}; filename*=UTF-8''{label}")
        .parse()
        .ok()?;
    let session = claims["sid"].as_str()?.to_owned();
    let path = authority.dir().join("attachments").join(file);
    let allowed = tokio::task::spawn_blocking(move || authority.has_scope(&session, READ_SCOPE))
        .await
        .ok()?;
    if !allowed
        || !tokio::fs::symlink_metadata(&path)
            .await
            .is_ok_and(|info| info.is_file() && (1..=limit).contains(&info.len()))
    {
        return None;
    }
    Some((path, mime, disposition))
}
