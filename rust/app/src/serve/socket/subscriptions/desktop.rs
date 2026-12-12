use super::super::{
    Arc, READ_SCOPE, RpcId, Value, WebSocket, auth, failure, json, reply_frame, scope_denied,
};
mod listeners;
use crate::serve::{preview_sessions, terminal};

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

#[derive(Clone)]
enum Kind {
    Auth,
    ProviderAuth(String),
    Handoff(Arc<crate::codex_managed::signin::Handoff>),
    ProviderInstall(String),
    Clones,
    DatabaseStorage,
    Device,
    Discovery(Vec<url::Url>),
    Preview,
    HtmlPreviewTheme(String, Arc<crate::serve::html_preview_theme::Theme>),
    StorageCleanupReport,
    Terminal,
    TerminalOutput(&'static str),
}

impl Kind {
    fn scope(&self) -> &'static str {
        match self {
            Self::Auth => "access:read",
            Self::Terminal => "terminal:read",
            Self::ProviderAuth(_) | Self::Handoff(_) => super::super::provider_auth::MANAGE,
            Self::TerminalOutput(scope) => scope,
            _ => READ_SCOPE,
        }
    }

    fn snapshot(&self, authority: &auth::Authority, sid: &str) -> Result<Option<Value>, Value> {
        Ok(match self {
            Self::Auth => Some(authority.access_snapshot(sid).map_err(|_| {
                json!({"_tag":"AuthAccessStreamError","message":"Failed to load access state."})
            })?),
            Self::ProviderAuth(instance) => Some(
                super::super::provider_auth::watch(authority, sid, instance)?,
            ),
            Self::Handoff(handoff) => Some(handoff.poll().map_err(|(operation, detail)| {
                json!({"_tag":"ProviderSetupError","instanceId":handoff.instance(),"operation":operation,"detail":detail})
            })?),
            Self::ProviderInstall(instance) => Some(
                super::super::provider_install::watch(authority, instance)?,
            ),
            Self::Clones => Some(json!(crate::serve::project_clones::list(authority.dir()))),
            // A failed inspection keeps the last value, as Node's does.
            Self::DatabaseStorage => crate::serve::database_storage::status(authority.dir()).ok(),
            Self::Device => Some(json!({
                "hostStatus":"disabled", "hostStatuses":{}, "hosts":[], "devices":[],
                "sessions":[], "onboardingCompleted":false, "agentAccessEnabled":false,
                "hubBasePath":"/api/device-hub", "revision":0
            })),
            Self::Discovery(urls) => {
                let owners = authority.terminals.owners();
                Some(json!(discover(urls, &owners)))
            }
            Self::StorageCleanupReport => Some(crate::serve::storage_cleanup::latest()),
            Self::Terminal => Some(json!({
                "type":"snapshot", "terminals":authority.terminals.summaries(), "managerId":authority.terminals.id
            })),
            Self::HtmlPreviewTheme(thread, theme) => {
                authority.html_preview_themes.register(thread, theme);
                Some(json!(true))
            }
            Self::Preview | Self::TerminalOutput(_) => None,
        })
    }
}

pub(super) struct Subscription {
    kind: Kind,
    previous: Option<Value>,
    revision: u64,
    waiting_for_ack: bool,
    next_scan: Instant,
    output: Option<terminal::Output>,
    events: Option<preview_sessions::Events>,
}

