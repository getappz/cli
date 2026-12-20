use axum::{
    Json, Router,
    body::Body,
    extract::{Request, State},
    http::{HeaderMap, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use rusqlite::Connection;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    env,
    ffi::OsString,
    fs,
    io::{self, Write},
    net::{Ipv4Addr, Ipv6Addr},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{Arc, OnceLock},
    time::{Duration, SystemTime},
};
use crate::observability::{self, Exit, Handoff, Kind, Span};
use tower::ServiceExt;
use tower_http::services::ServeFile;
use uuid::Uuid;
pub(crate) mod attachments;
pub(crate) mod auth;
pub(crate) mod acp_registry;
mod agent_sessions;
mod agent_tools;
pub(crate) use agent_sessions::repository_identity;
mod activity;
pub(crate) mod html_preview_theme;
mod connect_activity;
mod database_storage;
mod desktop_providers;
pub(crate) mod layout_commands;
mod workspace_entries;
pub(crate) mod workspace_files;
mod workspace_search;
mod development;
pub(crate) mod diagnostics;
pub(crate) mod editors;
mod gc;
mod git_branch;
mod git_branch_name;
mod forge_probe;
mod git_create_pr;
mod git_fetch;
mod git_message;
mod git_pr;
mod git_push;
mod git_stacked;
pub(crate) mod git_vcs;
mod keybindings;
mod lifecycle;
mod limit_sources;
mod link_pairing;
mod link_thread;
pub(crate) use keybindings::parse_lenient_json;
mod models;
mod npm_release;
mod otlp_check;
mod triage;
pub(crate) mod preview;
pub(crate) mod pull_request_ci;
pub(crate) mod pull_request_inbox;
pub(crate) mod pull_request_list;
pub(crate) mod pull_request_options;
pub(crate) mod pull_request_merge;
pub(crate) mod pull_request_read;
pub(crate) mod pull_request_review_guide;
pub(crate) mod pull_request_respond;
pub(crate) mod pull_request_review;
pub(crate) mod pull_request_update;
mod preview_sessions;
pub(crate) mod issues;
mod pull_requests;
pub(crate) use pull_requests::handle as pull_request_handle;
pub(crate) use pull_requests::create as pull_request_create;
pub(crate) use pull_requests::{snapshots as pull_request_snapshots, stack::stack as pull_request_stack};
pub(crate) mod managed_projects;
mod thread_workspace;
mod mcp_apps;
pub(crate) mod project_clones;
mod source_control;
pub(crate) use source_control::handle as handle_source_control;
pub(crate) mod rpc_config;
pub(crate) use rpc_config::{idle_compaction_mode, save_project_settings};
pub(crate) mod provider_configuration;
pub(crate) mod provider_secret_reference;
pub(crate) mod scheduled_tasks;
pub(crate) mod shell;
mod share;
pub(crate) mod storage_cleanup;
mod socket;
pub(crate) mod tailscale;
mod terminal;
mod thread_detail;
mod thread_find;
pub(crate) use thread_detail::{
    compact as compact_tool_output, tool_attachment, truncate as truncate_detail,
};
pub(crate) mod usage;
mod workflow_script;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const OPERATE_SCOPE: &str = "orchestration:operate";
const READ_SCOPE: &str = "orchestration:read";
const MCP_RESOURCE_METADATA: &str = "/.well-known/oauth-protected-resource/mcp";

struct Config {
    state_dir: PathBuf,
    host: String,
    port: Option<u16>,
    browser: bool,
    dev_url: Option<url::Url>,
    share: bool,
    tailscale_serve: bool,
    tailscale_serve_port: u16,
}

fn config(args: &[OsString], root: bool) -> Result<Config> {
    let mut host = env::var("T3CODE_HOST").unwrap_or_else(|_| "127.0.0.1".to_owned());
    let mut port = env::var("T3CODE_PORT")
        .ok()
        .map(|value| parse_port(&value))
        .transpose()?;
    let mut base = env::var_os("T3CODE_HOME");
    let mut dev_url = env::var("VITE_DEV_SERVER_URL")
        .ok()
        .map(|value| url::Url::parse(&value))
        .transpose()?;
    let mut no_browser = env::var("T3CODE_NO_BROWSER")
        .ok()
        .map(|value| boolean_literal(&value).ok_or("Invalid T3CODE_NO_BROWSER"))
        .transpose()?
        .unwrap_or_default();
    let mut tailscale_serve = env::var("T3CODE_TAILSCALE_SERVE")
        .ok()
        .map(|value| boolean_literal(&value).ok_or("Invalid T3CODE_TAILSCALE_SERVE"))
        .transpose()?
        .unwrap_or_default();
    let mut tailscale_serve_port = env::var("T3CODE_TAILSCALE_SERVE_PORT")
        .ok()
        .map(|value| parse_port(&value))
        .transpose()?
        .unwrap_or(tailscale::DEFAULT_SERVE_PORT);
    let mut share = false;
    let mut args = args.iter().peekable();
    let mut cwd = None;
    let mut positional_only = false;
    while let Some(raw) = args.next() {
        if !positional_only && raw == "--" {
            positional_only = true;
            continue;
        }
        if positional_only || !raw.to_string_lossy().starts_with('-') || raw == "-" {
            if cwd.replace(PathBuf::from(raw)).is_some() {
                return Err("Expected at most one workspace directory".into());
            }
            continue;
        }
        let raw = raw.to_str().ok_or("Invalid server argument")?;
        let (name, inline) = raw
            .split_once('=')
            .map_or((raw, None), |(k, v)| (k, Some(v)));
        let mut value = || {
            inline
                .map(OsString::from)
                .or_else(|| args.next().cloned())
                .ok_or_else(|| format!("Missing value for {name}"))
        };
        match name {
            "--host" => host = value()?.into_string().map_err(|_| "Invalid host")?,
            "--port" => port = Some(parse_port(value()?.to_str().ok_or("Invalid port")?)?),
            "--base-dir" => base = Some(value()?),
            "--dev-url" => dev_url = Some(url::Url::parse(value()?.to_str().ok_or("Invalid dev URL")?)?),
            "--no-browser" | "--no-no-browser" => {
                no_browser = boolean_flag(name, "--no-no-browser", inline, &mut args)?;
            }
            "--tailscale-serve" | "--no-tailscale-serve" => {
                tailscale_serve = boolean_flag(name, "--no-tailscale-serve", inline, &mut args)?;
            }
            "--tailscale-serve-port" => {
                tailscale_serve_port = parse_port(value()?.to_str().ok_or("Invalid port")?)?;
            }
            "--share" if inline.is_none() => share = true,
            "--mode" if value()? == "web" => {}
            _ => return Err(format!("Standalone serve does not support {raw}").into()),
        }
    }
    let state_dir = state_directory(base, dev_url.is_some())?;
    if let Some(cwd) = cwd {
        let cwd = cwd.to_str().map(normalize_cwd).unwrap_or(cwd);
        if !cwd.as_os_str().is_empty() {
            fs::create_dir_all(&cwd)?;
            env::set_current_dir(&cwd).map_err(|e| format!("Opening {}: {e}", cwd.display()))?;
        }
    }
    Ok(Config {
        state_dir,
        host,
        port,
        browser: root && !no_browser,
        dev_url,
        share,
        tailscale_serve,
        tailscale_serve_port,
    })
}

pub(crate) fn skills_state_dir(base: Option<OsString>) -> Result<PathBuf> {
    state_directory(
        base.or_else(|| env::var_os("T3CODE_HOME")),
        env::var_os("VITE_DEV_SERVER_URL").is_some(),
    )
}

fn state_directory(base: Option<OsString>, development: bool) -> Result<PathBuf> {
    let base = base.filter(|path| !path.to_string_lossy().trim().is_empty());
    let state = if development && base.is_none() { "dev" } else { "userdata" };
    let base = match base {
        Some(base) => match base.to_str() {
            Some(base) => crate::policy_cli::expand(base.trim()),
            None => PathBuf::from(base),
        },
        None => PathBuf::from(
            env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
                .ok_or("Missing home directory")?,
        )
        .join(".appz"),
    };
    Ok(std::path::absolute(base)?.join(state))
}

fn boolean_literal(value: &str) -> Option<bool> {
    match value {
        "true" | "yes" | "on" | "1" | "y" => Some(true),
        "false" | "no" | "off" | "0" | "n" => Some(false),
        _ => None,
    }
}

/// The value of a boolean flag, which may follow it as `=value` or as its own word; the `negated`
/// spelling takes none.
fn boolean_flag<'a>(
    name: &str,
    negated: &str,
    inline: Option<&str>,
    args: &mut std::iter::Peekable<impl Iterator<Item = &'a OsString>>,
) -> Result<bool> {
    let following = args.peek().and_then(|arg| arg.to_str()).and_then(boolean_literal);
    Ok(match (name == negated, inline, following) {
        (true, None, None) => false,
        (true, _, _) => return Err(format!("Negated {negated} does not accept a value").into()),
        (false, Some(literal), _) => {
            boolean_literal(literal).ok_or_else(|| format!("Invalid {name} value"))?
        }
        (false, None, Some(literal)) => {
            args.next();
            literal
        }
        (false, None, None) => true,
    })
}

