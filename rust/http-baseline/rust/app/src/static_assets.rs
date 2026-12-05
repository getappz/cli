use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use async_compression::{
    Level,
    tokio::bufread::{BrotliEncoder, GzipEncoder, ZlibEncoder},
};
use axum::body::{Body, Bytes, HttpBody};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;
use futures_util::stream::{empty, try_unfold};
use httpdate::HttpDate;
use serde::Deserialize;
use tokio::fs;
use tokio::io::{AsyncRead, AsyncReadExt, BufReader};

use crate::original::Original;

// Use the same weak comparison as the Node asset addon.
#[path = "../../../../asset-byte-range-rs/src/http_validators.rs"]
mod http_validators;
#[path = "../../../../asset-byte-range-rs/src/manifest.rs"]
mod manifest;

const INDEX_HTML: &str = "index.html";
const HTML_MIME: &str = "text/html; charset=utf-8";

#[derive(Deserialize)]
pub(crate) struct BuildDescription {
    root: PathBuf,
    files: Vec<(String, String)>,
    #[serde(default, rename = "unlistedTypes")]
    unlisted_types: Vec<(String, String)>,
    #[serde(default, rename = "publicFiles")]
    public_files: Vec<(String, String)>,
}

pub struct StaticAssets {
    original: Original,
    root: PathBuf,
    files: HashMap<String, HeaderValue>,
    unlisted_types: HashMap<String, HeaderValue>,
    public_files: HashMap<String, HeaderValue>,
}

impl StaticAssets {
    pub async fn load(original: Original) -> Option<Arc<Self>> {
        if Self::uses_original() {
            return None;
        }
        let repo = Path::new(crate::original::ROOT).join("../..");
        for relative in ["apps/server/src/client", "apps/web/dist"] {
            let root = repo.join(relative);
            if fs::try_exists(root.join(INDEX_HTML)).await.unwrap_or(false) {
                return Self::from_directory(original, root).await;
            }
        }
        None
    }

