use std::convert::Infallible;
use std::sync::Arc;

use axum::body::{Body, Bytes, HttpBody};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header, uri::Authority};
use axum::middleware::Next;
use axum::response::Response;
use futures_util::stream::empty;
use serde::Deserialize;

use crate::{cors, original::Original, static_assets};

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DevRedirectConfig {
    pub dev_redirect_origin: Option<String>,
    #[serde(default)]
    pub dev_proxied_path_prefixes: Vec<String>,
}

pub struct DevRedirect {
    pub original: Original,
    pub origin: String,
    pub browser_origins: Arc<[String]>,
    pub proxied_path_prefixes: Vec<String>,
}

pub async fn handle_dev_redirect(
    State(redirect): State<Arc<DevRedirect>>,
    request: Request,
    next: Next,
) -> Response {
    match redirect.response(&request) {
        Some(response) => response,
        None => next.run(request).await,
    }
}

impl DevRedirect {
    fn response(&self, request: &Request) -> Option<Response> {
        let target = redirect_target(request, &self.proxied_path_prefixes)?;
        if !self.original.is_running() {
            return None;
        }
        let mut response = Response::builder()
            .status(StatusCode::FOUND)
            .header(header::LOCATION, redirect_location(&self.origin, target)?)
            .header(header::VARY, "Origin")
            // Node writes the redirect without a Content-Length.
            .body(Body::from_stream(empty::<Result<Bytes, Infallible>>()))
            .ok()?;
        cors::apply_browser_origin(
            response.headers_mut(),
            request.headers(),
            &self.browser_origins,
        )?;
        Some(response)
    }
}

fn redirect_target<'a>(request: &'a Request, proxied_path_prefixes: &[String]) -> Option<&'a str> {
    let uri = request.uri();
    let headers = request.headers();
    if !matches!(*request.method(), Method::GET | Method::HEAD)
        || !request.body().is_end_stream()
        || uri.scheme().is_some()
        || uri.authority().is_some()
        || headers.contains_key(header::EXPECT)
        || headers.contains_key(header::UPGRADE)
        || !loopback_host(headers)
        || !headers.get_all(header::CONNECTION).iter().all(|value| {
            value.as_bytes().eq_ignore_ascii_case(b"keep-alive")
                || value.as_bytes().eq_ignore_ascii_case(b"close")
        })
    {
        return None;
    }
    if !redirectable_path(uri.path(), proxied_path_prefixes) {
        return None;
    }
    Some(uri.path_and_query()?.as_str())
}

fn redirect_location(origin: &str, target: &str) -> Option<String> {
    let mut url = url::Url::parse(origin).ok()?;
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    url.set_path(path);
    url.set_query((!query.is_empty()).then_some(query));
    Some(url.into())
}

fn redirectable_path(path: &str, proxied_path_prefixes: &[String]) -> bool {
    let Some(relative) = path.strip_prefix('/') else {
        return false;
    };
    if proxied_path_prefixes.iter().any(|prefix| {
        path.split_at_checked(prefix.len())
            .is_some_and(|(head, tail)| {
                head.eq_ignore_ascii_case(prefix) && (tail.is_empty() || tail.starts_with('/'))
            })
    }) {
        return false;
    }
    if static_assets::is_spa_path(relative) {
        return true;
    }
    // Older backend launchers omit the prefixes, so only known browser pages qualify.
    !proxied_path_prefixes.is_empty()
        && relative
            .strip_suffix('/')
            .unwrap_or(relative)
            .split('/')
            .all(|segment| {
                !matches!(segment, "" | "." | "..")
                    && segment.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric()
                            || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'@')
                    })
            })
}

fn loopback_host(headers: &HeaderMap) -> bool {
    let mut hosts = headers.get_all(header::HOST).iter();
    let Some(value) = hosts.next().and_then(|host| host.to_str().ok()) else {
        return false;
    };
    let Ok(authority) = value.parse::<Authority>() else {
        return false;
    };
    let host = authority.host();
    hosts.next().is_none()
        && (matches!(host, "127.0.0.1" | "[::1]") || host.eq_ignore_ascii_case("localhost"))
        && value.strip_prefix(host).is_some_and(|suffix| {
            suffix.is_empty()
                || suffix.strip_prefix(':').is_some_and(|port| {
                    port.bytes().all(|byte| byte.is_ascii_digit()) && port.parse::<u16>().is_ok()
                })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(method: Method, uri: &str, host: &str) -> Request {
        Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, host)
            .body(Body::empty())
            .unwrap()
    }

    #[test]
    fn keeps_raw_path_and_query_for_loopback_browser_requests() {
        let target = "/settings/projects/?project=env%3Afixture&tab=all";
        for host in [
            "localhost",
            "LOCALHOST:3000",
            "127.0.0.1:3000",
            "[::1]:3000",
        ] {
            let req = request(Method::HEAD, target, host);
            assert_eq!(redirect_target(&req, &[]), Some(target), "{host}");
        }
    }

    #[test]
    fn vite_paths_preserve_proxied_namespaces_and_delegate_ambiguous_spelling() {
        let prefixes = ["/api", "/oauth", "/.well-known", "/ws", "/mcp"].map(str::to_owned);
        for path in [
            "/@vite/client",
            "/@react-refresh",
            "/src/main.tsx",
            "/node_modules/.vite/deps/react.js",
            "/apiary",
        ] {
            assert!(redirectable_path(path, &prefixes), "{path}");
        }
        for path in [
            "/api",
            "/API/auth/session",
            "/oauth/mcp/authorize",
            "/.well-known/t3/environment",
            "/ws/voice",
            "/mcp",
            "/%61pi/auth/session",
            "/api;ignored/auth/session",
            "/src/../api/auth/session",
            "//api/auth/session",
            "/src\\main.tsx",
            "/@fs/C:/work/main.tsx",
        ] {
            assert!(!redirectable_path(path, &prefixes), "{path}");
        }
        assert!(redirectable_path("/pair", &[]));
        assert!(!redirectable_path("/@vite/client", &[]));
    }

    #[test]
    fn delegates_ambiguous_hosts_and_targets() {
        for host in [
            "migration.example",
            "127.1",
            "localhost:65536",
            "user@localhost",
            "localhost:",
        ] {
            assert_eq!(
                redirect_target(&request(Method::GET, "/pair", host), &[]),
                None,
                "{host}"
            );
        }
        for path in [
            "/api/session",
            "/oauth/mcp/authorize",
            "/pair//",
            "http://localhost/pair",
        ] {
            assert_eq!(
                redirect_target(&request(Method::GET, path, "localhost"), &[]),
                None,
                "{path}"
            );
        }
        let mut req = request(Method::GET, "/pair", "localhost");
        req.headers_mut()
            .append(header::HOST, "localhost".parse().unwrap());
        assert_eq!(redirect_target(&req, &[]), None);
    }

    #[test]
    fn normalizes_the_query_without_changing_the_configured_origin() {
        for (target, expected) in [
            ("/pair?", "https://dev.example/pair"),
            (
                "/pair?id='a'&p=%2F",
                "https://dev.example/pair?id=%27a%27&p=%2F",
            ),
            (
                "/pair?////other.example",
                "https://dev.example/pair?////other.example",
            ),
        ] {
            assert_eq!(
                redirect_target(&request(Method::GET, target, "localhost"), &[]),
                Some(target)
            );
            assert_eq!(
                redirect_location("https://dev.example", target).as_deref(),
                Some(expected)
            );
        }
    }
}
