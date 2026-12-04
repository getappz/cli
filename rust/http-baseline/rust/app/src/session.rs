use axum::body::{Body, Bytes, HttpBody, to_bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderName, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

use crate::original::Original;

pub const PATH: &str = "/api/auth/session";

pub struct AnonymousSession {
    original: Original,
    body: Bytes,
    headers: HeaderMap,
}

impl AnonymousSession {
    pub async fn load(original: Original) -> Option<Arc<Self>> {
        if std::env::var_os("RUST_ANYTHING_UNIT_ANONYMOUS_SESSION").as_deref()
            == Some("original".as_ref())
        {
            return None;
        }
        let (headers, body) =
            tokio::time::timeout(Duration::from_secs(5), load_response(&original))
                .await
                .ok()??;
        Some(Arc::new(Self {
            original,
            body,
            headers,
        }))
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
    State(session): State<Arc<AnonymousSession>>,
    request: Request,
    next: Next,
) -> Response {
    if !eligible(&request) || !session.original.is_running() {
        return next.run(request).await;
    }

    let body = if request.method() == Method::HEAD {
        Body::empty()
    } else {
        Body::from(session.body.clone())
    };
    let mut response = Response::new(body);
    response.headers_mut().clone_from(&session.headers);
    response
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
            header::ORIGIN,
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
    fn admits_only_credential_free_originless_session_reads() {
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
            header::ORIGIN,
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
}