    pub async fn from_directory(original: Original, root: PathBuf) -> Option<Arc<Self>> {
        if Self::uses_original() {
            return None;
        }
        let source = fs::read_to_string(root.join(".vite/manifest.json"))
            .await
            .ok();
        let files = source
            .as_deref()
            .and_then(manifest::paths)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|path| {
                let mime = asset_mime(&path)?;
                Some((path, mime.to_owned()))
            })
            .collect();
        let unlisted_types = [
            ("js", "text/javascript"),
            ("css", "text/css"),
            ("svg", "image/svg+xml"),
        ]
        .map(|(ext, mime)| (ext.to_owned(), mime.to_owned()))
        .into();
        let public_files = [
            ".well-known/apple-app-site-association.json",
            ".well-known/assetlinks.json",
            "apple-touch-icon.png",
            "epub-preview.html",
            "favicon-16x16.png",
            "favicon-32x32.png",
            "favicon.ico",
            "icon-192x192.png",
            "icon-512x512.png",
            "manifest.webmanifest",
            "third-party-licenses.json",
        ]
        .map(|path| {
            (
                path.to_owned(),
                asset_mime(path).expect("known public asset").to_owned(),
            )
        })
        .into();
        Self::from_build(
            original,
            BuildDescription {
                root,
                files,
                unlisted_types,
                public_files,
            },
        )
        .await
    }

    pub async fn from_build(original: Original, build: BuildDescription) -> Option<Arc<Self>> {
        if Self::uses_original() {
            return None;
        }
        let root = fs::canonicalize(build.root).await.ok()?;
        let mut files: HashMap<_, _> = build
            .files
            .into_iter()
            .filter(|(path, mime)| safe_asset_path(path) && mime != "text/html")
            .filter_map(|(path, mime)| Some((path, HeaderValue::from_str(&mime).ok()?)))
            .collect();
        files.insert(INDEX_HTML.to_owned(), HeaderValue::from_static(HTML_MIME));
        let unlisted_types = build
            .unlisted_types
            .into_iter()
            .filter_map(|(extension, mime)| Some((extension, HeaderValue::from_str(&mime).ok()?)))
            .collect();
        let public_files = build
            .public_files
            .into_iter()
            .filter(|(path, _)| safe_public_path(path))
            .filter_map(|(path, mime)| {
                let mime = if mime == "text/html" {
                    HeaderValue::from_static(HTML_MIME)
                } else {
                    HeaderValue::from_str(&mime).ok()?
                };
                Some((path, mime))
            })
            .collect();
        Some(Arc::new(Self {
            original,
            root,
            files,
            unlisted_types,
            public_files,
        }))
    }

    fn uses_original() -> bool {
        std::env::var_os("RUST_ANYTHING_UNIT_STATIC_ASSETS").as_deref() == Some("original".as_ref())
    }

    fn requested_asset(request: &Request) -> Option<&str> {
        let headers = request.headers();
        if !matches!(*request.method(), Method::GET | Method::HEAD)
            || !request.body().is_end_stream()
            || headers.contains_key(header::EXPECT)
            || headers.contains_key(header::UPGRADE)
        {
            return None;
        }
        let relative = request.uri().path().strip_prefix('/')?;
        Some(if relative.is_empty() {
            INDEX_HTML
        } else {
            relative
        })
    }

    async fn response(&self, requested: &str, head: bool, headers: &HeaderMap) -> Option<Response> {
        let (path, mime, immutable) = if let Some(mime) = self.files.get(requested) {
            (self.root.join(requested), mime, requested != INDEX_HTML)
        } else if let Some(mime) = self.public_files.get(requested) {
            (self.root.join(requested), mime, false)
        } else if (safe_asset_path(requested)
            || requested
                .strip_prefix("settings/")
                .is_some_and(safe_file_segment))
            && let Some(extension) = Path::new(requested)
                .extension()
                .and_then(|ext| ext.to_str())
            && let Some(mime) = self.unlisted_types.get(&extension.to_ascii_lowercase())
        {
            (self.root.join(requested), mime, false)
        } else if is_spa_path(requested) {
            // Node checks a dotted final segment as a file before falling back to the SPA.
            let mut candidate = self.root.join(requested);
            let has_extension = candidate.extension().is_some();
            if !has_extension {
                candidate.push(INDEX_HTML);
            }
            let path = match fs::symlink_metadata(&candidate).await {
                Ok(info) if !has_extension && info.is_file() => candidate,
                Ok(info) if has_extension && info.is_dir() => self.root.join(INDEX_HTML),
                Err(error) if error.kind() == io::ErrorKind::NotFound => self.root.join(INDEX_HTML),
                _ => return None,
            };
            (path, self.files.get(INDEX_HTML)?, false)
        } else {
            return None;
        };
        if !self.original.is_running() {
            return None;
        }
        let path = fs::canonicalize(path).await.ok()?;
        if !path.starts_with(&self.root) || !fs::metadata(&path).await.ok()?.is_file() {
            return None;
        }
        let file = fs::File::open(path).await.ok()?;
        let info = file.metadata().await.ok()?;
        let len = info.len();
        if !info.is_file() {
            return None;
        }
        let cache_control = if immutable {
            "public, max-age=31536000, immutable"
        } else {
            "no-cache"
        };
        let response = Response::builder()
            .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
            .header(header::CACHE_CONTROL, cache_control);
        let response = if mime == HTML_MIME {
            // The bundle URLs can change even when the HTML size and mtime match.
            response
                .header(header::CONTENT_SECURITY_POLICY, "frame-ancestors 'none'")
                .header(header::X_FRAME_OPTIONS, "DENY")
        } else {
            let modified = info.modified().ok()?;
            let since_epoch = modified.duration_since(UNIX_EPOCH).ok()?;
            // httpdate formats years through 9999 and cannot represent earlier or later dates here.
            if since_epoch.as_secs() >= 253_402_300_800 {
                return None;
            }
            let modified = HttpDate::from(modified);
            let opaque_tag = format!("\"{len:x}-{:x}\"", since_epoch.as_millis());
            let response = response
                .header(header::ETAG, format!("W/{opaque_tag}"))
                .header(header::LAST_MODIFIED, modified.to_string());
            if is_not_modified(headers, &opaque_tag, modified)? {
                return response
                    .status(StatusCode::NOT_MODIFIED)
                    .header(header::VARY, "Accept-Encoding")
                    .body(Body::empty())
                    .ok();
            }
            response
        };
        let compressible = mime.to_str().is_ok_and(is_compressible);
        let mut response = response.header(header::CONTENT_TYPE, mime);
        if compressible {
            response = response.header(header::VARY, "Accept-Encoding");
        }
        // Effect defaults to a 1 KiB minimum for response compression.
        if compressible
            && len >= 1024
            && let Some(encoding) = content_encoding(headers)?
        {
            // Keep the compressed length unknown so Axum omits Content-Length.
            let body = if head {
                Body::from_stream(empty::<Result<Bytes, io::Error>>())
            } else {
                let reader = BufReader::new(file.take(len));
                match encoding {
                    "br" => stream_body(BrotliEncoder::with_quality(reader, Level::Precise(4))),
                    "gzip" => stream_body(GzipEncoder::with_quality(reader, Level::Precise(6))),
                    "deflate" => stream_body(ZlibEncoder::with_quality(reader, Level::Precise(6))),
                    _ => return None,
                }
            };
            return response
                .header(header::CONTENT_ENCODING, encoding)
                .body(body)
                .ok();
        }
        let body = if head {
            Body::empty()
        } else {
            stream_body(file.take(len))
        };
        response.header(header::CONTENT_LENGTH, len).body(body).ok()
    }
}

