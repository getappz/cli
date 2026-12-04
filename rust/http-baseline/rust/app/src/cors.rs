use axum::extract::Request;
use axum::http::{Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

const MCP_HTTP_PATH: &str = "/mcp";

pub fn uses_packaged_policy() -> bool {
    // The loopback launcher can enable credentialed CORS through either of these settings.
    std::env::var_os("VITE_DEV_SERVER_URL").is_none()
        && std::env::var_os("T3CODE_MIGRATION_WS_TEST_TOKEN").is_none()
        && std::env::var_os("RUST_ANYTHING_UNIT_BROWSER_CORS").as_deref()
            != Some("original".as_ref())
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

pub async fn handle_preflight(request: Request, next: Next) -> Response {
    match packaged_preflight(&request) {
        Some(response) => response,
        None => next.run(request).await,
    }
}

fn packaged_preflight(request: &Request) -> Option<Response> {
    // /mcp applies its own Origin policy, including when the URL has a query string.
    if request.method() != Method::OPTIONS || request.uri().path() == MCP_HTTP_PATH {
        return None;
    }

    Some(
        (
            StatusCode::NO_CONTENT,
            [
                (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
                (header::ACCESS_CONTROL_ALLOW_METHODS, "GET, POST, OPTIONS"),
                (
                    header::ACCESS_CONTROL_ALLOW_HEADERS,
                    "authorization,b3,traceparent,content-type,dpop,x-t3-orchestration-protocol",
                ),
                (header::ACCESS_CONTROL_MAX_AGE, "600"),
            ],
        )
            .into_response(),
    )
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
        let response = packaged_preflight(&request(Method::OPTIONS, "/api/auth/session")).unwrap();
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
        assert!(packaged_preflight(&request(Method::OPTIONS, "/mcp?migration=1")).is_none());
        assert!(packaged_preflight(&request(Method::GET, "/api/auth/session")).is_none());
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