impl Subscription {
    pub(super) fn new(input: &Value, authority: &auth::Authority) -> Option<Self> {
        let payload = input["payload"].as_object()?;
        let kind = match input["tag"].as_str()? {
            "subscribeAuthAccess" => Kind::Auth,
            "provider.auth.subscribe" => Kind::ProviderAuth(
                super::super::provider_install::instance_id(input["payload"].get("instanceId")?)?.to_owned(),
            ),
            "provider.install.subscribe" => Kind::ProviderInstall(
                super::super::provider_install::instance_id(input["payload"].get("instanceId")?)?.to_owned(),
            ),
            "subscribeProjectClones" => Kind::Clones,
            "server.getDatabaseStorage" => Kind::DatabaseStorage,
            "subscribeDeviceState" => Kind::Device,
            "subscribeDiscoveredLocalServers" => {
                let urls = match payload.get("configuredUrls") {
                    Some(urls) => urls
                        .as_array()?
                        .iter()
                        .take(32)
                        .filter_map(Value::as_str)
                        .filter_map(configured_url)
                        .collect(),
                    None => Vec::new(),
                };
                Kind::Discovery(urls)
            }
            "subscribeHtmlPreviewTheme" => Kind::HtmlPreviewTheme(
                payload.get("threadId")?.as_str().map(str::trim).filter(|thread| !thread.is_empty())?.to_owned(),
                Arc::new(crate::serve::html_preview_theme::Theme::parse(payload.get("theme")?)?),
            ),
            "subscribePreviewEvents" => Kind::Preview,
            "subscribeTerminalMetadata" => Kind::Terminal,
            "server.getStorageCleanupReport" => Kind::StorageCleanupReport,
            _ => return None,
        };
        // Subscribed here, so no change between this request and the next frame is missed.
        let events = matches!(kind, Kind::Preview).then(|| authority.previews.subscribe());
        Some(Self {
            kind,
            previous: None,
            revision: 0,
            waiting_for_ack: false,
            next_scan: Instant::now(),
            output: None,
            events,
        })
    }

    pub(super) fn handoff(handoff: crate::codex_managed::signin::Handoff) -> Self {
        Self {
            kind: Kind::Handoff(Arc::new(handoff)),
            previous: None,
            revision: 0,
            waiting_for_ack: false,
            next_scan: Instant::now(),
            output: None,
            events: None,
        }
    }

    pub(super) fn terminal(output: terminal::Output, scope: &'static str) -> Self {
        Self {
            kind: Kind::TerminalOutput(scope),
            previous: None,
            revision: 0,
            waiting_for_ack: false,
            next_scan: Instant::now(),
            output: Some(output),
            events: None,
        }
    }

    pub(super) fn ack(&mut self) {
        self.waiting_for_ack = false;
    }
}

fn configured_url(raw: &str) -> Option<url::Url> {
    if raw.len() > 2048 {
        return None;
    }
    let mut url = url::Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    if url.host_str() == Some("0.0.0.0") {
        url.set_host(Some("localhost")).ok()?;
    }
    match url.host()? {
        url::Host::Domain("localhost") => {}
        url::Host::Ipv4(ip) if ip.is_loopback() => {}
        url::Host::Ipv6(ip) if ip.is_loopback() => {}
        _ => return None,
    }
    (url.as_str().len() <= 2048).then_some(url)
}

fn discover(urls: &[url::Url], owners: &BTreeMap<u32, terminal::Key>) -> Vec<Value> {
    discover_with_listeners(urls, &listeners::discover(urls, owners))
}

fn discover_with_listeners(
    urls: &[url::Url],
    listeners: &BTreeMap<u16, listeners::Listener>,
) -> Vec<Value> {
    let client = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(Duration::from_millis(150))
        .build();
    let mut servers = BTreeMap::new();
    for url in urls {
        let port = url.port_or_known_default().unwrap_or_default();
        if servers.contains_key(&port) {
            continue;
        }
        let response = match client.get(url.as_str()).call() {
            Ok(response) | Err(ureq::Error::Status(_, response)) => response,
            Err(ureq::Error::Transport(_)) => continue,
        };
        let status = response.status();
        let navigation_redirect = matches!(status, 301 | 302 | 303 | 307 | 308)
            && response
                .header("location")
                .is_some_and(|value| !value.trim().is_empty());
        let html = (200..300).contains(&status)
            && !matches!(status, 204 | 205)
            && response.header("content-type").is_some_and(|value| {
                let media_type = value.split(';').next().unwrap_or_default().trim();
                media_type.eq_ignore_ascii_case("text/html")
                    || media_type.eq_ignore_ascii_case("application/xhtml+xml")
            });
        if navigation_redirect || html {
            servers.insert(
                port,
                server_entry(
                    port,
                    url.as_str(),
                    url.host_str().unwrap_or_default(),
                    listeners.get(&port),
                ),
            );
        }
    }
    for (&port, listener) in listeners {
        if (listener.agent.is_none() && listener.terminal.is_none()) || servers.contains_key(&port)
        {
            continue;
        }
        let fallback = format!("http://localhost:{port}");
        let url = urls
            .iter()
            .find(|url| url.port_or_known_default() == Some(port))
            .map_or(fallback.as_str(), url::Url::as_str);
        servers.insert(port, server_entry(port, url, "localhost", Some(listener)));
    }
    servers.into_values().collect()
}

