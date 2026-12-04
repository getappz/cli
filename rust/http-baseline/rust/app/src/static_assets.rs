use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use axum::body::{Body, Bytes, HttpBody};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;
use futures_util::stream::{empty, try_unfold};
use httpdate::HttpDate;
use serde::Deserialize;
use tokio::fs;
use tokio::io::AsyncReadExt;

use crate::original::{self, Original};

// Use the same weak comparison as the Node asset addon.
#[path = "../../../../asset-byte-range-rs/src/http_validators.rs"]
mod http_validators;

#[derive(Deserialize)]
struct BuildDescription {
    root: PathBuf,
    files: Vec<(String, String)>,
}

pub struct StaticAssets {
    original: Original,
    root: PathBuf,
    files: HashMap<String, HeaderValue>,
}

impl StaticAssets {
    pub async fn load(original: Original) -> Option<Arc<Self>> {
        if std::env::var_os("RUST_ANYTHING_UNIT_STATIC_ASSETS").as_deref()
            == Some("original".as_ref())
        {
            return None;
        }
        let build: BuildDescription = original::launcher_config("--print-static-build").await?;
        let root = fs::canonicalize(build.root).await.ok()?;
        let files: HashMap<_, _> = build
            .files
            .into_iter()
            .filter(|(path, mime)| {
                safe_asset_path(path)
                    && matches!(
                        mime.as_str(),
                        "application/javascript" | "text/javascript" | "text/css" | "image/svg+xml"
                    )
            })
            .filter_map(|(path, mime)| Some((path, HeaderValue::from_str(&mime).ok()?)))
            .collect();
        (!files.is_empty()).then(|| {
            Arc::new(Self {
                original,
                root,
                files,
            })
        })
    }

    fn asset_for(&self, request: &Request) -> Option<(&str, &HeaderValue)> {
        let headers = request.headers();
        if !matches!(*request.method(), Method::GET | Method::HEAD)
            || !request.body().is_end_stream()
            || [
                header::IF_MATCH,
                header::IF_UNMODIFIED_SINCE,
                header::IF_RANGE,
                header::RANGE,
                header::EXPECT,
                header::UPGRADE,
            ]
            .iter()
            .any(|name| headers.contains_key(name))
        {
            return None;
        }
        let relative = request.uri().path().strip_prefix('/')?;
        let (relative, mime) = self.files.get_key_value(relative)?;
        if !self.original.is_running() {
            return None;
        }
        Some((relative, mime))
    }

    async fn response(
        &self,
        relative: &str,
        mime: &HeaderValue,
        head: bool,
        headers: &HeaderMap,
    ) -> Option<Response> {
        let path = fs::canonicalize(self.root.join(relative)).await.ok()?;
        if !path.starts_with(&self.root) || !fs::metadata(&path).await.ok()?.is_file() {
            return None;
        }
        let file = fs::File::open(path).await.ok()?;
        let info = file.metadata().await.ok()?;
        let len = info.len();
        if !info.is_file() {
            return None;
        }
        let modified = info.modified().ok()?;
        let since_epoch = modified.duration_since(UNIX_EPOCH).ok()?;
        // httpdate formats years through 9999 and cannot represent earlier or later dates here.
        if since_epoch.as_secs() >= 253_402_300_800 {
            return None;
        }
        let modified = HttpDate::from(modified);
        let opaque_tag = format!("\"{len:x}-{:x}\"", since_epoch.as_millis());
        let response = Response::builder()
            .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
            .header(header::CACHE_CONTROL, "public, max-age=31536000, immutable")
            .header(header::VARY, "Accept-Encoding")
            .header(header::ETAG, format!("W/{opaque_tag}"))
            .header(header::LAST_MODIFIED, modified.to_string());
        if is_not_modified(headers, &opaque_tag, modified)? {
            return response
                .status(StatusCode::NOT_MODIFIED)
                .body(Body::empty())
                .ok();
        }
        let response = response.header(header::CONTENT_TYPE, mime);
        // Effect defaults to a 1 KiB minimum for response compression.
        if len >= 1024 && !accepts_only_identity(headers) {
            if !head {
                return None;
            }
            let encoding = head_content_encoding(headers)?;
            // Keep the compressed length unknown so Axum omits Content-Length.
            return response
                .header(header::CONTENT_ENCODING, encoding)
                .body(Body::from_stream(empty::<Result<Bytes, io::Error>>()))
                .ok();
        }
        let body = if head {
            Body::empty()
        } else {
            Body::from_stream(try_unfold(file.take(len), |mut file| async move {
                let mut buffer = Vec::with_capacity(65_536);
                let read = file.read_buf(&mut buffer).await?;
                Ok::<_, io::Error>((read != 0).then_some((buffer, file)))
            }))
        };
        response.header(header::CONTENT_LENGTH, len).body(body).ok()
    }
}

pub async fn handle_static_asset(
    State(assets): State<Arc<StaticAssets>>,
    request: Request,
    next: Next,
) -> Response {
    let Some((relative, mime)) = assets.asset_for(&request) else {
        return next.run(request).await;
    };
    let head = request.method() == Method::HEAD;
    match assets
        .response(relative, mime, head, request.headers())
        .await
    {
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

fn safe_asset_path(path: &str) -> bool {
    path.strip_prefix("assets/").is_some_and(|path| {
        path.split('/').all(|part| {
            !matches!(part, "" | "." | "..")
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        })
    })
}

fn accepts_only_identity(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .all(|value| {
            value
                .to_str()
                .is_ok_and(|value| value.trim().eq_ignore_ascii_case("identity"))
        })
}

fn head_content_encoding(headers: &HeaderMap) -> Option<&'static str> {
    // shortcut: Effect's order for unweighted browser lists, extend when porting compressed GET.
    const ENCODINGS: [&str; 3] = ["br", "gzip", "deflate"];
    let mut values = headers.get_all(header::ACCEPT_ENCODING).iter();
    let value = values.next()?.to_str().ok()?;
    if values.next().is_some() {
        return None;
    }
    let mut preference = ENCODINGS.len();
    for coding in value.split(',').map(str::trim) {
        if coding.is_empty()
            || coding.eq_ignore_ascii_case("identity")
            || coding.eq_ignore_ascii_case("zstd")
        {
            continue;
        }
        let rank = ENCODINGS
            .iter()
            .position(|encoding| coding.eq_ignore_ascii_case(encoding))?;
        preference = preference.min(rank);
    }
    ENCODINGS.get(preference).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_paths_are_relative_build_assets() {
        assert!(safe_asset_path("assets/nested/app-aB_1c-dE.js"));
        assert!(!safe_asset_path("index.html"));
        assert!(!safe_asset_path("assets//app-aB_1c-dE.js"));
        assert!(!safe_asset_path("assets/./app-aB_1c-dE.js"));
        assert!(!safe_asset_path("assets/a%20b-aB_1c-dE.js"));
    }

    #[test]
    fn identity_encoding_is_recognized() {
        let mut headers = header::HeaderMap::new();
        assert!(accepts_only_identity(&headers));
        headers.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("identity"),
        );
        assert!(accepts_only_identity(&headers));
        headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("gzip"));
        assert!(!accepts_only_identity(&headers));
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