fn normalize_cwd(cwd: &str) -> PathBuf {
    let cwd = cwd.trim_end();
    let trimmed = cwd.trim_start();
    let resolved = crate::policy_cli::expand(trimmed);
    if trimmed == cwd
        || matches!(trimmed, "." | "..")
        || resolved.has_root()
        || matches!(resolved.components().next(), Some(std::path::Component::Prefix(_)))
    {
        resolved
    } else {
        PathBuf::from(cwd)
    }
}

fn parse_port(text: &str) -> Result<u16> {
    if !text.bytes().all(|b| b.is_ascii_digit() || b"+-.Ee".contains(&b))
        || text.split_once('.').is_some_and(|(_, tail)| !tail.starts_with(|c: char| c.is_ascii_digit()))
    {
        return Err("Invalid port".into());
    }
    let number = text.parse::<f64>()?;
    if number.fract() != 0.0 || !(1.0..=f64::from(u16::MAX)).contains(&number) {
        return Err("Port must be an integer between 1 and 65535".into());
    }
    Ok(number as u16)
}

struct Ready {
    connect_dir: PathBuf,
    connector: Arc<crate::connect_cli::reachability::ConnectorState>,
    descriptor: Value,
    session: Value,
    rpc_config: Arc<Value>,
    lifecycle: lifecycle::Lifecycle,
    client: Option<PathBuf>,
    development: Option<Arc<development::Development>>,
    authority: Option<Arc<auth::Authority>>,
    codex: Option<Arc<crate::provider_run::CodexPool>>,
    preview: Option<Arc<preview::Preview>>,
}
mod trial;
type Shared = Arc<OnceLock<Ready>>;

async fn activity_publishing(dir: &Path) -> bool {
    let dir = dir.to_owned();
    tokio::task::spawn_blocking(move || {
        crate::connect_cli::relay::ActivityLink::load(&dir).is_ok_and(|link| link.is_some())
    })
    .await
    .unwrap_or_default()
}

fn rejection(request: &Request) -> Response {
    auth_rejection(request, None)
}

fn auth_rejection(request: &Request, failure: Option<&str>) -> Response {
    if failure == Some("replay_store") {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let presented = request.headers().contains_key(header::AUTHORIZATION)
        || request.headers().contains_key(header::COOKIE)
        || request.uri().query().is_some_and(|q| {
            url::form_urlencoded::parse(q.as_bytes()).any(|(k, _)| k == "wsTicket")
        });
    let reason = if presented {
        "invalid_credential"
    } else {
        "missing_credential"
    };
    let trace = Uuid::new_v4().simple().to_string();
    let mut body = json!({"_tag":"EnvironmentAuthInvalidError","code":"auth_invalid","reason":reason,"traceId":trace});
    if let Some(failure) = failure.filter(|reason| *reason != "invalid_credential") {
        body["dpopFailureReason"] = failure.into();
    }
    let mut response = (StatusCode::UNAUTHORIZED, Json(body)).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    if dpop_authorization(request.headers()).is_some() {
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, header::HeaderValue::from_static("DPoP"));
    }
    response
}

fn dpop_authorization(headers: &HeaderMap) -> Option<&str> {
    let (scheme, token) = headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .split_once(' ')?;
    scheme.eq_ignore_ascii_case("DPoP").then(|| token.trim())
}

pub(crate) fn mcp_public_origin(headers: &HeaderMap) -> Option<String> {
    let host = headers.get(header::HOST)?.to_str().ok()?;
    if host.contains(|c: char| c.is_whitespace() || "/\\?#@".contains(c)) {
        return None;
    }
    let scheme = if headers
        .get("x-forwarded-proto")
        .is_some_and(|v| v == "https")
    {
        "https"
    } else {
        "http"
    };
    let url = url::Url::parse(&format!("{scheme}://{host}")).ok()?;
    Some(url.origin().ascii_serialization())
}

fn mcp_discovery(path: &str, headers: &HeaderMap) -> Option<Response> {
    let issuer = || mcp_public_origin(headers).unwrap_or_else(|| "http://localhost".into());
    let scopes = [READ_SCOPE, OPERATE_SCOPE];
    let metadata = match path {
        MCP_RESOURCE_METADATA | "/.well-known/oauth-protected-resource" => {
            let issuer = issuer();
            json!({
                "resource": format!("{issuer}/mcp"),
                "authorization_servers": [issuer],
                "scopes_supported": scopes,
                "bearer_methods_supported": ["header"],
                "resource_name": "T3 Code",
            })
        }
        "/.well-known/oauth-authorization-server" => {
            let issuer = issuer();
            // shortcut: discovery matches Node's metadata, browser authorization still needs its own handler.
            json!({
                "issuer": issuer,
                "authorization_endpoint": format!("{issuer}/oauth/mcp/authorize"),
                "token_endpoint": format!("{issuer}/oauth/mcp/token"),
                "registration_endpoint": format!("{issuer}/oauth/mcp/register"),
                "revocation_endpoint": format!("{issuer}/oauth/mcp/revoke"),
                "response_types_supported": ["code"],
                "grant_types_supported": ["authorization_code"],
                "code_challenge_methods_supported": ["S256"],
                "token_endpoint_auth_methods_supported": ["none"],
                "scopes_supported": scopes,
                "authorization_response_iss_parameter_supported": true,
            })
        }
        _ => return None,
    };
    Some(Json(metadata).into_response())
}

fn mcp_rejection(oauth_origin: Option<&str>, invalid_token: bool) -> Response {
    let mut challenge = String::from("Bearer");
    if let Some(origin) = oauth_origin {
        challenge.push_str(&format!(
            " resource_metadata=\"{origin}{MCP_RESOURCE_METADATA}\""
        ));
    }
    if invalid_token {
        if oauth_origin.is_some() {
            challenge.push(',');
        }
        challenge.push_str(" error=\"invalid_token\"");
    }
    (
        StatusCode::UNAUTHORIZED,
        [(header::CACHE_CONTROL, "no-store"), (header::WWW_AUTHENTICATE, &challenge)],
        Json(json!({
            "error": "invalid_mcp_credential",
            "message": "A valid T3 Code MCP credential is required.",
        })),
    )
        .into_response()
}

fn session_cookie(name: &str, token: &str) -> String {
    let max_age = auth::BROWSER_SESSION_MS / 1000;
    format!("{name}={token}; HttpOnly; Path=/; SameSite=Lax; Max-Age={max_age}")
}

/// Whether `host`, a `Host` header or an `Origin` after its scheme, names the server
/// at `origin`. Browsers leave a default port out and shorten IPv6 addresses.
fn names(origin: &str, host: &str) -> bool {
    let parts = |host: &str| {
        let url = url::Url::parse(&format!("http://{host}")).ok()?;
        Some((url.host_str()?.to_owned(), url.port_or_known_default()?))
    };
    !host.contains(|c: char| c.is_whitespace() || "/\\?#@".contains(c))
        && origin
            .strip_prefix("http://")
            .and_then(parts)
            .is_some_and(|own| parts(host) == Some(own))
}

/// A `Host` naming this server, and no `Origin` or one that does too.
fn same_origin(headers: &HeaderMap, origin: &str) -> bool {
    headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|host| names(origin, host))
        && headers.get(header::ORIGIN).is_none_or(|v| {
            v.to_str()
                .ok()
                .and_then(|v| v.strip_prefix("http://"))
                .is_some_and(|host| names(origin, host))
        })
}

/// A `Host` naming this machine on its tailnet, as requests through Tailscale Serve carry, and no
/// `Origin` or that same one over HTTPS. Only the tailnet resolves the name, so no other site can
/// rebind it to this server.
async fn tailnet_origin(headers: &HeaderMap) -> bool {
    let text = |name| headers.get(name).map(|value| value.to_str().unwrap_or_default());
    let Some(host) = text(header::HOST) else {
        return false;
    };
    let name = match host.rsplit_once(':') {
        Some((name, port)) if port.parse::<u16>().is_ok() => name,
        _ => host,
    };
    if !name.to_ascii_lowercase().ends_with(".ts.net")
        || !text(header::ORIGIN).is_none_or(|origin| origin.strip_prefix("https://") == Some(host))
    {
        return false;
    }
    let own = tokio::task::spawn_blocking(tailscale::magic_dns_name).await;
    own.ok()
        .flatten()
        .is_some_and(|own| own.eq_ignore_ascii_case(name))
}

