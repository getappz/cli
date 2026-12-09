use super::*;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use std::path::Component;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;
#[path = "github_media.rs"]
mod github_media;
#[path = "image_dimensions.rs"]
pub(super) mod image_dimensions;
#[path = "preview_revision.rs"]
mod preview_revision;
#[path = "asset_resources.rs"]
mod resources;

const FILE_SCOPE: &str = "filesystem:read";
const KIND: &str = "desktop-asset";
const URL_LABEL: &AsciiSet = &NON_ALPHANUMERIC.remove(b'.').remove(b'-').remove(b'_');
const MISSING: &str = "AssetWorkspaceAssetNotFoundError";

pub(in crate::serve) fn asset_scope(resource: &Value) -> &'static str {
    match resource["_tag"].as_str() {
        Some("workspace-file" | "media-file" | "draft-workspace-file") => FILE_SCOPE,
        Some("native-app-icon") if resource["app"]["_tag"] == "app-path" => FILE_SCOPE,
        _ => READ_SCOPE,
    }
}

fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn mime(path: &Path) -> Option<&'static str> {
    let ext = extension(path);
    Some(match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "svg" => "image/svg+xml",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "zip" => "application/zip",
        "jar" => "application/java-archive",
        "tar" => "application/x-tar",
        "tgz" | "gz" => "application/gzip",
        "dmg" => "application/x-apple-diskimage",
        "db" | "sqlite" | "sqlite3" => "application/vnd.sqlite3",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "odt" => "application/vnd.oasis.opendocument.text",
        "ods" => "application/vnd.oasis.opendocument.spreadsheet",
        "odp" => "application/vnd.oasis.opendocument.presentation",
        "epub" => "application/epub+zip",
        "ipynb" => "application/x-ipynb+json",
        "rtf" => "application/rtf",
        "webm-audio" => "audio/webm",
        ext => {
            let (mime, disposition) = view::file_delivery(ext, "inline");
            if disposition != "inline" || mime.starts_with("text/") {
                return None;
            }
            mime
        }
    })
}

fn dependency(path: &Path) -> Option<&'static str> {
    if !path.components().all(|c| {
        matches!(c, Component::Normal(s) if s.to_str().is_some_and(|s|
        !s.starts_with('.') && !s.contains([':', '\\', '/', '\0'])))
    }) {
        return None;
    }
    match extension(path).as_str() {
        "css" => Some("text/css"),
        "js" | "mjs" => Some("text/javascript"),
        "html" | "htm" | "pdf" | "avif" | "gif" | "ico" | "jpeg" | "jpg" | "png" | "svg"
        | "webp" | "m4v" | "mp4" | "ogv" | "webm" | "aac" | "flac" | "m4a" | "mp3" | "oga"
        | "ogg" | "opus" | "wav" | "otf" | "ttf" | "woff" | "woff2" => mime(path),
        _ => None,
    }
}

fn local_path(s: &str) -> bool {
    let normalized = s.replace('\\', "/");
    let bytes = normalized.as_bytes();
    let tail =
        if bytes.first().is_some_and(u8::is_ascii_alphabetic) && bytes.get(1..3) == Some(b":/") {
            &normalized[3..]
        } else {
            &normalized
        };
    !s.is_empty()
        && s.encode_utf16().count() <= 1024
        && !s.chars().any(char::is_control)
        && !normalized.starts_with("//")
        && (!cfg!(windows) || !tail.contains(':'))
}

fn internal(dir: &Path, path: &Path) -> bool {
    workspace_files::internal_path(dir, path)
        || path.starts_with("/proc")
        || path.starts_with("/dev")
}

fn open_checked(dir: &Path, path: &Path) -> Option<(fs::File, String)> {
    if internal(dir, path) || !path.metadata().ok()?.is_file() {
        return None;
    }
    let file = workspace_files::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let (vol, id) = crate::service_cli::file_identity(&file).ok()?;
    Some((file, format!("{vol:x}-{id:x}")))
}

fn file_revision(file: &fs::File, id: &str) -> Option<String> {
    let meta = file.metadata().ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some(format!("{id}-{}-{mtime}", meta.len()))
}

type AssetResult = std::result::Result<Value, Value>;

fn sign(a: &auth::Authority, sid: &str, scope: &str, grant: Value, label: &str) -> Value {
    let now = auth::millis();
    let exp = now + 3_600_000;
    let token = a.sign(&json!({"kind":KIND,"v":1,"iat":now,"exp":exp,"sid":sid,"scope":scope,"grant":grant,"label":label}));
    json!({"relativeUrl":format!("{VIEW_PREFIX}{token}/{}",utf8_percent_encode(label,URL_LABEL)),"expiresAt":exp})
}