fn server_entry(port: u16, url: &str, host: &str, listener: Option<&listeners::Listener>) -> Value {
    json!({
        "host": if listener.is_some() { "localhost" } else { host },
        "port": port,
        "url": url,
        "terminal": listener.and_then(|listener| listener.terminal.as_ref()).map(terminal::Key::owner),
        "pid": listener.and_then(|listener| listener.pid),
        "agent": listener.and_then(|listener| listener.agent.as_ref())
            .map(|thread| json!({"threadId": thread})),
        "processName": listener.and_then(|listener| listener.name.as_deref()),
    })
}

pub(super) async fn update(
    streams: &mut BTreeMap<RpcId, Subscription>,
    authority: &Arc<auth::Authority>,
    sid: &str,
    socket: &mut WebSocket,
) -> bool {
    if streams.is_empty() {
        return true;
    }
    let mut requests = Vec::new();
    let now = Instant::now();
    for (id, stream) in streams.iter_mut() {
        let ready = !stream.waiting_for_ack && now >= stream.next_scan;
        if ready && matches!(stream.kind, Kind::Discovery(_) | Kind::DatabaseStorage) {
            stream.next_scan = now + Duration::from_secs(5);
        }
        requests.push((
            id.clone(),
            stream.kind.clone(),
            ready
                && (stream.previous.is_none()
                    || matches!(
                        stream.kind,
                        Kind::Auth
                            | Kind::Clones
                            | Kind::DatabaseStorage
                            | Kind::Discovery(_)
                            | Kind::Terminal
                            | Kind::StorageCleanupReport
                            | Kind::ProviderAuth(_)
                            | Kind::Handoff(_)
                            | Kind::ProviderInstall(_)
                    )),
            if ready { stream.output.take() } else { None },
        ));
    }
    let authority = authority.clone();
    let sid = sid.to_owned();
    let Ok(updates) = tokio::task::spawn_blocking(move || {
        let mut scopes = BTreeMap::new();
        requests
            .into_iter()
            .map(|(id, kind, ready, mut output)| {
                let scope = kind.scope();
                let allowed = *scopes
                    .entry(scope)
                    .or_insert_with(|| authority.has_scope(&sid, scope));
                let mut result = if !allowed {
                    Err(scope_denied(&id, scope))
                } else if let Some(stream) = output.as_mut() {
                    let values = authority.terminals.output(stream);
                    Ok((!values.is_empty()).then(|| json!(values)))
                } else if ready {
                    kind.snapshot(&authority, &sid)
                        .map_err(|error| failure(&id, error))
                } else {
                    Ok(None)
                };
                if matches!(result, Ok(Some(_))) && !authority.has_scope(&sid, scope) {
                    result = Err(scope_denied(&id, scope));
                }
                (id, result, output)
            })
            .collect::<Vec<_>>()
    })
    .await
    else {
        return false;
    };
    for (id, result, output) in updates {
        if let Some(output) = output {
            streams.get_mut(&id).unwrap().output = Some(output);
        }
        let frame = match result {
            Err(frame) => {
                streams.remove(&id);
                frame
            }
            Ok(Some(value)) => {
                let stream = streams.get_mut(&id).unwrap();
                if stream.previous.as_ref() == Some(&value) {
                    continue;
                }
                let ends = matches!(stream.kind, Kind::Handoff(_))
                    && crate::codex_managed::signin::Handoff::ends(&value);
                let before = stream.previous.replace(value.clone());
                let items = match stream.kind {
                    Kind::Auth => {
                        stream.revision += 1;
                        vec![
                            json!({"version":1,"revision":stream.revision,"type":"snapshot","payload":value}),
                        ]
                    }
                    Kind::Discovery(_) => {
                        let now =
                            chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now());
                        vec![
                            json!({"servers":value,"scannedAt":now.to_rfc3339(),"configuredUrlProbing":true}),
                        ]
                    }
                    Kind::TerminalOutput(_) => {
                        stream.previous = None;
                        value.as_array().cloned().unwrap_or_default()
                    }
                    Kind::Terminal if before.is_some() => {
                        terminal_changes(&before.unwrap(), &value)
                    }
                    _ => vec![value],
                };
                if items.is_empty() {
                    continue;
                }
                stream.waiting_for_ack = true;
                let chunk = json!({"_tag":"Chunk","requestId":id,"values":items});
                // Node's handoff stream ends with its finished, failed or cancelled state.
                if ends {
                    streams.remove(&id);
                    if socket.send(reply_frame(chunk)).await.is_err() {
                        return false;
                    }
                    json!({"_tag":"Exit","requestId":id,"exit":{"_tag":"Success","value":null}})
                } else {
                    chunk
                }
            }
            Ok(None) => {
                let stream = streams.get_mut(&id).unwrap();
                let items: Vec<Value> = match &mut stream.events {
                    Some(events) if !stream.waiting_for_ack => {
                        std::iter::from_fn(|| events.try_recv().ok()).collect()
                    }
                    _ => Vec::new(),
                };
                if items.is_empty() {
                    continue;
                }
                stream.waiting_for_ack = true;
                json!({"_tag":"Chunk","requestId":id,"values":items})
            }
        };
        if socket.send(reply_frame(frame)).await.is_err() {
            return false;
        }
    }
    true
}