fn asset_mime(path: &str) -> Option<&'static str> {
    Some(
        match Path::new(path)
            .extension()?
            .to_str()?
            .to_ascii_lowercase()
            .as_str()
        {
            "js" | "mjs" => "text/javascript",
            "css" => "text/css",
            "svg" => "image/svg+xml",
            "html" => "text/html",
            "png" => "image/png",
            "json" => "application/json",
            "webmanifest" => "application/manifest+json",
            "woff2" => "font/woff2",
            "wasm" => "application/wasm",
            "glb" => "model/gltf-binary",
            "ttf" => "font/ttf",
            "mp3" => "audio/mpeg",
            "bcmap" | "pfb" | "ico" => "application/octet-stream",
            _ => return None,
        },
    )
}

fn is_compressible(mime: &str) -> bool {
    // Build MIME types come from Effect without parameters, except for the HTML charset.
    mime.starts_with("text/")
        || matches!(
            mime,
            "application/json" | "application/javascript" | "application/xml" | "application/wasm"
        )
        || mime.ends_with("+json")
        || mime.ends_with("+xml")
}

fn stream_body(reader: impl AsyncRead + Unpin + Send + 'static) -> Body {
    Body::from_stream(try_unfold(reader, |mut reader| async move {
        let mut buffer = Vec::with_capacity(65_536);
        let read = reader.read_buf(&mut buffer).await?;
        Ok::<_, io::Error>((read != 0).then_some((buffer, reader)))
    }))
}

pub async fn handle_static_asset(
    State(assets): State<Arc<StaticAssets>>,
    request: Request,
    next: Next,
) -> Response {
    let Some(requested) = StaticAssets::requested_asset(&request) else {
        return next.run(request).await;
    };
    let head = request.method() == Method::HEAD;
    match assets.response(requested, head, request.headers()).await {
        Some(response) => response,
        None => next.run(request).await,
    }
}

fn is_not_modified(headers: &HeaderMap, opaque_tag: &str, modified: HttpDate) -> Option<bool> {
    let has_etag = headers.contains_key(header::IF_NONE_MATCH);
    let name = if has_etag {
        header::IF_NONE_MATCH
    } else {
        header::IF_MODIFIED_SINCE
    };
    let mut values = headers.get_all(name).iter();
    let Some(value) = values.next() else {
        return Some(false);
    };
    if values.next().is_some() {
        return None;
    }
    let value = value.to_str().ok()?;
    if has_etag {
        return Some(http_validators::matches_static_etag(value, opaque_tag));
    }
    let date: HttpDate = value.parse().ok()?;
    // Node accepts additional date forms, so leave those to the original handler.
    (date.to_string() == value).then_some(modified <= date)
}

pub(crate) fn is_spa_path(path: &str) -> bool {
    path.is_empty() || is_browser_page(path) || is_thread_path(path)
}