pub(in crate::serve) fn create_url(a: &auth::Authority, sid: &str, r: &Value) -> AssetResult {
    let error = |tag| json!({"_tag":tag,"resource":r});
    let tag = r["_tag"].as_str().unwrap_or("");
    if tag == "attachment" {
        return view::issue_view(a, sid, r).ok_or_else(|| error("AssetAttachmentNotFoundError"));
    }
    if !matches!(
        tag,
        "workspace-file" | "draft-workspace-file" | "media-file"
    ) {
        return resources::create(a, sid, r);
    }
    let requested = r["path"]
        .as_str()
        .map(str::trim)
        .filter(|p| local_path(p))
        .ok_or_else(|| error(MISSING))?;
    let expanded = if tag == "workspace-file" {
        PathBuf::from(requested)
    } else {
        workspace_files::host_path(requested, false)
    };
    let path = expanded.as_path();
    let needs_root = !path.is_absolute() || tag == "workspace-file";
    let root = if needs_root {
        let cwd: Option<String> = if tag == "draft-workspace-file" {
            r["cwd"].as_str().map(str::to_owned)
        } else {
            shell::open(a.dir()).ok().and_then(|db| db.query_row(
                "SELECT coalesce(json_extract(t.payload_json,'$.worktreePath'),p.workspace_root)
                FROM orchestration_v2_projection_threads t JOIN projection_projects p ON p.project_id=t.project_id
                WHERE t.thread_id=?1 AND t.deleted_at IS NULL AND p.deleted_at IS NULL",
                [r["threadId"].as_str()?], |row|row.get(0)).ok())
        };
        let cwd = cwd
            .filter(|cwd| local_path(cwd) && Path::new(cwd).is_absolute())
            .ok_or_else(|| error("AssetWorkspaceContextNotFoundError"))?;
        Some(PathBuf::from(cwd))
    } else {
        None
    };
    let scoped = needs_root && tag != "media-file";
    if scoped {
        let relative = if path.is_absolute() {
            path.strip_prefix(root.as_ref().unwrap()).ok()
        } else {
            Some(path)
        };
        if !relative.is_some_and(|p| {
            p.components()
                .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
        }) {
            return Err(
                json!({"_tag":"AssetWorkspacePathValidationError","resource":r,"cause":"Path is outside the workspace"}),
            );
        }
    }
    let joined = root.as_deref().unwrap_or(Path::new("")).join(path);
    let target = joined.canonicalize().map_err(|_| error(MISSING))?;
    let download = tag != "workspace-file" && r["disposition"] == "attachment";
    let valid_type = |p: &Path| {
        mime(p).is_some_and(|m| {
            tag != "workspace-file" || !(m.starts_with("video/") || m.starts_with("audio/"))
        })
    };
    if !download && (!valid_type(&target) || (scoped && !valid_type(path))) {
        return Err(error("AssetPreviewTypeValidationError"));
    }
    let (file, identity) = open_checked(a.dir(), &target).ok_or_else(|| error(MISSING))?;
    let label = target
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| error(MISSING))?;
    let base = if scoped && !download && matches!(extension(&target).as_str(), "html" | "htm") {
        joined
            .parent()
            .and_then(|p| p.canonicalize().ok())
            .filter(|base| {
                root.as_ref()
                    .and_then(|p| p.canonicalize().ok())
                    .is_some_and(|root| base.starts_with(root))
                    && target.starts_with(base)
            })
    } else {
        None
    };
    let workspace_preview = scoped
        && !download
        && root
            .as_ref()
            .and_then(|p| p.canonicalize().ok())
            .is_some_and(|root| target.starts_with(root))
        && !mime(&target).is_some_and(|m| m.starts_with("audio/") || m.starts_with("video/"));
    let grant = json!({"path":target,"id":(!workspace_preview).then_some(&identity),"download":download,"base":base});
    let mut result = sign(a, sid, FILE_SCOPE, grant, label);
    if matches!(
        extension(&target).as_str(),
        "png" | "gif" | "jpg" | "jpeg" | "webp"
    ) && let Some(dim) = image_dimensions::from_file(&file)
    {
        result["imageDimensions"] = dim;
    }
    let revision = match base {
        Some(base) => preview_revision::revision(a.dir(), &target, &base),
        None => file_revision(&file, &identity),
    };
    if let Some(revision) = revision {
        result["fileRevision"] = revision.into();
    }
    Ok(result)
}

