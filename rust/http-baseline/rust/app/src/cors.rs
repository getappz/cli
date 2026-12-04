use axum::extract::Request;
use axum::http::{Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

pub fn uses_packaged_policy() -> bool {
    // The loopback launcher can enable credentialed CORS through either of these settings.
    std::env::var_os("VITE_DEV_SERVER_URL").is_none()
        && std::env::var_os("T3CODE_MIGRATION_WS_TEST_TOKEN").is_none()
        && std::env::var_os("RUST_ANYTHING_UNIT_BROWSER_CORS").as_deref()
            != Some("original".as_ref())
}

pub async fn handle_preflight(request: Request, next: Next) -> Response {
    match packaged_preflight(&request) {
        Some(response) => response,
        None => next.run(request).await,
    }
}

fn packaged_preflight(request: &Request) -> Option<Response> {
    // /mcp applies its own Origin policy, including when the URL has a query string.
    if request.method() != Method::OPTIONS || request.uri().path() == "/mcp" {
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
    fn mcp_and_regular_requests_reach_the_upstream() {
        assert!(packaged_preflight(&request(Method::OPTIONS, "/mcp?migration=1")).is_none());
        assert!(packaged_preflight(&request(Method::GET, "/api/auth/session")).is_none());
    }
}
