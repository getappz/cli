use super::super::{
    Arc, READ_SCOPE, RpcId, Value, WebSocket, auth, failure, json, reply_frame, scope_denied,
};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

#[derive(Clone)]
enum Kind {
    Auth,
    ProviderAuth(String),
    ProviderInstall(String),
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
            Self::ProviderAuth(_) => super::super::provider_auth::MANAGE,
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
            Self::ProviderInstall(instance) => Some(
                super::super::provider_install::watch(authority, instance)?,
            ),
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
            "provider.auth.subscribe" => Kind::ProviderAuth(
                super::super::provider_install::instance_id(input["payload"].get("instanceId")?)?.to_owned(),
            ),
            "provider.install.subscribe" => Kind::ProviderInstall(
                super::super::provider_install::instance_id(input["payload"].get("instanceId")?)?.to_owned(),
            ),
            "subscribeProjectClones" => Kind::Clones,
            "subscribeDeviceState" => Kind::Device,
            "subscribeDiscoveredLocalServers" => {
                let urls = match payload.get("configuredUrls") {
                    Some(urls) => urls
                        .as_array()?
                        .iter()
                        .filter_map(Value::as_str)
                        .filter_map(configured_url)
                        .take(16)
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
    Some(url)
}

fn discover(urls: &[url::Url]) -> Vec<Value> {
    // shortcut: probes configured loopback URLs only, add listener discovery when Rust tracks server ownership.
    let client = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(Duration::from_millis(150))
        .build();
    let mut servers = BTreeMap::new();
    for url in urls {
        let port = url.port_or_known_default().unwrap_or_default();
        let host = url.host_str().unwrap_or_default();
        if servers.contains_key(&(port, host)) {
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
                (port, host),
                json!({"host":host,"port":port,"url":url.as_str(),
                "processName":null,"pid":null,"terminal":null}),
            );
        }
    }
    servers.into_values().collect()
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
                    || matches!(stream.kind, Kind::Auth | Kind::Discovery(_) | Kind::ProviderAuth(_) | Kind::ProviderInstall(_))),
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