pub(super) async fn serve(
    a: Arc<auth::Authority>,
    path: String,
    method: Method,
    headers: HeaderMap,
) -> Option<Response> {
    let (token, name) = path.strip_prefix(VIEW_PREFIX)?.split_once('/')?;
    if token.len() > 8192 {
        return None;
    }
    let c = a.verify(token, KIND).ok()?;
    let missing = || (StatusCode::NOT_FOUND, [(header::CACHE_CONTROL, "no-store")]).into_response();
    let Some(name) = percent_decode_str(name)
        .decode_utf8()
        .ok()
        .map(|s| s.into_owned())
    else {
        return Some(missing());
    };
    if c["grant"].get("github").is_some() {
        return tokio::task::spawn_blocking(move || {
            github_media::fetch(&a, &c, &name, &method, &headers)
        })
        .await
        .ok();
    }
    let data = tokio::task::spawn_blocking(move || {
        if !a.has_scope(c["sid"].as_str()?, c["scope"].as_str()?) {
            return None;
        }
        let g = &c["grant"];
        let entry = c["label"].as_str()? == name;
        if g.get("resource").is_some() {
            return entry
                .then(|| resources::resolve(a.dir(), &g["resource"]))
                .flatten();
        }
        let (target, kind) = if entry {
            let path = PathBuf::from(g["path"].as_str()?);
            let kind = if g["download"] == true {
                "application/octet-stream"
            } else {
                mime(&path)?
            };
            (path, kind)
        } else {
            let base = Path::new(g["base"].as_str()?);
            dependency(Path::new(&name))?;
            let requested = base.join(name);
            preview_revision::observe(a.dir(), Path::new(g["path"].as_str()?), base, &requested);
            let path = requested.canonicalize().ok()?;
            let kind = dependency(path.strip_prefix(base).ok()?)?;
            (path, kind)
        };
        let (file, identity) = open_checked(a.dir(), &target)?;
        if entry && !g["id"].is_null() && g["id"] != identity {
            return None;
        }
        Some((
            Source::File(file),
            kind,
            if g["download"] == true {
                c["label"].as_str().map(str::to_owned)
            } else {
                None
            },
        ))
    })
    .await
    .ok()
    .flatten();
    let Some((source, kind, download)) = data else {
        return Some(missing());
    };
    let len = match &source {
        Source::File(f) => f.metadata().ok()?.len(),
        Source::Bytes(b) => b.len() as u64,
    };
    let mut builder = Response::builder()
        .header(header::CONTENT_TYPE, kind)
        .header(header::CACHE_CONTROL, "private, no-store")
        .header("x-content-type-options", "nosniff")
        .header(header::ACCEPT_RANGES, "bytes")
        .header(
            "content-security-policy",
            if kind.starts_with("text/html") {
                "sandbox allow-scripts allow-forms allow-popups allow-downloads"
            } else {
                "default-src 'none'; style-src 'unsafe-inline'; sandbox"
            },
        );
    if let Some(name) = download {
        builder = builder.header(
            header::CONTENT_DISPOSITION,
            format!(
                "attachment; filename*=UTF-8''{}",
                utf8_percent_encode(&name, URL_LABEL)
            ),
        );
    }
    let (start, count) = if let Some(h) = headers.get(header::RANGE) {
        let ranges = h
            .to_str()
            .ok()
            .and_then(|s| http_range_header::parse_range_header(s).ok())
            .and_then(|r| r.validate(len).ok());
        let Some(range) = ranges
            .as_deref()
            .and_then(|r| if let [single] = r { Some(single) } else { None })
        else {
            return builder
                .status(416)
                .header(header::CONTENT_RANGE, format!("bytes */{len}"))
                .body(Body::empty())
                .ok();
        };
        builder = builder.status(206).header(
            header::CONTENT_RANGE,
            format!("bytes {}-{}/{len}", range.start(), range.end()),
        );
        (*range.start(), range.end() - range.start() + 1)
    } else {
        (0, len)
    };
    let body = if method == Method::HEAD {
        Body::empty()
    } else {
        match source {
            Source::Bytes(b) => Body::from(
                axum::body::Bytes::from(b).slice(start as usize..(start + count) as usize),
            ),
            Source::File(file) => {
                let mut file = tokio::fs::File::from_std(file);
                if start > 0 {
                    file.seek(io::SeekFrom::Start(start)).await.ok()?;
                }
                Body::from_stream(ReaderStream::new(file.take(count)))
            }
        }
    };
    builder
        .header(header::CONTENT_LENGTH, count)
        .body(body)
        .ok()
}

enum Source {
    File(fs::File),
    Bytes(Vec<u8>),
}
#[cfg(test)]
#[path = "asset_tests.rs"]
mod tests;
