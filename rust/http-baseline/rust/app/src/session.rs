use axum::body::{Body, Bytes, HttpBody, to_bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderName, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;
use serde_json::Value;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::{cors, original::Original};

pub const PATH: &str = "/api/auth/session";

pub struct AnonymousSession {
    original: Original,
    body: Bytes,
    headers: HeaderMap,
    browser_origins: Option<Arc<[String]>>,
}

impl AnonymousSession {
    pub async fn load(original: Original, browser_origins: Option<Arc<[String]>>) -> Option<Self> {
        if std::env::var_os("RUST_ANYTHING_UNIT_ANONYMOUS_SESSION").as_deref()
            == Some("original".as_ref())
        {
            return None;
        }
        let (headers, body) =
            tokio::time::timeout(Duration::from_secs(5), load_response(&original))
                .await
                .ok()??;
        Some(Self {
            original,
            body,
            headers,
            browser_origins,
        })
    }
}

async fn load_response(original: &Original) -> Option<(HeaderMap, Bytes)> {
    let (mut parts, body) = original.probe_anonymous_session().await?.into_parts();
    if parts.status != StatusCode::OK
        || parts.headers.get(header::CONTENT_TYPE)? != "application/json"
        || parts.headers.contains_key(header::SET_COOKIE)
        || parts.headers.contains_key(header::CONTENT_ENCODING)
    {
        return None;
    }
    let length: usize = parts
        .headers
        .get(header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .parse()
        .ok()?;
    let body = to_bytes(body, 1024).await.ok()?;
    if length != body.len() || !is_anonymous_body(&body) {
        return None;
    }
    parts.headers.remove(header::DATE);
    Some((parts.headers, body))
}

fn is_anonymous_body(body: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    value.as_object().is_some_and(|session| {
        session.len() == 2 && value["authenticated"] == false && value["auth"].is_object()
    })
}

pub async fn handle_anonymous_session(
    State(session): State<Arc<OnceLock<AnonymousSession>>>,
    request: Request,
    next: Next,
) -> Response {
    let Some(session) = session.get() else {
        return next.run(request).await;
    };
    if !eligible(&request) || !session.original.is_running() {
        return next.run(request).await;
    }
    let Some(headers) = headers_for_request(
        &session.headers,
        request.headers(),
        session.browser_origins.as_deref(),
    ) else {
        return next.run(request).await;
    };

    let body = if request.method() == Method::HEAD {
        Body::empty()
    } else {
        Body::from(session.body.clone())
    };
    let mut response = Response::new(body);
    *response.headers_mut() = headers;
    response
}

fn headers_for_request(
    probe_headers: &HeaderMap,
    request_headers: &HeaderMap,
    browser_origins: Option<&[String]>,
) -> Option<HeaderMap> {
    let mut headers = probe_headers.clone();
    if request_headers.contains_key(header::ORIGIN) {
        cors::apply_browser_origin(&mut headers, request_headers, browser_origins?)?;
    }
    Some(headers)
}

fn eligible(request: &Request) -> bool {
    let headers = request.headers();
    matches!(*request.method(), Method::GET | Method::HEAD)
        && request.uri().path() == PATH
        && request.body().is_end_stream()
        && ![
            header::AUTHORIZATION,
            header::COOKIE,
            HeaderName::from_static("dpop"),
            header::EXPECT,
            header::UPGRADE,
        ]
        .iter()
        .any(|name| headers.contains_key(name))
        && headers
            .get_all(header::ACCEPT)
            .iter()
            .all(|accept| accept == "*/*" || accept == "application/json")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(method: Method, path: &str) -> Request {
        Request::builder()
            .method(method)
            .uri(path)
            .body(Body::empty())
            .unwrap()
    }

    #[test]
    fn admits_only_credential_free_session_reads() {
        assert!(eligible(&request(Method::GET, PATH)));
        assert!(eligible(&request(
            Method::HEAD,
            "/api/auth/session?refresh=1"
        )));
        assert!(!eligible(&request(Method::POST, PATH)));
        assert!(!eligible(&request(Method::GET, "/api/auth/session/")));
        for name in [
            header::AUTHORIZATION,
            header::COOKIE,
            HeaderName::from_static("dpop"),
        ] {
            let mut req = request(Method::GET, PATH);
            req.headers_mut().insert(name, "".parse().unwrap());
            assert!(!eligible(&req));
        }
        let mut req = request(Method::GET, PATH);
        *req.body_mut() = Body::from("client body");
        assert!(!eligible(&req));
    }

    #[test]
    fn only_the_public_anonymous_session_can_be_reused() {
        assert!(is_anonymous_body(
            br#"{"authenticated":false,"auth":{"policy":"loopback-browser"}}"#
        ));
        assert!(!is_anonymous_body(br#"{"authenticated":true,"auth":{}}"#));
        assert!(!is_anonymous_body(
            br#"{"authenticated":false,"auth":{},"sessionId":"private"}"#
        ));
        assert!(!is_anonymous_body(
            br#"{"authenticated":false,"auth":null}"#
        ));
    }

    #[test]
    fn development_session_headers_replace_the_probe_wildcard() {
        let mut probe = HeaderMap::new();
        probe.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*".parse().unwrap());
        probe.insert(header::VARY, "Accept-Encoding, Origin".parse().unwrap());
        let origins = ["https://dev.example".to_owned()];
        for (origin, expected) in [
            ("https://dev.example", Some("https://dev.example")),
            ("https://other.example", None),
        ] {
            let mut request = HeaderMap::new();
            request.insert(header::ORIGIN, origin.parse().unwrap());
            let headers = headers_for_request(&probe, &request, Some(&origins)).unwrap();
            assert_eq!(headers[header::VARY], "Accept-Encoding, Origin");
            assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_CREDENTIALS], "true");
            assert_eq!(
                headers
                    .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                    .map(|value| value.to_str().unwrap()),
                expected,
            );
            assert!(headers_for_request(&probe, &request, None).is_none());
        }
    }
}