fn is_browser_page(path: &str) -> bool {
    let path = path.strip_suffix('/').unwrap_or(path);
    // Match named pages from apps/web/src/routes before consulting the filesystem.
    if matches!(
        path,
        "approve-agent"
            | "connect"
            | "connect-agent"
            | "guest"
            | "issues"
            | "new"
            | "pair"
            | "pull-requests"
            | "settings"
            | "usage"
            | "welcome"
            | "workflows"
    ) {
        return true;
    }
    let Some((page, params)) = path.split_once('/') else {
        return false;
    };
    match page {
        "settings" => {
            !params.is_empty()
                && params
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        }
        "draft" => is_uuid(params),
        "linked" => {
            let mut ids = params.split('/');
            ids.clone().count() == 3
                && ids.all(|id| {
                    !id.is_empty()
                        && id
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
                })
        }
        "projects" => is_project_key(params),
        _ => false,
    }
}

fn is_project_key(key: &str) -> bool {
    let unreserved = |part: &[u8]| {
        part.iter()
            .all(|&byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~'))
    };
    let mut parts = key.as_bytes().split(|byte| *byte == b'%');
    // shortcut: Accept common project-key escapes until other encoded values have parity coverage.
    !key.is_empty()
        && !key.ends_with('.')
        && unreserved(parts.next().unwrap_or_default())
        && parts.all(|part| match part {
            [b'2', b'0' | b'F' | b'f', rest @ ..]
            | [b'3', b'A' | b'a', rest @ ..]
            | [b'5', b'C' | b'c', rest @ ..] => unreserved(rest),
            _ => false,
        })
}

fn is_thread_path(path: &str) -> bool {
    let path = path.strip_suffix('/').unwrap_or(path);
    let path = path.strip_prefix("threads/").unwrap_or(path);
    path.split_once('/')
        .is_some_and(|(environment, thread)| is_uuid(environment) && is_uuid(thread))
}

fn is_uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

fn safe_asset_path(path: &str) -> bool {
    path.strip_prefix("assets/")
        .is_some_and(|path| path.split('/').all(safe_file_segment))
}

fn safe_public_path(path: &str) -> bool {
    if let Some(name) = path.strip_prefix(".well-known/") {
        return name.ends_with(".json") && safe_file_segment(name);
    }
    safe_file_segment(path)
}

fn safe_file_segment(part: &str) -> bool {
    !matches!(part, "" | "." | "..")
        && part
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn content_encoding(headers: &HeaderMap) -> Option<Option<&'static str>> {
    let mut fields = headers.get_all(header::ACCEPT_ENCODING).iter().peekable();
    let Some(first) = fields.next() else {
        return Some(None);
    };
    let first = first.to_str().ok()?;
    if fields.peek().is_none() {
        return Some(negotiate_content_encoding(first));
    }
    let mut combined = first.to_owned();
    for field in fields {
        combined.push_str(", ");
        combined.push_str(field.to_str().ok()?);
    }
    Some(negotiate_content_encoding(&combined))
}

fn negotiate_content_encoding(value: &str) -> Option<&'static str> {
    // Effect uses server preference order among codings with a positive quality.
    const ENCODINGS: [&str; 3] = ["br", "gzip", "deflate"];
    let mut accepted = [None; ENCODINGS.len()];
    let mut wildcard = None;
    for member in value
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        let (coding, allowed) = match member.split_once(';') {
            Some((coding, quality)) => (
                coding.trim_end_matches([' ', '\t']),
                quality_allows_encoding(quality.trim_start_matches([' ', '\t']))?,
            ),
            None => (member, true),
        };
        if coding == "*" {
            wildcard = Some(allowed);
        } else if let Some(index) = ENCODINGS
            .iter()
            .position(|encoding| coding.eq_ignore_ascii_case(encoding))
        {
            accepted[index] = Some(allowed);
        } else if coding.is_empty()
            || !coding
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+.^_`|~-".contains(&byte))
        {
            return None;
        }
    }
    ENCODINGS
        .into_iter()
        .zip(accepted)
        .find_map(|(coding, allowed)| allowed.or(wildcard).unwrap_or(false).then_some(coding))
}

fn quality_allows_encoding(parameter: &str) -> Option<bool> {
    let quality = parameter
        .strip_prefix("q=")
        .or_else(|| parameter.strip_prefix("Q="))?;
    let (whole, fraction) = quality.split_once('.').unwrap_or((quality, ""));
    if fraction.len() > 3 || !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let nonzero_fraction = fraction.bytes().any(|byte| byte != b'0');
    match whole {
        "0" => Some(nonzero_fraction),
        "1" if !nonzero_fraction => Some(true),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reads_vite_manifest_and_serves_fingerprinted_files_without_a_backend() {
        let root = tempfile::tempdir().unwrap();
        let asset = "assets/font-12345678.woff2";
        fs::create_dir(root.path().join("assets")).await.unwrap();
        fs::create_dir(root.path().join(".vite")).await.unwrap();
        fs::write(root.path().join(asset), b"test font")
            .await
            .unwrap();
        fs::write(
            root.path().join(".vite/manifest.json"),
            serde_json::json!({
                "entry": {"file": asset}
            })
            .to_string(),
        )
        .await
        .unwrap();
        let backend = Original::attach(1, HeaderValue::from_static("fixture"));
        let assets = StaticAssets::from_directory(backend, root.path().into())
            .await
            .unwrap();
        let response = assets
            .response(asset, false, &HeaderMap::new())
            .await
            .unwrap();
        assert_eq!(response.headers()[header::CONTENT_TYPE], "font/woff2");
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "public, max-age=31536000, immutable"
        );
        assert_eq!(
            axum::body::to_bytes(response.into_body(), 32)
                .await
                .unwrap(),
            &b"test font"[..]
        );
    }

    #[test]
    fn spa_fallback_recognizes_copied_and_direct_uuid_thread_links() {
        let environment = "a3ae1c8d-e1c5-4ab6-b733-73ff4561c54e";
        let thread = "f617bee0-fb33-43a1-8910-c69c9c7a1cf9";
        for path in [
            format!("{environment}/{thread}"),
            format!("threads/{environment}/{thread}"),
            format!("threads/{environment}/{thread}/"),
        ] {
            assert!(is_thread_path(&path), "{path}");
        }
        for path in [
            format!("api/{thread}"),
            format!("threads/{environment}"),
            format!("threads/{environment}/{thread}.js"),
            format!("threads/{environment}/../{thread}"),
            format!("threads/{environment}/x617bee0-fb33-43a1-8910-c69c9c7a1cf9"),
            format!("threads/{environment}/f617bee0-fb33-43a1-8910-c69c9c7a1cf-"),
        ] {
            assert!(!is_thread_path(&path), "{path}");
        }
    }

    #[test]
    fn spa_fallback_accepts_named_pages_and_settings() {
        for path in [
            "approve-agent/",
            "connect",
            "guest",
            "pair",
            "usage",
            "settings",
            "settings/",
            "settings/general",
            "settings/open-source-licenses/",
        ] {
            assert!(is_browser_page(path), "{path}");
        }
        for path in [
            "api/connect/link-state",
            "guest/session",
            "pair//",
            "projects/migration/thread",
            "api/settings",
            "settings/nested/page",
            "settings/custom.js",
            "settings/..",
            "settings/%2e",
            "settings//",
        ] {
            assert!(!is_browser_page(path), "{path}");
        }
    }

    #[test]
    fn spa_fallback_accepts_supported_project_draft_and_linked_paths() {
        for path in [
            "projects/env-a%3A%2Fwork%2Ft3code",
            "projects/env-a%3ac%3a%5cwork%20trees%5ct3code/",
            "projects/github.com%2Ft3tools%2Ft3code%3A%3Aapps%2Fweb",
            "draft/f617bee0-fb33-43a1-8910-c69c9c7a1cf9/",
            "linked/v/e/t",
            "linked/v_1/e-2/t-3/",
        ] {
            assert!(is_browser_page(path), "{path}");
        }
        for path in [
            "projects/",
            "projects/.",
            "projects/ends-in-dot.",
            "projects/%2e%2E",
            "projects/name%2",
            "projects/name%FF",
            "projects/name:stream",
            "projects/name\\child",
            "projects/name/child",
            "draft/fixture",
            "linked/v/e",
            "linked/v//t",
            "linked/v/e/t/extra",
        ] {
            assert!(!is_browser_page(path), "{path}");
        }
    }

    #[test]
    fn native_paths_are_relative_build_assets() {
        assert!(safe_asset_path("assets/nested/app-aB_1c-dE.js"));
        assert!(!safe_asset_path("index.html"));
        assert!(!safe_asset_path("assets//app-aB_1c-dE.js"));
        assert!(!safe_asset_path("assets/./app-aB_1c-dE.js"));
        assert!(!safe_asset_path("assets/a%20b-aB_1c-dE.js"));
        assert!(safe_file_segment("manifest.webmanifest"));
        assert!(!safe_file_segment("api/report.json"));
        assert!(!safe_file_segment("..\\favicon.ico"));
        assert!(safe_public_path(".well-known/assetlinks.json"));
        assert!(!safe_public_path(".well-known/t3/environment"));
        assert!(!safe_public_path(".well-known/oauth-authorization-server"));
        assert!(!safe_public_path(".well-known/../assetlinks.json"));
    }

    #[test]
    fn combines_ascii_encoding_fields_in_wire_order() {
        let mut headers = header::HeaderMap::new();
        assert_eq!(content_encoding(&headers), Some(None));
        headers.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("identity"),
        );
        assert_eq!(content_encoding(&headers), Some(None));
        headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("gzip"));
        assert_eq!(content_encoding(&headers), Some(Some("gzip")));
        headers.append(header::ACCEPT_ENCODING, HeaderValue::from_static("br"));
        assert_eq!(content_encoding(&headers), Some(Some("br")));
        headers.append(header::ACCEPT_ENCODING, HeaderValue::from_static("br;q=0"));
        assert_eq!(content_encoding(&headers), Some(Some("gzip")));
        headers.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_bytes(b"br, \xa0gzip").unwrap(),
        );
        assert_eq!(content_encoding(&headers), None);
    }

    #[test]
    fn encoding_qualities_follow_effects_preference_and_validation() {
        for (header, expected) in [
            ("gzip;q=1, BR ; Q=0.001", Some("br")),
            ("br;q=0, *;q=0.2", Some("gzip")),
            ("gzip, GZIP;q=0, *;q=0.", None),
            ("br;q=1., br;q=0.000, deflate", Some("deflate")),
            (",, gzip;q=1.000, ,", Some("gzip")),
            ("zstd, foo+bar;q=1.", None),
            ("gzip, foo+bar;q=1.", Some("gzip")),
            ("br, gzip;q=1.001", None),
            ("br, gzip;q=0.0001", None),
            ("br, gzip;q =0.5", None),
            ("br, unknown token", None),
        ] {
            assert_eq!(negotiate_content_encoding(header), expected, "{header:?}");
        }
    }

    #[test]
    fn weak_etags_and_canonical_dates_follow_original_precedence() {
        let mut headers = header::HeaderMap::new();
        let current = "Sat, 03 Feb 2001 04:05:06 GMT";
        let modified = current.parse::<httpdate::HttpDate>().unwrap();
        let opaque_tag = "\"123-abc\"";
        assert_eq!(is_not_modified(&headers, opaque_tag, modified), Some(false));
        headers.insert(header::IF_MODIFIED_SINCE, HeaderValue::from_static(current));
        assert_eq!(is_not_modified(&headers, opaque_tag, modified), Some(true));
        headers.insert(header::IF_NONE_MATCH, HeaderValue::from_static("\"other\""));
        assert_eq!(is_not_modified(&headers, opaque_tag, modified), Some(false));
        headers.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_static("\"other\", w/\"123-abc\""),
        );
        assert_eq!(is_not_modified(&headers, opaque_tag, modified), Some(true));
        headers.append(
            header::IF_NONE_MATCH,
            HeaderValue::from_static("\"duplicate\""),
        );
        assert_eq!(is_not_modified(&headers, opaque_tag, modified), None);
        headers.remove(header::IF_NONE_MATCH);
        headers.insert(
            header::IF_MODIFIED_SINCE,
            HeaderValue::from_static("2001-02-03T04:05:06Z"),
        );
        assert_eq!(is_not_modified(&headers, opaque_tag, modified), None);
    }
}