/// The client's address. A loopback peer is a proxy on this machine, such as Tailscale Serve, so
/// only the `X-Forwarded-For` entry it appended is trusted.
fn client_ip(request: &Request) -> Option<String> {
    let plain = |ip: &str| {
        let ip = ip.trim();
        ip.strip_prefix("::ffff:").unwrap_or(ip).to_owned()
    };
    let peer = request
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()?;
    let peer = plain(&peer.0.ip().to_string());
    if !(peer.starts_with("127.") || peer == "::1") {
        return Some(peer);
    }
    let forwarded = request
        .headers()
        .get_all("x-forwarded-for")
        .iter()
        .next_back()
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.rsplit(',').next())
        .map(plain)
        .filter(|ip| ip.parse::<std::net::IpAddr>().is_ok());
    Some(forwarded.unwrap_or(peer))
}

/// The value of the cookie `name`, if the request carries it.
fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .filter_map(|c| c.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v)
}

/// The requests that get a `GET`/`POST` span, as Node's native HTTP layer traces them.
fn traced_http(method: &Method, path: &str) -> bool {
    (method == Method::GET && path == "/ws")
        || (method == Method::POST && path.starts_with("/api/auth/websocket-ticket"))
}

/// The attributes Node's HTTP server puts on a request span. Credentials in the query are
/// redacted by the trace sink.
fn http_attributes(request: &Request) -> Value {
    let uri = request.uri();
    let header = |name| request.headers().get(name).and_then(|value| value.to_str().ok());
    let host = header(header::HOST).unwrap_or_default();
    let (address, port) = match host.rsplit_once(':') {
        Some((address, port)) if port.parse::<u16>().is_ok() && !address.ends_with(':') => {
            (address, port.parse::<u16>().ok())
        }
        _ => (host, None),
    };
    let address = address.trim_start_matches('[').trim_end_matches(']');
    let path = uri.path();
    let mut attributes = json!({
        "http.request.method": request.method().as_str(),
        "http.route": if path.starts_with("/api/auth/websocket-ticket/") {
            "/api/auth/websocket-ticket/:use"
        } else {
            path
        },
        "server.address": address,
        "url.full": format!("http://{host}{}", uri.path_and_query().map_or(path, |p| p.as_str())),
        "url.path": path,
        "url.scheme": "http",
    });
    let extra = attributes.as_object_mut().unwrap();
    // Missing when the router runs without connect info.
    if let Some(peer) = request.extensions().get::<axum::extract::ConnectInfo<std::net::SocketAddr>>() {
        extra.insert("client.address".into(), peer.0.ip().to_string().into());
    }
    if let Some(port) = port {
        extra.insert("server.port".into(), port.into());
    }
    if uri.path() != "/ws" && let Some(query) = uri.query() {
        extra.insert("url.query".into(), query.into());
    }
    if let Some(agent) = header(header::USER_AGENT) {
        extra.insert("user_agent.original".into(), agent.into());
    }
    attributes
}

async fn handle(state: State<Shared>, mut request: Request) -> Response {
    if !observability::enabled() || !traced_http(request.method(), request.uri().path()) {
        return route(state, request).await;
    }
    // An accepted WebSocket takes the span from here and ends it with the connection.
    let span = Handoff::new(Span::start(
        request.method().as_str(),
        Kind::Server,
        http_attributes(&request),
        None,
    ));
    request.extensions_mut().insert(span.clone());
    let response = route(state, request).await;
    let span = span.take();
    span.set_attribute("http.response.status_code", response.status().as_u16());
    span.finish(Exit::Success);
    response
}

