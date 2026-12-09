use super::super::{
    Arc, READ_SCOPE, RpcId, Value, WebSocket, auth, failure, json, reply_frame, scope_denied,
};
mod listeners;

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

#[derive(Clone)]
enum Kind {
    Auth,
    Clones,
    Device,
    Discovery(Vec<url::Url>),
    Preview,
    Terminal,
}

impl Kind {
    fn scope(&self) -> &'static str {
        match self {
            Self::Auth => "access:read",
            Self::Terminal => "terminal:read",
            _ => READ_SCOPE,
        }
    }

    fn snapshot(&self, authority: &auth::Authority, sid: &str) -> Result<Option<Value>, Value> {
        Ok(match self {
            Self::Auth => Some(authority.access_snapshot(sid).map_err(|_| {
                json!({"_tag":"AuthAccessStreamError","message":"Failed to load access state."})
            })?),
            Self::Clones => Some(json!([])),
            Self::Device => Some(json!({
                "hostStatus":"disabled", "hostStatuses":{}, "hosts":[], "devices":[],
                "sessions":[], "onboardingCompleted":false, "agentAccessEnabled":false,
                "hubBasePath":"/api/device-hub", "revision":0
            })),
            Self::Discovery(urls) => Some(json!(discover(urls))),
            Self::Terminal => Some(json!({
                "type":"snapshot", "terminals":[], "managerId":authority.terminal_manager_id
            })),
            Self::Preview => None,
        })
    }
}

pub(super) struct Subscription {
    kind: Kind,
    previous: Option<Value>,
    revision: u64,
    waiting_for_ack: bool,
    next_scan: Instant,
}

impl Subscription {
    pub(super) fn new(input: &Value) -> Option<Self> {
        let payload = input["payload"].as_object()?;
        let kind = match input["tag"].as_str()? {
            "subscribeAuthAccess" => Kind::Auth,
            "subscribeProjectClones" => Kind::Clones,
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
            "subscribePreviewEvents" => Kind::Preview,
            "subscribeTerminalMetadata" => Kind::Terminal,
            _ => return None,
        };
        Some(Self {
            kind,
            previous: None,
            revision: 0,
            waiting_for_ack: false,
            next_scan: Instant::now(),
        })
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

fn discover(urls: &[url::Url]) -> Vec<Value> {
    discover_with_listeners(urls, &listeners::discover(urls))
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
        if listener.agent.is_none() || servers.contains_key(&port) {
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
        "terminal": null,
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
        if ready && matches!(stream.kind, Kind::Discovery(_)) {
            stream.next_scan = now + Duration::from_secs(5);
        }
        requests.push((
            id.clone(),
            stream.kind.clone(),
            ready
                && (stream.previous.is_none()
                    || matches!(stream.kind, Kind::Auth | Kind::Discovery(_))),
        ));
    }
    let authority = authority.clone();
    let sid = sid.to_owned();
    let Ok(updates) = tokio::task::spawn_blocking(move || {
        let mut scopes = BTreeMap::new();
        requests
            .into_iter()
            .map(|(id, kind, ready)| {
                let scope = kind.scope();
                let allowed = *scopes
                    .entry(scope)
                    .or_insert_with(|| authority.has_scope(&sid, scope));
                let mut result = if !allowed {
                    Err(scope_denied(&id, scope))
                } else if ready {
                    kind.snapshot(&authority, &sid)
                        .map_err(|error| failure(&id, error))
                } else {
                    Ok(None)
                };
                if matches!(result, Ok(Some(_))) && !authority.has_scope(&sid, scope) {
                    result = Err(scope_denied(&id, scope));
                }
                (id, result)
            })
            .collect::<Vec<_>>()
    })
    .await
    else {
        return false;
    };
    for (id, result) in updates {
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
                stream.previous = Some(value.clone());
                stream.waiting_for_ack = true;
                let item = match stream.kind {
                    Kind::Auth => {
                        stream.revision += 1;
                        json!({"version":1,"revision":stream.revision,"type":"snapshot","payload":value})
                    }
                    Kind::Discovery(_) => {
                        let now =
                            chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now());
                        json!({"servers":value,"scannedAt":now.to_rfc3339(),"configuredUrlProbing":true})
                    }
                    _ => value,
                };
                json!({"_tag":"Chunk","requestId":id,"values":[item]})
            }
            Ok(None) => continue,
        };
        if socket.send(reply_frame(frame)).await.is_err() {
            return false;
        }
    }
    true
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
            discover(&urls)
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
