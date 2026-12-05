use std::ffi::OsString;
use std::io::Write;
use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri, Version, header, uri};
use axum::response::{IntoResponse, Response};
use hyper::body::Incoming;
use hyper::upgrade::{OnUpgrade, on};
use hyper_util::client::legacy::{Client, connect::HttpConnector};
use hyper_util::rt::{TokioExecutor, TokioIo};

#[cfg(test)]
#[path = "streaming_tests.rs"]
mod streaming_tests;

pub(crate) const ROOT: &str = match option_env!("RUST_ANYTHING_REPO") {
    Some(root) => root,
    None => concat!(env!("CARGO_MANIFEST_DIR"), "/../.."),
};
const NODE: &str = "node";
const LAUNCH_ORIGINAL: &str = "launch-original.mjs";
const RUN: &[&str] = &[NODE, LAUNCH_ORIGINAL, "{port}"];
const FALLBACK_LOG: &str = "RUST_ANYTHING_FALLBACK_LOG";
const FRONTEND_TOKEN: &str = "x-t3-rust-frontend-token";
const FRONTEND_PEER: &str = "x-t3-rust-frontend-peer-address";

fn resolve(word: &str, port: u16) -> OsString {
    let word = word.replace("{port}", &port.to_string());
    if word.starts_with('-') {
        return word.into();
    }
    let path = Path::new(ROOT).join(&word);
    let looks_like_path = word.contains('/') || word.contains('\\') || path.is_file();
    if looks_like_path && path.exists() {
        return std::path::absolute(&path).unwrap_or(path).into_os_string();
    }
    word.into()
}

fn log() -> Option<std::fs::File> {
    let path = std::env::var_os(FALLBACK_LOG)?;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok()
}

/// Tells `rust-anything app replay` this build counts its fallbacks, even when it makes none.
pub fn report_fallbacks() {
    let _ = log();
}

/// The original server, started on a free port of its own.
#[derive(Clone)]
pub struct Original {
    authority: uri::Authority,
    client: Client<HttpConnector, Body>,
    upgrade_client: Client<HttpConnector, Body>,
    child: Arc<Mutex<Option<Child>>>,
    frontend_token: Option<HeaderValue>,
}

