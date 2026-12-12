use super::*;
use axum::http::HeaderValue;
use axum::middleware::Next;

pub(super) struct Development {
    url: url::Url,
    origins: Vec<String>,
}

impl Development {
    pub(super) fn new(url: url::Url) -> Self {
        let mut origins = vec![
            url.origin().ascii_serialization(),
            "t3code://app".into(),
            "t3code-dev://app".into(),
        ];
        let extra_origins = env::var("T3CODE_DEV_ALLOWED_ORIGINS").unwrap_or_default();
        origins.extend(
            extra_origins
                .split(',')
                .map(str::trim)
                .filter(|origin| !origin.is_empty())
                .map(str::to_owned),
        );
        Self { url, origins }
    }

    pub(super) fn redirect(&self, request: &Request) -> Option<Response> {
        let target = request.uri().path_and_query()?.as_str();
        let host = request.headers().get(header::HOST)?.to_str().ok()?;
        let host = host.parse::<axum::http::uri::Authority>().ok()?;
        let current = url::Url::parse(&format!("http://{host}{target}")).ok()?;
        if ["/api", "/oauth", "/.well-known", "/ws", "/mcp"]
            .iter()
            .any(|prefix| {
                current.path() == *prefix
                    || current
                        .path()
                        .strip_prefix(prefix)
                        .is_some_and(|rest| rest.starts_with('/'))
            })
        {
            return Some((StatusCode::NOT_FOUND, "Not Found").into_response());
        }
        if !matches!(
            current.host_str(),
            Some("127.0.0.1" | "[::1]" | "localhost")
        ) {
            return None;
        }
        let mut location = self.url.clone();
        location.set_path(current.path());
        location.set_query(current.query().filter(|query| !query.is_empty()));
        location.set_fragment(current.fragment());
        Some((StatusCode::FOUND, [(header::LOCATION, location.as_str())]).into_response())
    }
}

pub(super) fn waiting_for_build() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(header::CONTENT_TYPE, "text/html"), (header::RETRY_AFTER, "2")],
        "<!doctype html><meta http-equiv=\"refresh\" content=\"2\"><p>Waiting for the first web build. This page reloads by itself.</p>",
    ).into_response()
}

/// The browser policy: any origin, without credentials. A dev server instead names its
/// origins and allows cookies.
pub(super) async fn cors(
    State(dev): State<Option<Arc<Development>>>,
    request: Request,
    next: Next,
) -> Response {
    let mut origins = request.headers().get_all(header::ORIGIN).iter();
    let origin = origins.next().cloned();
    let single_origin = origins.next().is_none();
    if request.uri().path() == "/mcp" {
        return if dev.is_some() && origin.is_some() {
            StatusCode::FORBIDDEN.into_response()
        } else {
            next.run(request).await
        };
    }
    let mut response = if request.method() == Method::OPTIONS {
        (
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
            .into_response()
    } else {
        next.run(request).await
    };
    let headers = response.headers_mut();
    if dev.is_some() {
        headers.append(header::VARY, HeaderValue::from_static("Origin"));
    }
    if let (Some(dev), Some(origin)) = (dev, origin) {
        if single_origin
            && origin
                .to_str()
                .is_ok_and(|value| dev.origins.iter().any(|allowed| allowed == value))
        {
            headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        }
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
            HeaderValue::from_static("true"),
        );
    } else {
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            HeaderValue::from_static("*"),
        );
    }
    response
}