async fn route(State(state): State<Shared>, request: Request) -> Response {
    let Some(ready) = state.get() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::RETRY_AFTER, "1")],
            "Appz Studio is starting",
        )
            .into_response();
    };
    let path = request.uri().path();
    if request.method() == Method::POST
        && matches!(path, "/api/t3-connect/health" | "/api/t3-connect/mint-credential")
    {
        let mint = path.ends_with("/mint-credential");
        return connect_request(&ready.connect_dir, &ready.descriptor, request, mint).await;
    }
    let read = request.method() == Method::GET || request.method() == Method::HEAD;
    if read && path == "/.well-known/t3/environment" {
        let mut descriptor = ready.descriptor.clone();
        descriptor["capabilities"]["agentActivityPublishing"] =
            activity_publishing(&ready.connect_dir).await.into();
        return Json(descriptor).into_response();
    }
    if request.method() == Method::GET
        && let Some(response) = mcp_discovery(path, request.headers())
    {
        return response;
    }
    if let Some(authority) = &ready.authority {
        if request.method() == Method::POST && path == "/oauth/token" {
            return auth::connect_exchange::handle(authority.clone(), request).await;
        }
        // Senders call hook URLs from anywhere: the token in the path, and a signature if the task
        // asks for one, are what let a request in.
        if path.starts_with(scheduled_tasks::HOOK_ROUTE) {
            return scheduled_tasks::hook(authority, request).await;
        }
        if request.method() == Method::POST && path == link_pairing::ROUTE {
            return link_pairing::handle(authority.clone(), request).await;
        }
        if request.method() == Method::GET && link_thread::serves(path) {
            return link_thread::handle(authority.clone(), request).await;
        }
        let headers = request.headers();
        let local = (same_origin(headers, &authority.origin) || tailnet_origin(headers).await)
            && !headers.contains_key("dpop");
        // A signed link or a bearer token is the credential here, so any origin may use it.
        if request.method() == Method::POST && path.starts_with(attachments::UPLOAD_PREFIX) {
            return attachments::receive(authority.clone(), request).await;
        }
        if read && path.starts_with(attachments::VIEW_PREFIX) {
            return attachments::view(authority.clone(), request).await;
        }
        if read && path.starts_with(crate::project_coordination::references::PREFIX) {
            return attachments::reference_view(authority.clone(), request).await;
        }
        // A linked environment or MCP client carries its own credential and arrives under
        // whatever name a tunnel, proxy or LAN gives this server. Browsers send `Origin`.
        let machine = !headers.contains_key(header::ORIGIN) && !headers.contains_key("dpop");
        if local && request.method() == Method::GET && path == "/oauth/mcp/authorize"
            || (local || machine) && request.method() == Method::POST && path.starts_with("/oauth/mcp/") {
            return crate::environment_cli::oauth::handle(authority.clone(), request).await;
        }
        if (local || machine) && path == "/mcp" {
            let Some(token) = headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.split_once(' '))
                .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("Bearer"))
                .map(|(_, token)| token.trim())
                .filter(|token| !token.is_empty())
                .map(str::to_owned)
            else {
                return mcp_rejection(mcp_public_origin(headers).as_deref(), false);
            };
            if token.starts_with(preview::TOKEN_PREFIX) {
                if !headers.contains_key(header::ORIGIN) && let Some(preview) = &ready.preview {
                    return preview.handle(&token, request).await;
                }
                return rejection(&request);
            }
            // Node omits the OAuth prompt for launched agents, whose tokens have no dot.
            let offer_oauth = token.contains('.');
            let a = authority.clone();
            let Ok(Some(mut principal)) =
                tokio::task::spawn_blocking(move || a.mcp_principal(&token).ok()).await
            else {
                let oauth_origin = offer_oauth.then(|| mcp_public_origin(headers)).flatten();
                return mcp_rejection(oauth_origin.as_deref(), true);
            };
            if let Some(header) = headers.get("t3-mode-limit") {
                let modes = [
                    "approval-required",
                    "auto-accept-edits",
                    "auto",
                    "full-access",
                ];
                let Some((mode, interaction)) =
                    header.to_str().ok().and_then(|s| s.trim().split_once('/'))
                else {
                    return StatusCode::BAD_REQUEST.into_response();
                };
                let Some(rank) = modes.iter().position(|m| *m == mode) else {
                    return StatusCode::BAD_REQUEST.into_response();
                };
                if !matches!(interaction, "default" | "plan") {
                    return StatusCode::BAD_REQUEST.into_response();
                }
                principal.plan_only = interaction == "plan";
                if modes
                    .iter()
                    .position(|m| *m == principal.runtime_mode_ceiling)
                    .is_some_and(|old| rank < old)
                {
                    principal.runtime_mode_ceiling = mode.into();
                }
                // A link keeps its write scope, as in Node: the few tools it may call hold it
                // to the narrowed modes. Other clients reach tools that do not, so lose it.
                if interaction == "plan" || mode != "full-access" {
                    let link = principal.peer_link;
                    principal.scopes.retain(|s| {
                        s == "orchestration:read" || link && s == "orchestration:operate"
                    });
                }
            }
            let expires = principal.link_expires_at.take();
            let mut response =
                crate::mcp_server::handle(authority.clone(), principal, ready.descriptor.clone(), request).await;
            if let Some(expires) = expires.and_then(|at| at.parse().ok()) {
                response.headers_mut().insert("t3-link-expires-at", expires);
            }
            return response;
        }
        // These read a bearer token and no cookie.
        if request.method() == Method::POST
            && (path == "/api/projects/mutate"
                || path == "/api/design/turn"
                || path == crate::design::PATH
                || path == crate::project_coordination::PATH
                || path == crate::project_coordination::linked::PATH
                || path == "/api/pull-requests/diff"
                || crate::auth_cli::access_path(path))
        {
            let path = path.to_owned();
            let deny = rejection(&request);
            let Some(token) = headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "))
                .map(str::to_owned)
            else {
                return deny;
            };
            if !headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.split(';').next() == Some("application/json"))
            {
                return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
            }
            let path = path.to_owned();
            let Ok(bytes) = axum::body::to_bytes(request.into_body(), 256 * 1024).await else {
                return StatusCode::BAD_REQUEST.into_response();
            };
            let Ok(payload) = serde_json::from_slice::<Value>(&bytes) else {
                return StatusCode::BAD_REQUEST.into_response();
            };
            if payload.get("scripts").is_some() {
                return StatusCode::FORBIDDEN.into_response();
            }
            let a = authority.clone();
            if path == crate::design::PATH || path == "/api/design/turn" {
                let turn = path == "/api/design/turn";
                return match tokio::task::spawn_blocking(move || a.design_request(&token, &payload, turn)).await {
                    Ok(Ok(value)) => Json(value).into_response(),
                    Ok(Err((StatusCode::UNAUTHORIZED, _))) => deny,
                    Ok(Err((status, message))) => (status, Json(json!({"error":message}))).into_response(),
                    Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
                };
            }
            if path == crate::project_coordination::PATH {
                return match tokio::task::spawn_blocking(move || {
                    let mut blockers = Vec::new();
                    a.coordinate_project(&token, payload, &mut blockers)
                        .map_err(|status| (status, blockers))
                })
                .await
                {
                    Ok(Ok(value)) => Json(value).into_response(),
                    Ok(Err((StatusCode::UNAUTHORIZED, _))) => deny,
                    Ok(Err((StatusCode::FAILED_DEPENDENCY, blockers))) if !blockers.is_empty() => (
                        StatusCode::FAILED_DEPENDENCY,
                        Json(json!({
                            "error": "Complete the task prerequisites before launching.",
                            "blockedBy": blockers,
                        })),
                    ).into_response(),
                    Ok(Err((status, _))) => status.into_response(),
                    Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
                };
            }
            if path == "/api/pull-requests/diff" {
                return match tokio::task::spawn_blocking(move || {
                    a.authorize_read(&token).map_err(|s| (s, Value::Null))?;
                    pull_requests::diff(a.dir(), &payload)
                        .map_err(|err| (StatusCode::BAD_GATEWAY, err))
                })
                .await
                {
                    Ok(Ok(value)) => Json(value).into_response(),
                    Ok(Err((StatusCode::UNAUTHORIZED, _))) => deny,
                    Ok(Err((StatusCode::BAD_GATEWAY, err))) => {
                        (StatusCode::BAD_GATEWAY, Json(err)).into_response()
                    }
                    Ok(Err((status, _))) => status.into_response(),
                    Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
                };
            }
            return match tokio::task::spawn_blocking(move || {
                match path.as_str() {
                    "/api/projects/mutate" => a.mutate_project(&token, &payload),
                    crate::project_coordination::linked::PATH => {
                        let principal = a.mcp_principal(&token).map_err(|_| StatusCode::UNAUTHORIZED)?;
                        crate::project_coordination::linked::peer(a.dir(), &principal, payload)
                    }
                    _ => a.manage_access(&token, &path, &payload),
                }
            })
            .await
            {
                Ok(Ok(project)) => Json(project).into_response(),
                Ok(Err(StatusCode::UNAUTHORIZED)) => deny,
                Ok(Err(status)) => status.into_response(),
                Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
            };
        }
        let shell_snapshot = request.method() == Method::GET && path == "/api/orchestration/shell";
        let thread_snapshot = (request.method() == Method::GET)
            .then(|| thread_detail::http_route(path)).flatten();
        let delivered_files = request.method() == Method::GET && path == "/api/delivered-files";
        let reachability = request.method() == Method::POST && path == "/api/connect/reachability";
        let dpop_token = dpop_authorization(headers);
        // A page sends a bearer token on purpose, so it counts from any origin. A cookie does not.
        let other_origin_bearer = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("Bearer "));
        if (local || dpop_token.is_some() || other_origin_bearer) && (path.starts_with("/api/auth/") || shell_snapshot || thread_snapshot.is_some() || delivered_files || reachability) {
            let authorization = headers.get(header::AUTHORIZATION);
            let token = cookie(headers, &authority.cookie).map(str::to_owned);
            if authorization.is_none()
                && request.method() == Method::POST
                && path == "/api/auth/browser-session"
            {
                let deny = rejection(&request);
                if !headers
                    .get(header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|v| v.split(';').next() == Some("application/json"))
                {
                    return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
                }
                let agent = headers
                    .get(header::USER_AGENT)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                let ip = client_ip(&request);
                let Ok(body) = axum::body::to_bytes(request.into_body(), 16 * 1024).await else {
                    return StatusCode::BAD_REQUEST.into_response();
                };
                let Ok(input) = serde_json::from_slice::<Value>(&body) else {
                    return StatusCode::BAD_REQUEST.into_response();
                };
                let Some(code) = input["credential"].as_str() else {
                    return StatusCode::BAD_REQUEST.into_response();
                };
                let code = code.to_owned();
                let authority = authority.clone();
                let cookie = authority.cookie.clone();
                let Ok(Some((json, token))) = tokio::task::spawn_blocking(move || {
                    authority
                        .redeem(&code, token.as_deref(), agent.as_deref(), ip.as_deref())
                        .ok()
                })
                .await
                else {
                    return deny;
                };
                return (
                    [
                        (header::CACHE_CONTROL, "no-store".to_string()),
                        (header::SET_COOKIE, session_cookie(&cookie, &token)),
                    ],
                    Json(json),
                )
                    .into_response();
            }
            let bearer = authorization.is_some();
            let token = if let Some(token) = dpop_token {
                Some(token.to_owned())
            } else if let Some(header) = authorization {
                header
                    .to_str()
                    .ok()
                    .and_then(|v| v.strip_prefix("Bearer "))
                    .map(str::to_owned)
            } else {
                token
            };
            let proof = dpop_token.and_then(|_| headers.get("dpop").and_then(|value| value.to_str().ok()).map(str::to_owned));
            let url = dpop_token.and_then(|_| auth::connect_exchange::proof_url(&request));
            let method = request.method().clone();
            let uses_dpop = dpop_token.is_some();
            let authenticate = move |a: &auth::Authority, token: &str| {
                if uses_dpop {
                    a.dpop_session(token, proof.as_deref(), &method, url.as_ref())
                } else if bearer {
                    a.bearer(token).map_err(|_| "invalid_credential")
                } else {
                    a.session(token).map_err(|_| "invalid_credential")
                }
            };
            if reachability {
                let Some(token) = token else { return rejection(&request) };
                let a = authority.clone();
                let authorization = tokio::task::spawn_blocking(move || {
                    let session = authenticate(&a, &token)?;
                    Ok::<_, &str>(session["sessionId"].as_str().is_some_and(|sid| a.has_scope(sid, "relay:read")))
                }).await;
                return match authorization {
                    Ok(Ok(true)) => {
                        let result = ready.connector.check(&ready.connect_dir).await;
                        ([(header::CACHE_CONTROL, "no-store")], Json(result)).into_response()
                    }
                    Ok(Ok(false)) => (StatusCode::FORBIDDEN, Json(json!({
                        "_tag": "EnvironmentScopeRequiredError",
                        "code": "insufficient_scope",
                        "requiredScope": "relay:read",
                        "traceId": Uuid::new_v4().simple().to_string()
                    }))).into_response(),
                    Ok(Err(reason)) => auth_rejection(&request, Some(reason)),
                    Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
                };
            }
            if read && path == "/api/auth/clients" {
                let deny = rejection(&request);
                let Some(token) = token else { return deny };
                let a = authority.clone();
                let reply = tokio::task::spawn_blocking(move || {
                    let session = authenticate(&a, &token)
                        .map_err(|reason| (StatusCode::UNAUTHORIZED, Some(reason)))?;
                    let sid = session["sessionId"].as_str().ok_or((StatusCode::UNAUTHORIZED, None))?;
                    if !a.has_scope(sid, "access:read") {
                        return Err((StatusCode::FORBIDDEN, None));
                    }
                    a.clients(sid).map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, None))
                })
                .await;
                return match reply {
                    Ok(Ok(clients)) => {
                        ([(header::CACHE_CONTROL, "no-store")], Json(clients)).into_response()
                    }
                    Ok(Err((StatusCode::UNAUTHORIZED, reason))) => auth_rejection(&request, reason),
                    Ok(Err((code, _))) => code.into_response(),
                    Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
                };
            }
            if shell_snapshot || thread_snapshot.is_some() || delivered_files {
                let deny = rejection(&request);
                let Some(token) = token else { return deny };
                let query = request.uri().query().unwrap_or_default().to_owned();
                let a = authority.clone();
                let reply = tokio::task::spawn_blocking(move || {
                    let session = authenticate(&a, &token)
                        .map_err(|reason| if reason == "replay_store" { StatusCode::INTERNAL_SERVER_ERROR } else { StatusCode::UNAUTHORIZED })?;
                    let sid = session["sessionId"].as_str().ok_or(StatusCode::UNAUTHORIZED)?;
                    if !a.has_scope(sid, "orchestration:read") {
                        return Err(StatusCode::FORBIDDEN);
                    }
                    let snapshot = match thread_snapshot {
                        Some((id, view)) => thread_detail::http_snapshot(a.dir(), &id, view, &query),
                        None if delivered_files => {
                            let thread = url::form_urlencoded::parse(query.as_bytes())
                                .find_map(|(key, value)| (key == "threadId" && !value.is_empty() && value.len() <= 512).then_some(value))
                                .ok_or(StatusCode::BAD_REQUEST)?;
                            attachments::delivery::list(&a, sid, &thread).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
                        }
                        None => {
                            let omits = |name: &str| url::form_urlencoded::parse(query.as_bytes())
                                .any(|(key, value)| key == name && value == "1");
                            shell::trimmed_snapshot(a.dir(), shell::Trims {
                                idle_subagents: omits("omitIdleSubagents"),
                                older_settled: omits("omitOlderSettled"),
                            }).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
                        }
                    };
                    if !a.has_scope(sid, "orchestration:read") {
                        return Err(StatusCode::FORBIDDEN);
                    }
                    snapshot
                }).await;
                return match reply {
                    Ok(Ok(snapshot)) => ([(header::CACHE_CONTROL, "no-store")], Json(snapshot)).into_response(),
                    Ok(Err(StatusCode::UNAUTHORIZED)) => deny,
                    Ok(Err(StatusCode::BAD_REQUEST)) => (StatusCode::BAD_REQUEST, [(header::CACHE_CONTROL, "no-store")], Json(json!({
                        "_tag":"EnvironmentRequestInvalidError","code":"invalid_request",
                        "reason":"invalid_history_cursor","traceId":Uuid::new_v4().simple().to_string()
                    }))).into_response(),
                    Ok(Err(StatusCode::NOT_FOUND)) => (StatusCode::NOT_FOUND, [(header::CACHE_CONTROL, "no-store")], Json(json!({
                        "_tag":"EnvironmentResourceNotFoundError","code":"not_found",
                        "reason":"thread_not_found","traceId":Uuid::new_v4().simple().to_string()
                    }))).into_response(),
                    Ok(Err(code)) => code.into_response(),
                    Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
                };
            }
            if let Some(token) = token
                && ((read && path == "/api/auth/session")
                    || (request.method() == Method::POST
                        && matches!(
                            path,
                            "/api/auth/websocket-ticket"
                                | "/api/auth/websocket-ticket/rpc"
                                | "/api/auth/websocket-ticket/media"
                        )))
            {
                let a = authority.clone();
                // Re-set the cookie so its expiry follows the renewed session.
                let refreshed = (read && !bearer).then(|| session_cookie(&a.cookie, &token));
                match tokio::task::spawn_blocking(move || authenticate(&a, &token)).await {
                    Ok(Ok(mut session)) => {
                        if read {
                            session.as_object_mut().unwrap().remove("proofKeyThumbprint");
                            session["auth"] = ready.session["auth"].clone();
                        } else if let Ok(ticket) = authority
                            .ticket(&session, path.strip_prefix("/api/auth/websocket-ticket/"))
                        {
                            session = ticket;
                        } else {
                            return rejection(&request);
                        }
                        let mut response =
                            ([(header::CACHE_CONTROL, "no-store")], Json(session)).into_response();
                        if let Some(value) = refreshed.and_then(|v| v.parse().ok()) {
                            response.headers_mut().insert(header::SET_COOKIE, value);
                        }
                        return response;
                    }
                    Ok(Err(reason)) if !read || reason == "replay_store" => {
                        return auth_rejection(&request, Some(reason));
                    }
                    _ => {}
                }
            }
        }
    }
    if read && path == "/api/auth/session" {
        return ([(header::CACHE_CONTROL, "no-store")], Json(&ready.session)).into_response();
    }
    if path == "/ws" {
        let compatible = request
            .uri()
            .query()
            .and_then(|q| {
                url::form_urlencoded::parse(q.as_bytes())
                    .find(|(k, _)| k == "orchestrationProtocol")
            })
            .is_some_and(|(_, v)| v == "2");
        if !compatible {
            return (StatusCode::UPGRADE_REQUIRED, Json(json!({"code":"orchestration_protocol_incompatible","message":"Update this client to one that supports orchestration protocol 2.","orchestrationProtocolVersion":2}))).into_response();
        }
        if let (Some(authority), Some(codex)) = (&ready.authority, &ready.codex) {
            let publishing = activity_publishing(&ready.connect_dir).await;
            ready.lifecycle.set_activity_publishing(publishing);
            return socket::upgrade(
                authority.clone(),
                ready.rpc_config.clone(),
                ready.lifecycle.clone(),
                codex.clone(),
                ready.connector.clone(),
                request,
            )
            .await;
        }
    }
    if ["/api", "/ws", "/oauth", "/mcp"].iter().any(|prefix| {
        path == *prefix
            || path
                .strip_prefix(prefix)
                .is_some_and(|tail| tail.starts_with('/'))
    }) {
        return rejection(&request);
    }
    if !read {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let late_assets = if let Some(development) = &ready.development {
        if let Some(response) = development.redirect(&request) {
            return response;
        }
        ready.client.is_none().then(assets).flatten()
    } else {
        None
    };
    let Some(root) = ready.client.as_ref().or(late_assets.as_ref()) else {
        if ready.development.is_some() {
            return development::waiting_for_build();
        }
        return (StatusCode::NOT_FOUND, "Appz Studio web client is not installed").into_response();
    };
    let Ok(decoded) = percent_encoding::percent_decode_str(path).decode_utf8() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let parts: Vec<_> = decoded.split('/').filter(|part| !part.is_empty()).collect();
    let association = matches!(
        parts.as_slice(),
        [
            ".well-known",
            "apple-app-site-association.json" | "assetlinks.json"
        ]
    );
    if parts
        .iter()
        .any(|part| (part.starts_with('.') && !association) || part.contains(['\\', ':', '\0']))
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    let mut file = root.to_owned();
    for part in &parts {
        file.push(part);
    }
    if parts.is_empty() {
        file.push("index.html");
    }
    let file = match tokio::fs::canonicalize(&file).await {
        Ok(file)
            if file.starts_with(root)
                && tokio::fs::metadata(&file).await.is_ok_and(|m| m.is_file()) =>
        {
            file
        }
        Err(e)
            if e.kind() == io::ErrorKind::NotFound
                && !parts.last().is_some_and(|s| s.contains('.')) =>
        {
            match tokio::fs::canonicalize(root.join("index.html")).await {
                Ok(index) if index.starts_with(root) => index,
                _ => return StatusCode::NOT_FOUND.into_response(),
            }
        }
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    match ServeFile::new(file).oneshot(request).await {
        Ok(res) => res.map(Body::new),
        Err(never) => match never {},
    }
}

async fn connect_request(dir: &Path, descriptor: &Value, request: Request, mint: bool) -> Response {
    use crate::connect_cli::relay::{self, Reply};
    let Ok(body) = axum::body::to_bytes(request.into_body(), 32 * 1024).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    let Ok(payload) = serde_json::from_slice::<Value>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Some(proof) = payload["proof"].as_str().map(str::trim).filter(|proof| !proof.is_empty()) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let dir = dir.to_path_buf();
    let mut descriptor = descriptor.clone();
    let proof = proof.to_owned();
    let outcome = tokio::task::spawn_blocking(move || {
        let require_approval = rpc_config::get_settings(&dir)["requireConnectDeviceApproval"] == true;
        descriptor["capabilities"]["agentActivityPublishing"] =
            relay::ActivityLink::load(&dir).is_ok_and(|link| link.is_some()).into();
        relay::signed_request(&dir, &descriptor, &proof, mint, require_approval).map_err(|_| ())
    }).await;
    let operation = if mint { "mint" } else { "health" };
    let (status, tag, message) = match outcome {
        Ok(Ok(Reply::Ok(body))) => return (
            [(header::CACHE_CONTROL, "no-store"), (header::PRAGMA, "no-cache")],
            Json(body),
        ).into_response(),
        Ok(Ok(Reply::Rejected)) => (StatusCode::UNAUTHORIZED, "EnvironmentHttpUnauthorizedError", format!("Invalid cloud {operation} request.")),
        Ok(Ok(Reply::Replayed)) => (StatusCode::CONFLICT, "EnvironmentHttpConflictError", format!("Cloud {operation} request was already consumed.")),
        Ok(Ok(Reply::Unlinked)) => (StatusCode::INTERNAL_SERVER_ERROR, "EnvironmentHttpInternalServerError", "T3 Connect is not linked.".into()),
        _ => (StatusCode::INTERNAL_SERVER_ERROR, "EnvironmentHttpInternalServerError", "Could not process the T3 Connect request.".into()),
    };
    (status, Json(json!({"_tag":tag,"message":message}))).into_response()
}

fn assets() -> Option<PathBuf> {
    let exe = env::current_exe().ok()?;
    // macOS reports the launcher's link; the web app sits beside the real file.
    #[cfg(unix)]
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    [
        env::var_os("T3CODE_DESKTOP_CLIENT_DIR").filter(|path| !path.is_empty()).map(PathBuf::from),
        Some(exe.parent()?.join("client")),
        Some(exe.parent()?.join("dist/client")),
        Some(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../apps/server/dist/client")),
        Some(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../apps/web/dist")),
    ]
    .into_iter()
    .flatten()
    .find_map(|p| {
        p.join("index.html")
            .is_file()
            .then(|| fs::canonicalize(p).ok())
            .flatten()
    })
}

pub(crate) fn bootstrap(dir: &Path) -> Result<(String, i64)> {
    bootstrap_with_report(dir, |_| Ok(()))
}

pub(crate) fn bootstrap_with_report(
    dir: &Path,
    report: impl Fn(serde_json::Value) -> std::io::Result<()>,
) -> Result<(String, i64)> {
    bootstrap_before_reconcile(dir, report, |_| Ok(()))
}

fn bootstrap_before_reconcile(
    dir: &Path,
    report: impl Fn(serde_json::Value) -> std::io::Result<()>,
    before_reconcile: impl FnOnce(&Path) -> Result<()>,
) -> Result<(String, i64)> {
    let db = dir.join("statev2.sqlite");
    let legacy = dir.join("state.sqlite");
    if !db.try_exists()? && legacy.try_exists()? {
        let temporary = tempfile::tempdir_in(dir)?;
        let snapshot = temporary.path().join("snapshot.sqlite");
        if crate::migrations::snapshot(&legacy, &snapshot) != ExitCode::SUCCESS {
            return Err("Legacy database snapshot failed".into());
        }
        fs::rename(snapshot, &db)?;
    }
    let head = crate::migrations::startup::standalone(&db, report)?;
    before_reconcile(&db)?;
    crate::legacy_history::reconcile_shells(&db).map_err(|error| error.to_string())?;
    Ok((
        crate::environment_id::load(&dir.join("environment-id"))?,
        head,
    ))
}

pub(crate) fn ownership(dir: &Path) -> Result<Connection> {
    fs::create_dir_all(dir)?;
    match crate::ownership::acquire(
        &dir.join("server-owner.sqlite"),
        Duration::from_millis(250),
    ) {
        Ok(db) => Ok(db),
        Err(error) if crate::ownership::busy(&error) => Err(StateDirOwned(dir.to_path_buf()).into()),
        Err(error) => Err(format!(
            "Could not acquire server ownership for {}: {error}",
            dir.display()
        )
        .into()),
    }
}

#[derive(Debug)]
pub(crate) struct StateDirOwned(PathBuf);

impl std::fmt::Display for StateDirOwned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "A Appz Studio server already owns {}. Stop that server, or use a separate T3 home and pair with it, then retry. No server was stopped. server-owner.sqlite is the ownership lock; do not delete it while a server is running.", self.0.display())
    }
}

