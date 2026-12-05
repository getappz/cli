use std::num::NonZeroU32;

use axum::body::Body;
use axum::extract::Request;
use axum::http::{Method, StatusCode, header};
use axum::response::Response;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Deserialize, Serialize)]
pub struct Migration {
    current: NonZeroU32,
    total: NonZeroU32,
}

#[derive(Clone, Copy)]
pub enum State {
    Legacy,
    Starting(Option<Migration>),
    Ready,
}

pub fn response(request: &Request, migration: Option<Migration>) -> Response {
    let mut response = Response::builder()
        .status(StatusCode::SERVICE_UNAVAILABLE)
        .header(header::RETRY_AFTER, "1")
        .header(header::CONNECTION, "close");
    let headers = request.headers();
    let upgrade = headers.contains_key(header::UPGRADE)
        && headers
            .get_all(header::CONNECTION)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|value| value.split(','))
            .any(|token| token.trim().eq_ignore_ascii_case("upgrade"));
    if upgrade {
        return response
            .header(header::CONTENT_LENGTH, 0)
            .body(Body::empty())
            .unwrap();
    }
    let html = headers.get_all(header::ACCEPT).iter().any(|value| {
        value
            .as_bytes()
            .windows(b"text/html".len())
            .any(|part| part == b"text/html")
    });
    let body = if html {
        let message = migration.map_or_else(
            || "Starting T3 Code…".into(),
            |p| format!("Upgrading database ({} of {})", p.current, p.total),
        );
        format!(
            r#"<!doctype html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><meta http-equiv="refresh" content="1"><title>Starting T3 Code</title><style>:root{{color-scheme:light dark}}body{{margin:0;min-height:100vh;display:grid;place-content:center;text-align:center;font:16px system-ui}}h1{{font-size:20px}}p{{opacity:.7}}</style></head><body><h1>{message}</h1><p>The app will open when startup finishes.</p></body></html>"#
        )
    } else {
        #[derive(Serialize)]
        struct Status {
            status: &'static str,
            migration: Option<Migration>,
        }
        serde_json::to_string(&Status {
            status: "starting",
            migration,
        })
        .unwrap()
    };
    response = response
        .header(header::CACHE_CONTROL, "no-store")
        .header(
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'",
        )
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(
            header::CONTENT_TYPE,
            if html {
                "text/html; charset=utf-8"
            } else {
                "application/json; charset=utf-8"
            },
        );
    if request.method() == Method::HEAD {
        response.body(Body::empty()).unwrap()
    } else {
        response.body(Body::from(body)).unwrap()
    }
}
