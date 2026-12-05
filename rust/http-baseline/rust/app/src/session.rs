use axum::body::{Body, Bytes, HttpBody, to_bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::{cors, original::Original};

pub const PATH: &str = "/api/auth/session";

// Keep the HTTP contract's field order for byte-compatible bodies and Content-Length.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AuthDescriptor {
    policy: &'static str,
    bootstrap_methods: &'static [&'static str],
    session_methods: &'static [&'static str],
    session_cookie_name: String,
    server_update_scope: &'static str,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Desktop,
    Web,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionConfig {
    local_trace_protocol_version: Option<u32>,
    untraced_protocol_version: Option<u32>,
    mode: Mode,
    host: Option<String>,
    port: u16,
    state_dir: String,
    development: bool,
    environment_id: Option<String>,
}

impl SessionConfig {
    fn descriptor(&self) -> Option<AuthDescriptor> {
        let remote = self.host.as_ref().is_some_and(|host| {
            let host = host.to_ascii_lowercase();
            let host = host.strip_prefix('[').unwrap_or(&host);
            let host = host.strip_suffix(']').unwrap_or(host).trim_end_matches('.');
            host != "localhost"
                && host != "::1"
                && !host
                    .parse::<std::net::Ipv4Addr>()
                    .is_ok_and(|ip| ip.is_loopback())
        });
        let (policy, bootstrap_methods, session_cookie_name): (_, &[_], _) = match self.mode {
            Mode::Desktop => (
                if remote {
                    "remote-reachable"
                } else {
                    "desktop-managed-local"
                },
                if remote {
                    &["desktop-bootstrap", "one-time-token"]
                } else {
                    &["desktop-bootstrap"]
                },
                format!("t3_session_{}", self.port),
            ),
            Mode::Web => {
                let stable_remote = remote && !self.development;
                let key = if stable_remote {
                    self.environment_id.as_deref()?
                } else {
                    &self.state_dir
                };
                let hash = format!("{:x}", Sha256::digest(key.as_bytes()));
                let hash = &hash[..12];
                (
                    if remote {
                        "remote-reachable"
                    } else {
                        "loopback-browser"
                    },
                    &["one-time-token"],
                    if stable_remote {
                        format!("t3_session_{hash}")
                    } else {
                        format!("t3_session_{}_{hash}", self.port)
                    },
                )
            }
        };
        Some(AuthDescriptor {
            policy,
            bootstrap_methods,
            session_methods: &[
                "browser-session-cookie",
                "bearer-access-token",
                "dpop-access-token",
            ],
            session_cookie_name,
            server_update_scope: "environment:maintain",
        })
    }
}

pub struct AnonymousSession {
    trace: Option<crate::trace_pipe::Sender>,
    public_protocol: Option<u32>,
    original: Original,
    body: Bytes,
    headers: HeaderMap,
    browser_origins: Option<Arc<[String]>>,
}

impl AnonymousSession {
    pub async fn load(
        original: Original,
        browser_origins: Option<Arc<[String]>>,
        config: Option<SessionConfig>,
        trace: Option<crate::trace_pipe::Sender>,
    ) -> Option<Self> {
        if std::env::var_os("RUST_ANYTHING_UNIT_ANONYMOUS_SESSION").as_deref()
            == Some("original".as_ref())
        {
            return None;
        }
        let public_protocol = config
            .as_ref()
            .filter(|config| !config.development)
            .and_then(|config| {
                config
                    .untraced_protocol_version
                    .or_else(|| trace.as_ref().and(config.local_trace_protocol_version))
            })
            .filter(|_| {
                browser_origins
                    .as_deref()
                    .is_some_and(|origins| origins.is_empty())
            });
        let descriptor = config.and_then(|config| config.descriptor());
        let (headers, body) = if let (Some(auth), Some(origins)) = (descriptor, &browser_origins) {
            configured_response(auth, origins)?
        } else {
            tokio::time::timeout(Duration::from_secs(5), load_response(&original))
                .await
                .ok()??
        };
        Some(Self {
            trace,
            public_protocol,
            original,
            body,
            headers,
            browser_origins,
        })
    }
}

