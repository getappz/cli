use super::{Secrets, TUNNEL, relay};
use serde_json::{Value, json};
use std::{
    io::Read,
    net::SocketAddrV4,
    path::Path,
    process::Stdio,
    sync::{LazyLock, Mutex},
    time::{Duration, SystemTime},
};

#[derive(Clone, Default)]
pub(super) struct ConnectorFacts {
    metrics: Option<SocketAddrV4>,
    protocol: Option<String>,
    pub(super) registered: bool,
}

#[derive(Default)]
pub(crate) struct ConnectorState {
    facts: Mutex<Option<ConnectorFacts>>,
}

pub(super) struct RunningConnector<'a>(&'a ConnectorState);

impl Drop for RunningConnector<'_> {
    fn drop(&mut self) {
        *self.0.facts.lock().unwrap() = None;
    }
}

impl ConnectorFacts {
    pub(super) fn observe(&mut self, line: &str) {
        static METRICS: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(r"\bStarting metrics server on (127\.0\.0\.1:\d+)/metrics\b").unwrap()
        });
        static PROTOCOL: LazyLock<regex::Regex> =
            LazyLock::new(|| regex::Regex::new(r"\bprotocol=(\w+)").unwrap());
        let metrics = METRICS
            .captures(line)
            .and_then(|capture| capture[1].parse::<SocketAddrV4>().ok())
            .filter(|address| address.port() != 0);
        let registered = line.contains("Registered tunnel connection");
        if metrics.is_none() && !registered {
            return;
        }
        if let Some(address) = metrics {
            self.metrics.get_or_insert(address);
        }
        if registered {
            self.registered = true;
            self.protocol = PROTOCOL.captures(line).map(|capture| capture[1].to_owned());
        }
    }
}

pub(super) const INITIAL_READINESS_THRESHOLD: u32 = 6;

impl RunningConnector<'_> {
    pub(super) fn observe(&self, line: &str) {
        self.0
            .facts
            .lock()
            .unwrap()
            .as_mut()
            .expect("connector is running")
            .observe(line);
    }

    pub(super) fn registered(&self) -> bool {
        self.0
            .facts
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|facts| facts.registered)
    }

    /// The service cloudflared routes the public hostname to, from the ingress the edge pushed,
    /// as Node's `inspectConnector` reads it; `None` while unknown.
    pub(super) async fn ingress_origin(&self) -> Option<String> {
        let address = self.0.facts.lock().unwrap().as_ref()?.metrics?;
        let config = tokio::task::spawn_blocking(move || metrics(address, "config"))
            .await
            .ok()??;
        config["config"]["ingress"]
            .as_array()?
            .iter()
            .find(|rule| rule["hostname"].as_str().is_some_and(|name| !name.is_empty()))?
            ["service"]
            .as_str()
            .map(str::to_owned)
    }

    pub(super) async fn wait_until_unready(&self, threshold: &mut u32) {
        const MAX_THRESHOLD: u32 = 60;
        let mut failures = 0;
        loop {
            tokio::time::sleep(Duration::from_secs(30)).await;
            let address = self
                .0
                .facts
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|facts| facts.metrics);
            let Some(address) = address else { continue };
            let status = tokio::task::spawn_blocking(move || {
                metrics_response(address, "ready").map(|reply| reply.status())
            })
            .await
            .ok()
            .flatten();
            match status {
                Some(200) => {
                    failures = 0;
                    *threshold = INITIAL_READINESS_THRESHOLD;
                }
                Some(503) => {
                    failures += 1;
                    if failures >= *threshold {
                        *threshold = (*threshold * 2).min(MAX_THRESHOLD);
                        return;
                    }
                }
                _ => {}
            }
        }
    }
}

enum Probe {
    Skipped,
    Http(u16, Option<String>),
    Dns(Option<bool>),
    Network,
}

fn response(
    result: Result<ureq::Response, ureq::Error>,
) -> Result<ureq::Response, ureq::Transport> {
    match result {
        Ok(reply) | Err(ureq::Error::Status(_, reply)) => Ok(reply),
        Err(ureq::Error::Transport(error)) => Err(error),
    }
}