fn terminal_changes(before: &Value, after: &Value) -> Vec<Value> {
    fn by_key(value: &Value) -> BTreeMap<(&str, &str), &Value> {
        value["terminals"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|terminal| {
                Some((
                    (
                        terminal["threadId"].as_str()?,
                        terminal["terminalId"].as_str()?,
                    ),
                    terminal,
                ))
            })
            .collect()
    }
    let before = by_key(before);
    let after = by_key(after);
    let removals = before
        .keys()
        .filter(|key| !after.contains_key(*key))
        .map(|(thread, terminal)| json!({"type":"remove","threadId":thread,"terminalId":terminal}));
    let upserts = after
        .iter()
        .filter(|(key, value)| before.get(*key) != Some(*value))
        .map(|(_, terminal)| json!({"type":"upsert","terminal":terminal}));
    removals.chain(upserts).collect()
}

#[cfg(test)]
mod discovery_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, TcpListener};

    #[test]
    fn lists_owned_unconfigured_listeners_without_sending_http() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let listeners = BTreeMap::from([(
            port,
            listeners::Listener {
                pid: Some(std::process::id()),
                name: None,
                agent: Some("agent-thread".into()),
                terminal: None,
            },
        )]);

        let visible = discover_with_listeners(&[], &listeners);
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
        );
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0]["url"], format!("http://localhost:{port}"));
        assert_eq!(visible[0]["agent"]["threadId"], "agent-thread");
    }

    #[test]
    fn configured_loopback_aliases_share_listener_metadata() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let urls = [
            format!("http://127.0.0.1:{port}/preview"),
            format!("http://localhost:{port}/preview"),
        ]
        .map(|raw| configured_url(&raw).unwrap());
        let visible = std::thread::scope(|scope| {
            scope.spawn(|| {
                let (mut stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut request = [0; 1024];
                assert!(stream.read(&mut request).unwrap() > 0);
                stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            });
            discover(&urls, &BTreeMap::new())
        });
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0]["url"], urls[0].as_str());
        #[cfg(any(windows, target_os = "linux"))]
        if std::env::var("T3CODE_PORT_DISCOVERY").as_deref() != Ok("0") {
            assert_eq!(visible[0]["pid"], std::process::id());
            assert!(visible[0]["processName"].is_string());
        }
    }
}