impl std::error::Error for StateDirOwned {}

struct Published(PathBuf);
impl Drop for Published {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub(crate) async fn shutdown() {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("SIGTERM handler");
        tokio::select! { _=term.recv()=>{}, _=tokio::signal::ctrl_c()=>{} }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Exits with Node's `SERVER_EXIT_CODE_MANAGED_POLICY`.
#[derive(Debug)]
struct ManagedRefusal(String);
impl std::fmt::Display for ManagedRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for ManagedRefusal {}

async fn run(config: Config, served: &mut Option<tailscale::server::Served>) -> Result<()> {
    let dir = config.state_dir;
    let _ownership = ownership(&dir)?;
    observability::init(&dir);
    git_pr::configure(&dir);
    let trial = trial::Trial::open(&dir).await?;
    if trial.is_none()
        && dir.file_name().is_some_and(|name| name == "userdata")
        && let Some(base) = dir.parent()
    {
        crate::service_state::guard_database(base)?;
    }
    if crate::ownership::legacy_server_running(&dir) {
        return Err(StateDirOwned(dir).into());
    }
    // Settings' Reclaim stopped the last server; repair while nothing has the database open.
    if trial.is_none() {
        database_storage::run_requested_reclaim(&dir);
    }
    let host = config.host.trim_start_matches('[').trim_end_matches(']');
    let host = match host.trim_end_matches('.') {
        name if name.eq_ignore_ascii_case("localhost") => "127.0.0.1",
        wildcard @ ("0.0.0.0" | "::") => wildcard,
        _ => host,
    };
    let managed_policy = crate::policy_cli::installed_policy()?;
    let policy = managed_policy.as_ref().map(|(_, policy)| policy);
    // Before the server binds, so that a refused configuration never listens.
    if config.tailscale_serve
        && let Some(refusal) = policy.and_then(tailscale::server::refuse_serve)
    {
        return Err(ManagedRefusal(refusal).into());
    }
    let requested = config.port.unwrap_or(3773);
    let listener = match tokio::net::TcpListener::bind((host, requested)).await {
        Err(e) if config.port.is_none() && e.kind() == io::ErrorKind::AddrInUse => {
            tokio::net::TcpListener::bind((host, 0)).await?
        }
        Err(error) => {
            let refusal = policy
                .and_then(|policy| tailscale::server::refuse_unbound(policy, host, requested));
            return Err(refusal.map_or_else(|| error.into(), |text| ManagedRefusal(text).into()));
        }
        Ok(listener) => listener,
    };
    let address = listener.local_addr()?;
    // The port is held from here on, so no other app's routes can be taken for this server's.
    if let Some(policy) = policy.cloned() {
        tokio::task::spawn_blocking(move || tailscale::server::close_routes_to(&policy, address))
            .await?
            .map_err(ManagedRefusal)?;
    }
    let mut local_address = address;
    // Keep the startup URL on the listener's address family, even with IPv6-only sockets.
    if address.ip().is_unspecified() {
        local_address.set_ip(if address.is_ipv6() {
            Ipv6Addr::LOCALHOST.into()
        } else {
            Ipv4Addr::LOCALHOST.into()
        });
    }
    let origin = format!("http://{local_address}");
    let shared = Shared::default();
    let dev_url = config.dev_url.as_ref().map(url::Url::to_string);
    let development = config.dev_url.map(development::Development::new).map(Arc::new);
    let app = Router::new().fallback(handle).with_state(shared.clone());
    let app = app.layer(axum::middleware::from_fn_with_state(
        development.clone(),
        development::cors,
    ));
    let staged = trial.is_some();
    let (allow_http, http_allowed) = tokio::sync::oneshot::channel::<tokio::sync::oneshot::Sender<()>>();
    let (stop_notice, mut stop_requested) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let mut stopping = Box::pin(async move {
            tokio::select! {
                () = shutdown() => {},
                () = crate::service_update::shutdown_requested() => {},
                () = crate::launcher_watch::lost() => {},
            }
            let _ = stop_notice.send(());
        });
        if staged {
            let accepted = tokio::select! {
                biased;
                () = &mut stopping => return Ok(()),
                allowed = http_allowed => match allowed {
                    Ok(accepted) => accepted,
                    Err(_) => return Ok(()),
                },
            };
            let _ = accepted.send(());
        }
        axum::serve(listener, app.into_make_service_with_connect_info::<std::net::SocketAddr>())
            .with_graceful_shutdown(stopping)
            .await
    });
    let data = dir.clone();
    let lifecycle = lifecycle::Lifecycle::default();
    let startup_lifecycle = lifecycle.clone();
    let (id, head, legacy_thread_count) =
        tokio::task::spawn_blocking(move || {
            crate::migrations::replace_stale(&data);
            crate::codex_managed::signin::remove_stale_handoffs(&data);
            let mut count = 0;
            let (id, head) = bootstrap_before_reconcile(&data, |_| Ok(()), |db| {
                count = crate::legacy_history::pending_thread_count(db).map_err(|e| e.to_string())?;
                if count != 0 {
                    startup_lifecycle.publish("legacyThreadMigration", json!({
                        "status": "running",
                        "totalThreadCount": count,
                    }));
                }
                Ok(())
            }).map_err(|e| e.to_string())?;
            Ok::<_, String>((id, head, count))
        })
        .await??;
    let remote = !address.ip().is_loopback();
    let identity = if remote {
        id.as_str()
    } else {
        dir.to_str().ok_or("Invalid state directory")?
    };
    let hash = format!("{:x}", Sha256::digest(identity.as_bytes()));
    let cookie = if remote {
        format!("t3_session_{}", &hash[..12])
    } else {
        format!("t3_session_{}_{}", address.port(), &hash[..12])
    };
    let mut descriptor = json!({"environmentId":id,"label":crate::host_label::label(&env::current_dir().unwrap_or_default()),"platform":{"os":match env::consts::OS {"macos"=>"darwin",os=>os},"arch":match env::consts::ARCH {"x86_64"=>"x64","aarch64"=>"arm64",_=>"other"}},"serverVersion":env!("CARGO_PKG_VERSION"),"orchestrationProtocolVersion":2,"databaseMigration":head,"capabilities":{"repositoryIdentity":true,"pullRequestChecks":true,"linkFence":true,"mcpModeLimitHeader":true,"projectCloneTracking":true,"threadTitleRegeneration":true,"shellThreadFamilies":true,"shellOlderSettled":true}});
    let session = json!({"authenticated":false,"auth":{"policy":if remote {"remote-reachable"}else{"loopback-browser"},"bootstrapMethods":["one-time-token"],"sessionMethods":["browser-session-cookie","bearer-access-token","dpop-access-token"],"sessionCookieName":cookie,"serverUpdateScope":"environment:maintain"}});
    descriptor["capabilities"]["htmlPreviewTheme"] = true.into();
    descriptor["capabilities"]["usageLimitSources"] = true.into();
    descriptor["capabilities"]["secretRequestReferences"] = true.into();
    descriptor["capabilities"]["linkThreadStream"] = true.into();
    descriptor["capabilities"]["linkClientPairing"] = true.into();
    descriptor["capabilities"]["linkPairingForLink"] = true.into();
    let local_execution = !remote;
    let local_pairing = local_execution && managed_policy.is_none();
    // A tunnel makes the server public, so it needs the pairing that guards it.
    if config.share && !local_pairing {
        return Err("--share needs a loopback --host and no managed policy".into());
    }
    if local_pairing {
        descriptor["capabilities"]["scheduledTaskThreadModes"] = true.into();
        descriptor["capabilities"]["leanCtxWorkspaces"] = true.into();
        descriptor["capabilities"]["linkedProjectDispatch"] = true.into();
        descriptor["capabilities"]["threadForceStop"] = true.into();
        descriptor["capabilities"]["attachmentUploads"] = true.into();
        descriptor["capabilities"]["triage"] = true.into();
        descriptor["capabilities"]["databaseStorage"] = true.into();
        descriptor["capabilities"]["fileAttachments"] = json!({"maxUploadBytes":attachments::MAX_FILE_BYTES});
        if crate::service_update::available() {
            descriptor["capabilities"]["serverSelfUpdate"] = "boot-service".into();
            descriptor["capabilities"]["serverSelfUpdateProgress"] = true.into();
        }
    }
    let authority = if local_pairing {
        Some(Arc::new(auth::Authority::new(
            &dir,
            cookie,
            origin.clone(),
        )?))
    } else {
        None
    };
    let preview = if local_pairing {
        preview::Preview::configured(&dir, &origin, authority.as_ref().unwrap().previews.clone())
            .await
            .map_err(|error| error.to_string())?
    } else {
        None
    };
    let provider_workers = if local_execution {
        Some(crate::provider_jobs::prepare(&dir, preview.clone())?)
    } else {
        None
    };
    if let Some(authority) = &authority
        && matches!(crate::policy_cli::installed_policy(), Ok(None))
    {
        let install = authority.codex_install.clone();
        let dir = dir.clone();
        // fire-and-forget: progress is reported through the install state, and startup must not wait on a download.
        tokio::task::spawn_blocking(move || install.upgrade_on_startup(dir));
    }
    let state = dir.join("server-runtime.json");
    let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
    let start = chrono::DateTime::<chrono::Utc>::from(SystemTime::now())
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let mut runtime = json!({"version":1,"pid":std::process::id(),"ownerId":Uuid::new_v4().to_string(),"host":host,"port":address.port(),"origin":origin,"nativeLocalPairing":local_pairing,"startedAt":start,"serverVersion":env!("CARGO_PKG_VERSION")});
    // `pair --tailscale` proxies to the web origin a dev server runs on.
    if let Some(dev_url) = dev_url {
        runtime["devUrl"] = dev_url.into();
    }
    serde_json::to_writer(tmp.as_file_mut(), &runtime)?;
    tmp.as_file_mut().flush()?;
    let rpc_config = Arc::new(rpc_config::base(&dir, &descriptor, &session["auth"], local_pairing)?);
    if local_pairing {
        let serve_port = config.tailscale_serve.then_some(config.tailscale_serve_port);
        tailscale::discovery::enable(&id, serve_port);
    }
    let client = assets();
    let cwd = env::current_dir()?;
    if let Some(trial) = trial {
        tokio::select! {
            biased;
            _ = &mut stop_requested => return Ok(()),
            result = trial.wait_for_commit(address.port()) => result?,
        }
    }
    if stop_requested.try_recv().is_ok() {
        return Ok(());
    }
    if let Err(error) = rpc_config::sweep_project_settings(&dir) {
        eprintln!("Failed to sweep orphaned project settings overrides: {error}");
    }
    let mut ready_payload = json!({"at": rpc_config::server_time(), "environment": descriptor});
    // The trial must pass its commit gate before the service selection is reported.
    if (staged || env::var_os(crate::service_state::LAUNCHER_ENV).is_some_and(|value| value == "1"))
        && dir.file_name().is_some_and(|name| name == "userdata")
        && let Some(outcome) = dir.parent().and_then(|base| {
            crate::service_state::read_update_outcome(base, env!("CARGO_PKG_VERSION"))
        })
    {
        ready_payload["updateOutcome"] = outcome;
    }
    let project = cwd
        .file_name()
        .map_or_else(|| "project".into(), |name| name.to_string_lossy());
    lifecycle.publish("welcome", json!({
        "environment": descriptor, "cwd": cwd.to_string_lossy(), "projectName": project,
    }));
    lifecycle.publish("ready", ready_payload);
    let ready = Ready {
        connect_dir: dir.clone(),
        connector: Default::default(),
        descriptor,
        session,
        rpc_config,
        lifecycle: lifecycle.clone(),
        client,
        development,
        authority: authority.clone(),
        codex: provider_workers.as_ref().map(|workers| workers.codex.clone()),
        preview,
    };
    shared.set(ready).map_err(|_| "Server ready twice")?;
    // Clients take the runtime file as the sign that requests are served.
    crate::environment_id::replace(tmp.into_temp_path(), &state, || Ok(false))?;
    let _published = Published(state);
    if staged {
        let (accepted, wait_for_http) = tokio::sync::oneshot::channel();
        if allow_http.send(accepted).is_err() {
            return Ok(());
        }
        tokio::select! {
            biased;
            _ = &mut stop_requested => return Ok(()),
            started = wait_for_http => if started.is_err() { return Ok(()); }
        }
    }
    if stop_requested.try_recv().is_ok() {
        return Ok(());
    }
    if let Some(workers) = &provider_workers {
        workers.activate();
    }
    if config.tailscale_serve {
        *served = Some(tailscale::server::Served::start(
            address,
            config.tailscale_serve_port,
        ));
    }
    if local_pairing {
        // The catalog lists each Codex instance as pending until its probe has answered.
        crate::provider_status::start(dir.clone());
    }
    if let Some(authority) = &authority {
        authority.workflows.warm(&dir);
    }
    let connect_startup = local_address.ip().is_loopback().then(|| {
        let dir = dir.clone();
        let descriptor = shared.get().expect("server ready").descriptor.clone();
        tokio::task::spawn_blocking(move || {
            crate::connect_cli::relay::start(&dir, local_address, &descriptor)
                .map_err(|error| error.to_string())
        })
    });
    println!("Appz Studio listening at {origin}");
    if config.browser {
        let target = if local_pairing {
            auth::startup_url(&dir, &origin)?
        } else {
            origin.clone()
        };
        open_browser(&target);
    }
    let mut connector = None;
    let outcome = tokio::select! {
        () = async {
            if let Err(error) = share::run(dir.clone(), format!("http://{local_address}")).await {
                eprintln!("Sharing stopped: {error}");
            }
            std::future::pending::<()>().await;
        }, if config.share => Ok(()),
        result = server => result.map_err(|error| error.into()).and_then(|result| result.map_err(|error| error.into())),
        _ = &mut stop_requested => Ok(()),
        () = crate::project_coordination::schedule::run(&dir), if local_pairing => Ok(()),
        () = scheduled_tasks::run(&dir), if local_execution => Ok(()),
        () = limit_sources::poll(&dir, authority.as_ref()) => Ok(()),
        () = gc::run(dir.clone()), if local_pairing => Ok(()),
        () = database_storage::run(dir.clone()), if local_pairing => Ok(()),
        () = terminal::Manager::reap(authority.as_ref()) => Ok(()),
        () = connect_activity::run(&dir, &id) => Ok(()),
        () = storage_cleanup::run(dir.clone(), authority.clone()), if local_pairing => Ok(()),
        () = crate::provider_jobs::pull_request_sync::run(dir.clone()), if local_execution => Ok(()),
        () = crate::provider_jobs::thread_handoff::departure::run(dir.clone()), if local_execution => Ok(()),
        () = async {
            match crate::legacy_history::import_pending_transcripts(&dir).await {
                Ok(0) => {}
                Ok(attempted) => {
                    println!("Legacy v1 transcript background import finished ({attempted} attempted)");
                }
                Err(error) => eprintln!("Legacy v1 transcript background import stopped: {error}"),
            }
            if legacy_thread_count != 0 {
                lifecycle.publish("legacyThreadMigration", json!({
                    "status": "complete",
                    "totalThreadCount": legacy_thread_count,
                }));
            }
            std::future::pending::<()>().await;
        } => Ok(()),
        () = async {
            if let Some(startup) = connect_startup {
                match startup.await {
                    Ok(Ok(started)) => {
                        connector = started;
                        if let Some(child) = &mut connector
                            && let Err(error) = child.run(&dir, &shared.get().expect("server ready").connector, &id).await
                        {
                            eprintln!("T3 Connect connector failed: {error}");
                        }
                    }
                    Ok(Err(error)) => eprintln!("T3 Connect startup failed: {error}"),
                    Err(error) => eprintln!("T3 Connect startup task failed: {error}"),
                }
            }
            std::future::pending::<()>().await;
        } => Ok(()),
    };
    if let Some(connector) = connector {
        let release = tokio::task::spawn_blocking(move || connector.release(&dir).map_err(|error| error.to_string())).await;
        if let Ok(Err(error)) = release {
            eprintln!("T3 Connect shutdown failed: {error}");
        }
    }
    if let Some(authority) = authority {
        tokio::task::spawn_blocking(move || authority.terminals.shutdown()).await?;
    }
    outcome
}