fn metrics_response(address: SocketAddrV4, path: &str) -> Option<ureq::Response> {
    let agent = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(Duration::from_secs(5))
        .build();
    response(agent.get(&format!("http://{address}/{path}")).call()).ok()
}

fn metrics(address: SocketAddrV4, path: &str) -> Option<Value> {
    let reply = metrics_response(address, path)?;
    serde_json::from_reader(reply.into_reader().take(1024 * 1024)).ok()
}

fn probe(hostname: &str) -> Probe {
    let Ok(endpoint) = url::Url::parse(&format!("https://{hostname}")) else {
        return Probe::Skipped;
    };
    if !endpoint.username().is_empty()
        || endpoint.password().is_some()
        || endpoint.path() != "/"
        || endpoint.query().is_some()
        || endpoint.fragment().is_some()
    {
        return Probe::Skipped;
    }
    let Ok(agent) = relay::relay_http(Duration::from_secs(10)) else {
        return Probe::Network;
    };
    let url = endpoint
        .join("/.well-known/t3/environment")
        .expect("HTTPS endpoint");
    match response(
        agent
            .get(url.as_str())
            .set("Accept", "application/json")
            .call(),
    ) {
        Ok(reply) => {
            let status = reply.status();
            let code = if status == 530 {
                static CODE: LazyLock<regex::Regex> = LazyLock::new(|| {
                    regex::Regex::new(r#"(?i)error[_ ]code"?:\s*(\d{4})"#).unwrap()
                });
                let mut body = String::new();
                let _ = reply
                    .into_reader()
                    .take(64 * 1024)
                    .read_to_string(&mut body);
                CODE.captures(&body).map(|capture| capture[1].to_owned())
            } else {
                None
            };
            Probe::Http(status, code)
        }
        Err(error) if error.kind() == ureq::ErrorKind::Dns => {
            Probe::Dns(endpoint.host_str().and_then(exists_in_public_dns))
        }
        Err(_) => Probe::Network,
    }
}

fn exists_in_public_dns(hostname: &str) -> Option<bool> {
    let agent = relay::relay_http(Duration::from_secs(5)).ok()?;
    let reply = agent
        .get("https://1.1.1.1/dns-query")
        .query("name", hostname)
        .query("type", "A")
        .set("Accept", "application/dns-json")
        .call()
        .ok()?;
    let body: Value = serde_json::from_reader(reply.into_reader().take(64 * 1024)).ok()?;
    match body["Status"].as_i64()? {
        0 => Some(true),
        3 => Some(false),
        _ => None,
    }
}

async fn edge_reachable() -> bool {
    async fn connect(host: &str) -> bool {
        tokio::time::timeout(
            Duration::from_secs(5),
            tokio::net::TcpStream::connect((host, 7844)),
        )
        .await
        .is_ok_and(|result| result.is_ok())
    }
    let (first, second) = tokio::join!(
        connect("region1.v2.argotunnel.com"),
        connect("region2.v2.argotunnel.com")
    );
    first || second
}

async fn exit_node_hint() -> Option<String> {
    let mut command = tokio::process::Command::new(if cfg!(windows) {
        "tailscale.exe"
    } else {
        "tailscale"
    });
    command
        .args(["status", "--json"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x08000000);
    let output = tokio::time::timeout(Duration::from_secs(2), command.output())
        .await
        .ok()?
        .ok()?;
    let status: Value = serde_json::from_slice(&output.stdout).ok()?;
    status["ExitNodeStatus"].as_object()?;
    let name = status["Peer"]
        .as_object()
        .and_then(|peers| peers.values().find(|peer| peer["ExitNode"] == true))
        .and_then(|peer| {
            peer["DNSName"]
                .as_str()
                .and_then(|dns| dns.split('.').next())
                .filter(|name| !name.is_empty())
                .or_else(|| peer["HostName"].as_str().map(str::trim))
        })
        .filter(|name| !name.is_empty())
        .map_or_else(String::new, |name| format!(" \"{name}\""));
    Some(format!(
        "Tailscale exit node{name} is on. Traffic to Cloudflare goes through it."
    ))
}

fn ingress_hostname(config: &Value) -> Option<String> {
    config["config"]["ingress"].as_array()?.iter().find_map(|rule| {
        rule["hostname"].as_str().filter(|name| !name.is_empty()).map(str::to_owned)
    })
}

impl ConnectorState {
    /// The public hostname the running connector serves, as Node's `inspectConnector` reads it.
    pub(crate) async fn hostname(&self) -> Option<String> {
        let address = self.facts.lock().unwrap().as_ref()?.metrics?;
        let config = tokio::task::spawn_blocking(move || metrics(address, "config"))
            .await
            .ok()??;
        ingress_hostname(&config)
    }

    pub(super) fn started(&self, facts: ConnectorFacts) -> RunningConnector<'_> {
        *self.facts.lock().unwrap() = Some(facts);
        RunningConnector(self)
    }

    pub(crate) async fn check(&self, dir: &Path) -> Value {
        let connector = self.facts.lock().unwrap().clone();
        let secrets = Secrets(dir.join("secrets"));
        let configured =
            tokio::task::spawn_blocking(move || secrets.get(TUNNEL).ok().flatten().is_some())
                .await
                .unwrap_or_default();
        if !configured {
            return failure(
                "not_linked",
                "The server has not set up a T3 Connect tunnel.",
                "Run `t3 connect`, then restart T3 Code so it applies the link.",
                None,
            );
        }
        let Some(connector) = connector else {
            return failure(
                "connector_not_running",
                "The tunnel client (cloudflared) is not running.",
                "Restart T3 Code. If it stays down, check the server log for relay client errors.",
                None,
            );
        };

        let (ready, endpoint) = if let Some(address) = connector.metrics {
            let (ready, config) = tokio::join!(
                tokio::task::spawn_blocking(move || metrics(address, "ready")),
                tokio::task::spawn_blocking(move || metrics(address, "config")),
            );
            let ready = ready
                .ok()
                .flatten()
                .and_then(|value| value["readyConnections"].as_i64());
            let hostname = config.ok().flatten().and_then(|value| ingress_hostname(&value));
            let endpoint = match hostname {
                Some(hostname) if ready != Some(0) => {
                    tokio::task::spawn_blocking(move || probe(&hostname))
                        .await
                        .unwrap_or(Probe::Network)
                }
                _ => Probe::Skipped,
            };
            (ready, endpoint)
        } else {
            (None, Probe::Skipped)
        };
        if matches!(endpoint, Probe::Http(200, _)) {
            return json!({
                "status": "reachable", "checkedAt": checked_at(),
                "readyConnections": ready, "protocol": connector.protocol,
            });
        }
        if ready.unwrap_or_default() == 0
            && !matches!(endpoint, Probe::Http(502, _) | Probe::Dns(_))
            && !edge_reachable().await
        {
            let exit_node = exit_node_hint().await;
            return failure(
                "edge_unreachable",
                "Cloudflare's tunnel port (7844) times out from this machine.",
                if exit_node.is_some() {
                    "tailscale set --exit-node=   (or allow outbound 7844 on that network)"
                } else {
                    "Allow outbound TCP and UDP port 7844, or turn off the VPN or firewall that blocks it."
                },
                exit_node
                    .as_deref()
                    .or(Some("A VPN, proxy, or firewall may block it.")),
            );
        }
        if matches!(endpoint, Probe::Http(502, _)) {
            return failure(
                "origin_unreachable",
                "The tunnel is up, but it cannot reach the T3 server on this machine.",
                "Restart T3 Code so the tunnel uses the port the server listens on.",
                None,
            );
        }
        if matches!(endpoint, Probe::Skipped) || ready == Some(0) {
            return failure(
                "connector_not_ready",
                "cloudflared has not connected to Cloudflare yet.",
                "Wait a minute. If it stays, check the network and the server log.",
                None,
            );
        }
        const RESTART: &str = "Restart T3 Code. If it stays, run `t3 connect` again.";
        match endpoint {
            Probe::Http(530, None) => failure(
                "no_connector",
                "Cloudflare has no live connection from this machine for the tunnel.",
                RESTART,
                None,
            ),
            Probe::Http(530, Some(code)) if code == "1033" => failure(
                "no_connector",
                "Cloudflare has no live connection from this machine for the tunnel.",
                RESTART,
                None,
            ),
            Probe::Http(530, Some(code)) if code == "1016" => failure(
                "dns_failed",
                "The T3 Connect address no longer points to this machine's tunnel (Cloudflare error 1016). T3 Connect may have removed this environment.",
                "Link this environment again. Turn T3 Connect off and on in Settings > Sharing & access, or run `t3 connect link` and then restart T3 Code.",
                None,
            ),
            Probe::Http(status, code) => {
                let detail =
                    code.map_or_else(String::new, |code| format!(" (Cloudflare error {code})"));
                failure(
                    "unexpected_response",
                    &format!("The T3 Connect address answered with HTTP {status}{detail}."),
                    RESTART,
                    None,
                )
            }
            Probe::Dns(Some(true)) => failure(
                "dns_failed",
                "The T3 Connect address resolves in public DNS, but this network's DNS still has an old cached answer that it does not exist.",
                "Wait. The cached answer usually clears within about 30 minutes.",
                exit_node_hint().await.as_deref(),
            ),
            Probe::Dns(Some(false)) => failure(
                "dns_failed",
                "The T3 Connect address is missing from public DNS. The relay did not publish it.",
                RESTART,
                None,
            ),
            Probe::Dns(None) => failure(
                "dns_failed",
                "The T3 Connect address does not resolve from this machine.",
                "Check the DNS settings on this machine or its VPN.",
                exit_node_hint().await.as_deref(),
            ),
            Probe::Network => failure(
                "timeout",
                "The T3 Connect address did not answer from this machine.",
                "Check the network, VPN, or proxy on this machine.",
                exit_node_hint().await.as_deref(),
            ),
            Probe::Skipped => unreachable!("missing probe handled above"),
        }
    }
}

fn checked_at() -> String {
    chrono::DateTime::<chrono::Utc>::from(SystemTime::now())
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn failure(cause: &str, reason: &str, fix: &str, hint: Option<&str>) -> Value {
    json!({
        "status": "unreachable", "checkedAt": checked_at(),
        "cause": cause, "reason": reason, "hint": hint, "fix": fix,
    })
}

pub(super) fn format_status(result: &Value) -> Option<String> {
    match result["status"].as_str()? {
        "reachable" => {
            let mut parts =
                vec!["✓ Other devices can reach this machine · Tunnel connected".to_owned()];
            if let Some(count) = result["readyConnections"].as_i64() {
                let suffix = if count == 1 { "" } else { "s" };
                parts.push(format!("{count} connection{suffix}"));
            }
            if let Some(protocol) = result["protocol"]
                .as_str()
                .filter(|value| !value.is_empty())
            {
                parts.push(protocol.to_uppercase());
            }
            Some(parts.join(" · "))
        }
        "unreachable" => {
            let anchor = match result["cause"].as_str()? {
                "not_linked" => "sign-in-account-or-link-problems",
                "connector_not_running" | "connector_not_ready" | "no_connector" => {
                    "the-hosts-tunnel-is-offline"
                }
                "edge_unreachable" => "port-7844-is-blocked-on-the-host",
                "origin_unreachable" | "unexpected_response" => {
                    "the-tunnel-works-but-t3-code-does-not-answer"
                }
                "dns_failed" | "timeout" => "the-t3-connect-address-does-not-resolve-or-answer",
                _ => return None,
            };
            let hint = result["hint"]
                .as_str()
                .map_or_else(String::new, |hint| format!("\n  {hint}"));
            Some(format!(
                "✕ T3 Connect is NOT reachable from other devices\n  {}{hint}\n  Fix: {}\n  More info: https://github.com/pingdotgg/t3code/blob/main/docs/user/t3-connect-troubleshooting.md#{anchor}",
                result["reason"].as_str()?,
                result["fix"].as_str()?,
            ))
        }
        _ => None,
    }
}