fn configured_response(auth: AuthDescriptor, origins: &[String]) -> Option<(HeaderMap, Bytes)> {
    #[derive(Serialize)]
    struct Session {
        authenticated: bool,
        auth: AuthDescriptor,
    }
    let body = serde_json::to_vec(&Session {
        authenticated: false,
        auth,
    })
    .ok()?;
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_LENGTH, body.len().into());
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    headers.insert(
        header::VARY,
        HeaderValue::from_static(if origins.is_empty() {
            "Accept-Encoding"
        } else {
            "Accept-Encoding, Origin"
        }),
    );
    Some((headers, body.into()))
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
    if !session.original.is_running() {
        return next.run(request).await;
    }
    if let Some(version) = session.public_protocol
        && let Some(response) = anonymous_rejection(&request, version, session.trace.as_ref())
    {
        return response;
    }
    if !eligible(&request) {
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

fn anonymous_rejection(
    request: &Request,
    version: u32,
    traces: Option<&crate::trace_pipe::Sender>,
) -> Option<Response> {
    let path = match (request.method(), request.uri().path()) {
        (&Method::GET, "/ws") => "/ws",
        (&Method::POST, "/api/auth/websocket-ticket") => "/api/auth/websocket-ticket",
        (&Method::POST, "/api/auth/websocket-ticket/rpc") => "/api/auth/websocket-ticket/rpc",
        (&Method::POST, "/api/auth/websocket-ticket/media") => "/api/auth/websocket-ticket/media",
        _ => return None,
    };
    let start = std::time::SystemTime::now();
    let socket = path == "/ws";
    if request.uri().authority().is_some() {
        return None;
    }
    // Forward credentials, trace propagation and unrecognized negotiation to the full router.
    if request.headers().keys().any(|name| {
        !matches!(
            name.as_str(),
            "host"
                | "user-agent"
                | "accept"
                | "accept-language"
                | "accept-encoding"
                | "origin"
                | "content-type"
                | "content-length"
                | "connection"
                | "sec-fetch-mode"
                | "sec-websocket-version"
                | "sec-websocket-key"
                | "sec-websocket-extensions"
                | "upgrade"
        )
    }) || request
        .headers()
        .get_all(header::ACCEPT)
        .iter()
        .any(|value| value != "*/*" && value != "application/json")
        || request
            .headers()
            .get_all(header::ACCEPT_ENCODING)
            .iter()
            .any(|value| {
                !matches!(
                    value.as_bytes(),
                    b"identity" | b"gzip, deflate" | b"gzip, deflate, br" | b"br, gzip, deflate"
                )
            })
    {
        return None;
    }
    let incompatible = if socket {
        if !request.body().is_end_stream()
            || !request
                .headers()
                .get(header::UPGRADE)?
                .as_bytes()
                .eq_ignore_ascii_case(b"websocket")
            || !request
                .headers()
                .get(header::CONNECTION)?
                .as_bytes()
                .eq_ignore_ascii_case(b"upgrade")
            || request.headers().get("sec-websocket-version")? != "13"
            || !request.headers().contains_key("sec-websocket-key")
        {
            return None;
        }
        match request.uri().query() {
            None => true,
            Some(query) => {
                // Additional parameters can carry a WebSocket ticket or a DPoP proof.
                let value = query.strip_prefix("orchestrationProtocol=")?;
                if !value.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                value != version.to_string()
            }
        }
    } else {
        if request.uri().query().is_some() || request.headers().contains_key(header::UPGRADE) {
            return None;
        }
        false
    };
    let mut ids = [0; 24];
    getrandom::fill(&mut ids).ok()?;
    let trace_id = format!("{:032x}", u128::from_be_bytes(ids[..16].try_into().ok()?));
    let (status, body) = if incompatible {
        (
            StatusCode::UPGRADE_REQUIRED,
            format!(
                r#"{{"code":"orchestration_protocol_incompatible","message":"Update this client to one that supports orchestration protocol {version}.","orchestrationProtocolVersion":{version}}}"#
            ),
        )
    } else {
        (
            StatusCode::UNAUTHORIZED,
            format!(
                r#"{{"_tag":"EnvironmentAuthInvalidError","code":"auth_invalid","reason":"missing_credential","traceId":"{trace_id}"}}"#
            ),
        )
    };
    if let Some(sender) = traces {
        sender
            .try_send(crate::trace_pipe::HttpSpan {
                trace_id,
                span_id: format!("{:016x}", u64::from_be_bytes(ids[16..].try_into().ok()?)),
                path,
                status: status.as_u16(),
                start: crate::trace_pipe::epoch_ns(start)?,
                end: crate::trace_pipe::epoch_ns(std::time::SystemTime::now().max(start))?,
            })
            .ok()?;
    }
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CONTENT_LENGTH, body.len())
        .header(header::VARY, "Accept-Encoding")
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .body(Body::from(body))
        .ok()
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

    fn config(mode: Mode, host: Option<&str>, development: bool) -> SessionConfig {
        SessionConfig {
            local_trace_protocol_version: None,
            untraced_protocol_version: Some(2),
            mode,
            host: host.map(str::to_owned),
            port: 3773,
            state_dir: "fixture-dir".into(),
            development,
            environment_id: Some("fixture-id".into()),
        }
    }

    #[test]
    fn matches_web_and_desktop_policy_and_cookie_scoping() {
        for host in [None, Some("LOCALHOST."), Some("[::1]"), Some("127.255.0.1")] {
            let auth = config(Mode::Web, host, false).descriptor().unwrap();
            assert_eq!(auth.policy, "loopback-browser");
            assert_eq!(auth.session_cookie_name, "t3_session_3773_05fcfe8006db");
            let auth = config(Mode::Desktop, host, false).descriptor().unwrap();
            assert_eq!(auth.policy, "desktop-managed-local");
            assert_eq!(auth.bootstrap_methods, ["desktop-bootstrap"]);
            assert_eq!(auth.session_cookie_name, "t3_session_3773");
        }
        for host in [
            "",
            "::",
            "0.0.0.0",
            "example.org",
            "127.0.0.01",
            "0:0:0:0:0:0:0:1",
        ] {
            for dev in [true, false] {
                let auth = config(Mode::Web, Some(host), dev).descriptor().unwrap();
                assert_eq!(auth.policy, "remote-reachable");
                assert_eq!(auth.bootstrap_methods, ["one-time-token"]);
                assert_eq!(
                    auth.session_cookie_name,
                    if dev {
                        "t3_session_3773_05fcfe8006db"
                    } else {
                        "t3_session_5cfc39c97116"
                    }
                );
            }
            let auth = config(Mode::Desktop, Some(host), false)
                .descriptor()
                .unwrap();
            assert_eq!(auth.policy, "remote-reachable");
            assert_eq!(
                auth.bootstrap_methods,
                ["desktop-bootstrap", "one-time-token"]
            );
            assert_eq!(auth.session_cookie_name, "t3_session_3773");
        }
    }

    #[test]
    fn configured_response_matches_the_recorded_http_contract() {
        let fixture = include_str!("../../app-cases/http/anonymous-session.body")
            .trim_end()
            .replace("t3_session_[..]_[..]", "t3_session_3773_05fcfe8006db");
        let auth = config(Mode::Web, None, false).descriptor().unwrap();
        let (headers, body) = configured_response(auth, &[]).unwrap();
        assert_eq!(body.as_ref(), fixture.as_bytes());
        assert_eq!(headers[header::CONTENT_LENGTH], fixture.len().to_string());
        assert_eq!(headers[header::VARY], "Accept-Encoding");
        assert_eq!(headers[header::CONTENT_TYPE], "application/json");
        assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
    }

    fn request(method: Method, path: &str) -> Request {
        Request::builder()
            .method(method)
            .uri(path)
            .body(Body::empty())
            .unwrap()
    }

    #[test]
    fn only_unambiguous_unauthenticated_ticket_requests_are_rejected_locally() {
        for path in [
            "/api/auth/websocket-ticket",
            "/api/auth/websocket-ticket/rpc",
            "/api/auth/websocket-ticket/media",
        ] {
            assert_eq!(
                anonymous_rejection(&request(Method::POST, path), 2, None)
                    .unwrap()
                    .status(),
                StatusCode::UNAUTHORIZED
            );
            for name in [
                "authorization",
                "cookie",
                "dpop",
                "traceparent",
                "b3",
                "x-b3-traceid",
                "expect",
            ] {
                let mut req = request(Method::POST, path);
                req.headers_mut().insert(name, HeaderValue::from_static(""));
                assert!(anonymous_rejection(&req, 2, None).is_none());
            }
        }
        for path in [
            "/api/auth/ws-ticket",
            "/api/auth/websocket-ticket/unknown",
            "/api/auth/websocket-ticket?wsTicket=test",
        ] {
            assert!(anonymous_rejection(&request(Method::POST, path), 2, None).is_none());
        }
    }

    #[test]
    fn socket_protocol_precedes_auth_and_all_other_query_fields_delegate() {
        for (path, expected) in [
            ("/ws", Some(StatusCode::UPGRADE_REQUIRED)),
            (
                "/ws?orchestrationProtocol=1",
                Some(StatusCode::UPGRADE_REQUIRED),
            ),
            (
                "/ws?orchestrationProtocol=2",
                Some(StatusCode::UNAUTHORIZED),
            ),
            ("/ws?orchestrationProtocol=2&wsTicket=ticket", None),
            ("/ws?orchestrationProtocol=2&dpop=proof", None),
            ("/ws?wsTicket=ticket", None),
        ] {
            let mut req = request(Method::GET, path);
            assert!(anonymous_rejection(&req, 2, None).is_none());
            for (name, value) in [
                ("connection", "Upgrade"),
                ("upgrade", "websocket"),
                ("sec-websocket-version", "13"),
                ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="),
            ] {
                req.headers_mut()
                    .insert(name, HeaderValue::from_static(value));
            }
            assert_eq!(
                anonymous_rejection(&req, 2, None).map(|res| res.status()),
                expected
            );
            req.headers_mut()
                .insert(header::COOKIE, HeaderValue::from_static("session=test"));
            assert!(anonymous_rejection(&req, 2, None).is_none());
        }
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