impl Original {
    pub async fn start() -> (Self, Option<crate::session::SessionConfig>) {
        let port = TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .map(|a| a.port())
            .expect("a free port");
        let (program, rest) = RUN.split_first().expect("the original's command");
        let config_file = tempfile::NamedTempFile::new().ok();
        let mut command = Command::new(resolve(program, port));
        if let Some(file) = &config_file {
            command.env("T3CODE_MIGRATION_SESSION_CONFIG_FILE", file.path());
        } else {
            command.env_remove("T3CODE_MIGRATION_SESSION_CONFIG_FILE");
        }
        let mut child = command
            .args(rest.iter().map(|w| resolve(w, port)))
            .args(std::env::args_os().skip(1))
            .current_dir(ROOT)
            .env("PORT", port.to_string())
            .env_remove(FALLBACK_LOG)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .expect("starting the original");
        let deadline = Instant::now() + Duration::from_secs(170);
        while tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_err()
        {
            if let Ok(Some(status)) = child.try_wait() {
                panic!("the original exited ({status}) before listening on port {port}");
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the original did not listen on port {port}");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let config = config_file.and_then(|file| serde_json::from_reader(file.as_file()).ok());
        (Self::for_port(port, Some(child)), config)
    }

    fn for_port(port: u16, child: Option<Child>) -> Self {
        Self {
            authority: format!("127.0.0.1:{port}")
                .parse()
                .expect("a loopback address"),
            client: Client::builder(TokioExecutor::new()).build_http(),
            // The backend ends a rejected upgrade's socket after flushing its HTTP response.
            upgrade_client: Client::builder(TokioExecutor::new())
                .pool_max_idle_per_host(0)
                .build_http(),
            child: Arc::new(Mutex::new(child)),
            frontend_token: None,
        }
    }

    pub fn attach(port: u16, mut token: HeaderValue) -> Self {
        let mut original = Self::for_port(port, None);
        token.set_sensitive(true);
        original.frontend_token = Some(token);
        original
    }

    fn target_uri(&self, path: &str) -> Result<Uri, axum::http::Error> {
        Uri::builder()
            .scheme("http")
            .authority(self.authority.clone())
            .path_and_query(path)
            .build()
    }

    pub async fn probe_anonymous_session(&self) -> Option<Response> {
        let mut request = Request::builder()
            .uri(self.target_uri(crate::session::PATH).ok()?)
            .header(header::ACCEPT_ENCODING, "br, gzip, deflate")
            .body(Body::empty())
            .ok()?;
        if let Some(token) = &self.frontend_token {
            request.headers_mut().insert(FRONTEND_TOKEN, token.clone());
        }
        let mut response = self.client.request(request).await.ok()?;
        strip_connection_headers(response.headers_mut(), false);
        Some(response.map(Body::new))
    }

    pub async fn is_ready(&self) -> bool {
        let Some(token) = self.frontend_token.as_ref() else {
            return false;
        };
        let Ok(uri) = self.target_uri("/.well-known/t3/environment") else {
            return false;
        };
        let Ok(request) = Request::builder()
            .uri(uri)
            .header(FRONTEND_TOKEN, token)
            .body(Body::empty())
        else {
            return false;
        };
        self.client
            .request(request)
            .await
            .is_ok_and(|response| response.status().is_success())
    }

    pub fn is_running(&self) -> bool {
        self.frontend_token.is_some()
            || self.child.lock().is_ok_and(|mut child| {
                matches!(child.as_mut().map(Child::try_wait), Some(Ok(None)))
            })
    }

    pub fn stop(&self) {
        if let Ok(mut slot) = self.child.lock()
            && let Some(mut child) = slot.take()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Sends the request to the original and passes its answer through. Each call is one fallback.
pub async fn proxy(State(original): State<Original>, mut req: Request) -> Response {
    let websocket = req
        .headers()
        .get(header::UPGRADE)
        .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"websocket"));
    let upgrade = websocket.then(|| on(&mut req));
    let handshake = if websocket && original.frontend_token.is_some() {
        crate::websocket::Handshake::prepare(&mut req)
    } else {
        None
    };
    if let Some(mut file) = log() {
        let _ = writeln!(file, "{} {}", req.method(), req.uri().path());
    }
    let target = req
        .uri()
        .path_and_query()
        .map_or("/", uri::PathAndQuery::as_str);
    let Ok(uri) = original.target_uri(target) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    *req.uri_mut() = uri;
    *req.version_mut() = Version::HTTP_11;
    strip_connection_headers(req.headers_mut(), websocket);
    if let Some(token) = &original.frontend_token {
        let peer = req
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|peer| peer.0.ip().to_string());
        req.headers_mut().remove(FRONTEND_PEER);
        if let Some(peer) = peer
            .as_deref()
            .and_then(|peer| HeaderValue::from_str(peer).ok())
        {
            req.headers_mut().insert(FRONTEND_PEER, peer);
        }
        req.headers_mut().insert(FRONTEND_TOKEN, token.clone());
    } else {
        req.headers_mut().remove(header::HOST);
    }

    let client = if websocket {
        &original.upgrade_client
    } else {
        &original.client
    };
    match client.request(req).await {
        Ok(mut answer) if answer.status() == StatusCode::SWITCHING_PROTOCOLS => {
            let Some(downstream) = upgrade else {
                return StatusCode::BAD_GATEWAY.into_response();
            };
            let native_frames =
                handshake.is_some() && crate::websocket::supports_frames(answer.headers());
            if handshake.is_some_and(|handshake| !handshake.finish(answer.headers_mut())) {
                return StatusCode::BAD_GATEWAY.into_response();
            }
            relay_websocket(answer, downstream, native_frames)
        }
        Ok(mut answer) => {
            strip_connection_headers(answer.headers_mut(), false);
            answer.map(Body::new)
        }
        Err(_) => (
            StatusCode::BAD_GATEWAY,
            "front door: the original did not answer",
        )
            .into_response(),
    }
}

fn strip_connection_headers(headers: &mut HeaderMap, websocket: bool) {
    let connection_headers: Vec<_> = headers
        .get_all(header::CONNECTION)
        .iter()
        .flat_map(|value| value.as_bytes().split(|&byte| byte == b','))
        .filter_map(|name| HeaderName::from_bytes(name.trim_ascii()).ok())
        .collect();
    for name in connection_headers {
        if !websocket || name != header::UPGRADE {
            headers.remove(name);
        }
    }
    for name in [
        header::CONNECTION,
        header::TRANSFER_ENCODING,
        header::TE,
        header::PROXY_AUTHENTICATE,
        header::PROXY_AUTHORIZATION,
        HeaderName::from_static("keep-alive"),
        HeaderName::from_static("proxy-connection"),
    ] {
        headers.remove(name);
    }
    if websocket {
        headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
    } else {
        headers.remove(header::UPGRADE);
    }
}

fn relay_websocket(
    mut answer: hyper::Response<Incoming>,
    downstream: OnUpgrade,
    native_frames: bool,
) -> Response {
    strip_connection_headers(answer.headers_mut(), true);
    let upstream = on(&mut answer);
    tokio::spawn(async move {
        if let Ok((upstream, downstream)) = tokio::try_join!(upstream, downstream) {
            if native_frames {
                let _ =
                    crate::websocket::relay(TokioIo::new(upstream), TokioIo::new(downstream)).await;
                return;
            }
            let _ = tokio::io::copy_bidirectional(
                &mut TokioIo::new(upstream),
                &mut TokioIo::new(downstream),
            )
            .await;
        }
    });
    answer.map(|_| Body::empty())
}

/// Ctrl-C or SIGTERM: stop taking requests and finish the open ones.
pub async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("a SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
