use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

const MCP_HTTP_PATH: &str = "/mcp";

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserConfig {
    pub origins: Vec<String>,
    #[serde(flatten)]
    pub dev_redirect: crate::dev_redirect::DevRedirectConfig,
}

pub async fn browser_config() -> Option<BrowserConfig> {
    if !uses_browser_cors() {
        return None;
    }
    if std::env::var_os("VITE_DEV_SERVER_URL").is_some()
        || std::env::var_os("T3CODE_MIGRATION_WS_TEST_TOKEN").is_some()
    {
        return crate::original::launcher_config("--print-browser-config").await;
    }
    Some(BrowserConfig::default())
}

pub fn uses_browser_cors() -> bool {
    std::env::var_os("RUST_ANYTHING_UNIT_BROWSER_CORS").as_deref() != Some("original".as_ref())
}

pub fn uses_mcp_origin_policy() -> bool {
    std::env::var_os("RUST_ANYTHING_UNIT_MCP_ORIGIN").as_deref() != Some("original".as_ref())
}

pub async fn reject_mcp_origin(request: Request, next: Next) -> Response {
    match mcp_origin_rejection(&request) {
        Some(response) => response,
        None => next.run(request).await,
    }
}

fn mcp_origin_rejection(request: &Request) -> Option<Response> {
    // Match the MCP transport's registered methods, including the router's HEAD fallback to GET.
    let routed = matches!(
        *request.method(),
        Method::GET
            | Method::HEAD
            | Method::POST
            | Method::PUT
            | Method::PATCH
            | Method::DELETE
            | Method::OPTIONS
    );
    (routed
        && request.uri().path() == MCP_HTTP_PATH
        && request.headers().contains_key(header::ORIGIN))
    .then(|| StatusCode::FORBIDDEN.into_response())
}

pub async fn handle_preflight(
    State(origins): State<Arc<[String]>>,
    request: Request,
    next: Next,
) -> Response {
    match browser_preflight(&request, &origins) {
        Some(response) => response,
        None => next.run(request).await,
    }
}

fn browser_preflight(request: &Request, origins: &[String]) -> Option<Response> {
    // /mcp applies its own Origin policy, including when the URL has a query string.
    if request.method() != Method::OPTIONS || request.uri().path() == MCP_HTTP_PATH {
        return None;
    }

    let mut response = (
        StatusCode::NO_CONTENT,
        [
            (header::ACCESS_CONTROL_ALLOW_METHODS, "GET, POST, OPTIONS"),
            (
                header::ACCESS_CONTROL_ALLOW_HEADERS,
                "authorization,b3,traceparent,content-type,dpop,x-t3-orchestration-protocol",
            ),
            (header::ACCESS_CONTROL_MAX_AGE, "600"),
        ],
    )
        .into_response();
    let headers = response.headers_mut();
    if !origins.is_empty() {
        headers.insert(header::VARY, HeaderValue::from_static("Origin"));
    }
    apply_browser_origin(headers, request.headers(), origins)?;
    Some(response)
}

pub fn apply_browser_origin(
    response: &mut HeaderMap,
    request: &HeaderMap,
    origins: &[String],
) -> Option<()> {
    if origins.is_empty() || !request.contains_key(header::ORIGIN) {
        response.insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            HeaderValue::from_static("*"),
        );
        response.remove(header::ACCESS_CONTROL_ALLOW_CREDENTIALS);
        return Some(());
    }
    let mut request_origins = request.get_all(header::ORIGIN).iter();
    let origin = request_origins.next()?;
    // The Node transport combines repeated Origin headers and decodes non-ASCII values.
    if request_origins.next().is_some() {
        return None;
    }
    let value = origin.to_str().ok()?;
    response.insert(
        header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
        HeaderValue::from_static("true"),
    );
    if origins.iter().any(|allowed| allowed == value) {
        response.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin.clone());
    } else {
        response.remove(header::ACCESS_CONTROL_ALLOW_ORIGIN);
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;

    fn request(method: Method, uri: &str) -> Request {
        Request::builder()
            .method(method)
            .uri(uri)
            .body(Body::empty())
            .unwrap()
    }

    #[test]
    fn packaged_browser_preflight_has_no_credentials() {
        let response =
            browser_preflight(&request(Method::OPTIONS, "/api/auth/session"), &[]).unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        assert_eq!(response.headers()[header::ACCESS_CONTROL_MAX_AGE], "600");
        assert!(
            !response
                .headers()
                .contains_key(header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
        );
    }

    #[test]
    fn packaged_preflight_skips_mcp_and_regular_requests() {
        assert!(browser_preflight(&request(Method::OPTIONS, "/mcp?migration=1"), &[]).is_none());
        assert!(browser_preflight(&request(Method::GET, "/api/auth/session"), &[]).is_none());
    }

    #[test]
    fn development_preflights_vary_by_origin() {
        let origins = ["https://dev.example".to_owned()];
        for (origin, expected) in [
            (None, Some("*")),
            (Some("https://dev.example"), Some("https://dev.example")),
            (Some("https://other.example"), None),
            (Some(""), None),
        ] {
            let mut req = request(Method::OPTIONS, "/api/auth/session");
            if let Some(origin) = origin {
                req.headers_mut()
                    .insert(header::ORIGIN, origin.parse().unwrap());
            }
            let res = browser_preflight(&req, &origins).unwrap();
            let headers = res.headers();
            assert_eq!(res.status(), StatusCode::NO_CONTENT);
            assert_eq!(headers[header::VARY], "Origin");
            assert_eq!(
                headers
                    .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                    .map(|value| value.to_str().unwrap()),
                expected,
            );
            assert_eq!(
                headers.contains_key(header::ACCESS_CONTROL_ALLOW_CREDENTIALS),
                origin.is_some()
            );
        }
    }

    #[test]
    fn development_preflights_delegate_duplicate_origin_headers() {
        let mut req = request(Method::OPTIONS, "/api/auth/session");
        for origin in ["https://dev.example", "https://other.example"] {
            req.headers_mut()
                .append(header::ORIGIN, origin.parse().unwrap());
        }
        assert!(browser_preflight(&req, &["https://dev.example".to_owned()]).is_none());
    }

    #[test]
    fn mcp_with_an_origin_receives_the_transport_rejection() {
        for method in [
            Method::GET,
            Method::HEAD,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ] {
            let mut req = request(method, "/mcp?migration=1");
            req.headers_mut()
                .insert(header::ORIGIN, "".parse().unwrap());
            let response = mcp_origin_rejection(&req).unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
            assert!(
                !response
                    .headers()
                    .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            );
        }
    }

    #[test]
    fn mcp_origin_policy_only_applies_to_routed_requests_with_an_origin() {
        assert!(mcp_origin_rejection(&request(Method::GET, "/mcp")).is_none());
        for (method, uri) in [(Method::OPTIONS, "/mcp/"), (Method::TRACE, "/mcp")] {
            let mut req = request(method, uri);
            req.headers_mut()
                .insert(header::ORIGIN, "https://browser.example".parse().unwrap());
            assert!(mcp_origin_rejection(&req).is_none());
        }
    }
}
