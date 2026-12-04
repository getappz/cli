use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use axum::body::{Body, HttpBody};
use axum::extract::{Request, State};
use axum::http::{HeaderValue, Method, header};
use axum::middleware::Next;
use axum::response::Response;
use futures_util::stream::try_unfold;
use serde::Deserialize;
use tokio::fs;
use tokio::io::AsyncReadExt;

use crate::original::{self, Original};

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
                header::IF_NONE_MATCH,
                header::IF_MODIFIED_SINCE,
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
        identity_only: bool,
    ) -> Option<Response> {
        let path = fs::canonicalize(self.root.join(relative)).await.ok()?;
        if !path.starts_with(&self.root) || !fs::metadata(&path).await.ok()?.is_file() {
            return None;
        }
        let file = fs::File::open(path).await.ok()?;
        let info = file.metadata().await.ok()?;
        let len = info.len();
        // Effect defaults to a 1 KiB minimum for response compression.
        if !info.is_file() || (len >= 1024 && !identity_only) {
            return None;
        }
        let modified = info.modified().ok()?;
        let since_epoch = modified.duration_since(UNIX_EPOCH).ok()?;
        // httpdate formats years through 9999 and cannot represent earlier or later dates here.
        if since_epoch.as_secs() >= 253_402_300_800 {
            return None;
        }
        let etag = format!("W/\"{len:x}-{:x}\"", since_epoch.as_millis());
        let body = if head {
            Body::empty()
        } else {
            Body::from_stream(try_unfold(file.take(len), |mut file| async move {
                let mut buffer = Vec::with_capacity(65_536);
                let read = file.read_buf(&mut buffer).await?;
                Ok::<_, io::Error>((read != 0).then_some((buffer, file)))
            }))
        };
        Response::builder()
            .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
            .header(header::CACHE_CONTROL, "public, max-age=31536000, immutable")
            .header(header::VARY, "Accept-Encoding")
            .header(header::CONTENT_TYPE, mime)
            .header(header::CONTENT_LENGTH, len)
            .header(header::ETAG, etag)
            .header(header::LAST_MODIFIED, httpdate::fmt_http_date(modified))
            .body(body)
            .ok()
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
    let identity_only = accepts_only_identity(request.headers());
    match assets.response(relative, mime, head, identity_only).await {
        Some(response) => response,
        None => next.run(request).await,
    }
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

fn accepts_only_identity(headers: &header::HeaderMap) -> bool {
    headers
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .all(|value| {
            value
                .to_str()
                .is_ok_and(|value| value.trim().eq_ignore_ascii_case("identity"))
        })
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
    fn encoded_representations_are_left_to_the_original_server() {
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
}