pub(crate) fn open_browser(origin: &str) {
    #[cfg(windows)]
    let result = std::process::Command::new("rundll32.exe")
        .args(["url.dll,FileProtocolHandler", origin])
        .spawn();
    #[cfg(target_os = "macos")]
    let result = std::process::Command::new("open").arg(origin).spawn();
    #[cfg(not(any(windows, target_os = "macos")))]
    let result = std::process::Command::new("xdg-open").arg(origin).spawn();
    match result {
        Ok(mut child) => {
            let _ = std::thread::Builder::new()
                .name("browser-reap".into())
                .spawn(move || {
                    let _ = child.wait();
                });
        }
        Err(error) => {
            eprintln!("Could not open the browser: {error}");
        }
    }
}

pub fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    if args.first().is_some_and(|arg| arg == "pair") {
        return Some(match auth::pair(&args[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("t3 pair: {e}");
                ExitCode::FAILURE
            }
        });
    }
    if args.first().is_none_or(|arg| arg != "serve") {
        return None;
    }
    Some(start(&args[1..], false))
}

pub fn start(args: &[OsString], root: bool) -> ExitCode {
    #[cfg(windows)]
    crate::provider_run::windows::keep_std_handles_private();
    let result = config(args, root).and_then(|config| {
        let runtime = tokio::runtime::Runtime::new()?;
        let shared = config.share.then(|| config.state_dir.clone());
        let mut result = runtime.block_on(run_with_owner(config));
        if let Some(dir) = shared
            && result.as_ref().is_err_and(|error| error.is::<StateDirOwned>())
        {
            result = runtime.block_on(share::running(dir));
        }
        // Dropping the runtime waits for every detached blocking task, such as startup provider
        // probes, which outlast the launcher's five-second stop grace. Node's exit does not wait.
        runtime.shutdown_timeout(Duration::from_secs(1));
        result
    });
    observability::shutdown();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("t3 serve: {error}");
            if error.is::<StateDirOwned>() {
                ExitCode::from(crate::ownership::STATE_DIR_OWNED_EXIT_CODE)
            } else if error.is::<ManagedRefusal>() {
                ExitCode::from(77)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

async fn run_with_owner(config: Config) -> Result<()> {
    let mut served = None;
    let result = run_until_owner_closes(config, &mut served).await;
    // Held out here so that a closing owner pipe, which drops `run`, still removes the route.
    if let Some(served) = served {
        served.stop().await;
    }
    result
}

async fn run_until_owner_closes(
    config: Config,
    served: &mut Option<tailscale::server::Served>,
) -> Result<()> {
    if env::var("T3CODE_TAURI_OWNER_PIPE").as_deref() != Ok("1") {
        return run(config, served).await;
    }
    let (closed, owner_closed) = tokio::sync::oneshot::channel();
    std::thread::Builder::new().name("desktop-owner-pipe".into()).spawn(move || {
        let _ = io::copy(&mut io::stdin().lock(), &mut io::sink());
        let _ = closed.send(());
    })?;
    // The OS closes the desktop's pipe even when the desktop is force-terminated.
    tokio::select! {
        biased;
        _ = owner_closed => Ok(()),
        result = run(config, served) => result,
    }
}

#[cfg(test)]
mod origin_tests {
    use super::names;

    #[test]
    fn a_host_names_the_server_with_or_without_the_default_port() {
        for (origin, host) in [
            ("http://127.0.0.1:3773", "127.0.0.1:3773"),
            ("http://127.0.0.1:80", "127.0.0.1"),
            ("http://127.0.0.1:80", "127.0.0.1:80"),
            ("http://[::1]:80", "[::1]"),
            ("http://[::1]:3773", "[0:0:0:0:0:0:0:1]:3773"),
        ] {
            assert!(names(origin, host), "{host} should name {origin}");
        }
        for (origin, host) in [
            ("http://127.0.0.1:3773", "127.0.0.1"),
            ("http://127.0.0.1:80", "127.0.0.1:81"),
            ("http://127.0.0.1:80", "localhost"),
            ("http://127.0.0.1:80", "127.0.0.1/"),
            ("http://127.0.0.1:80", "elsewhere@127.0.0.1"),
            ("http://127.0.0.1:80", "127.0.0.1?x"),
            ("http://127.0.0.1:80", " 127.0.0.1"),
            ("http://127.0.0.1:80", ""),
        ] {
            assert!(!names(origin, host), "{host:?} should not name {origin}");
        }
    }
}
