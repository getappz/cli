//! `remoteOpenTargets` and `directEndpoints` in `server.getConfig`, as `RemoteOpenTargets.ts` and
//! `DirectEndpoints.ts` find them. The server only accepts RPC on a loopback bind, where Node
//! advertises no bound LAN or tailnet address, so the Serve URL is the only direct endpoint.
use super::{Probe, has_listener};
use crate::serve::editors::Cache;
use serde_json::{Value, json};
use std::{
    env,
    sync::OnceLock,
    time::{Duration, Instant},
};

const SSH_PORT: u16 = 22;
/// Below the config discovery timeout, so a slow Tailscale drops only the tailnet name.
const ENDPOINT_TIMEOUT: Duration = Duration::from_secs(3);
/// Node's config discovery timeout.
const FIRST_WAIT: Duration = Duration::from_secs(5);

struct Server {
    environment_id: String,
    /// The Serve port when `--tailscale-serve` is on.
    serve_port: Option<u16>,
}
static SERVER: OnceLock<Server> = OnceLock::new();

/// Turns discovery on for this process's server.
pub(crate) fn enable(environment_id: &str, serve_port: Option<u16>) {
    let _ = SERVER.set(Server {
        environment_id: environment_id.to_owned(),
        serve_port,
    });
}

fn open_targets() -> Value {
    // Check both loopback families: sshd can be bound IPv6-only.
    let sshd = has_listener("127.0.0.1", SSH_PORT) || has_listener("::1", SSH_PORT);
    let username = env::var(if cfg!(windows) { "USERNAME" } else { "USER" })
        .ok()
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty());
    let status = super::status().ok();
    let name = status
        .as_ref()
        .filter(|status| status.running != Some(false))
        .and_then(|status| status.magic_dns_name.clone());
    let target = |kind: &str, host: String| {
        let mut target = json!({"kind": kind, "host": host});
        if let Some(username) = &username {
            target["username"] = username.as_str().into();
        }
        target
    };
    let mut targets = Vec::new();
    if !sshd {
        // sshd may listen only on the tailnet address, and Tailscale SSH needs no local sshd;
        // tailscaled alone does not prove an SSH route.
        if let Some(name) = name
            && (status.is_some_and(|status| {
                status
                    .tailnet_ipv4_addresses
                    .iter()
                    .any(|address| has_listener(address, SSH_PORT))
            }) || super::ssh_enabled().unwrap_or(false))
        {
            targets.push(target("tailscale", name));
        }
        return targets.into();
    }
    targets.extend(name.map(|name| target("tailscale", name)));
    // mDNS always uses the first label of the host name.
    if let Some(short) = crate::host_label::hostname()
        .as_deref()
        .and_then(|name| name.split('.').next())
        .map(str::trim)
        .filter(|short| !short.is_empty())
    {
        targets.push(target("mdns", format!("{short}.local")));
    }
    targets.into()
}

/// Serve setup can fail without stopping startup, so the URL is advertised only once it answers as
/// this server.
fn served_endpoints() -> Value {
    let endpoint = SERVER.get().and_then(|server| {
        let port = server.serve_port?;
        let start = Instant::now();
        let url = super::https_base_url(&super::status().ok()?.magic_dns_name?, port)?;
        let left = ENDPOINT_TIMEOUT.checked_sub(start.elapsed())?;
        matches!(super::probe(&url, left), Probe::Environment(id) if id == server.environment_id)
            .then(|| json!({"kind": "tailnet", "httpBaseUrl": url}))
    });
    endpoint.into_iter().collect()
}

/// Adds both fields to `config`, from results refreshed in the background once stale. Each probe is
/// slow on a loaded host, and this runs for every config refresh.
pub(crate) fn add_to(config: &mut Value) {
    static TARGETS: Cache = Cache::new(|| json!([]));
    static ENDPOINTS: Cache = Cache::new(|| json!([]));
    if SERVER.get().is_none() {
        return;
    }
    let targets = |wait| TARGETS.get(Duration::from_secs(60), wait, open_targets);
    // Shorter, so that a route still getting its certificate shows up without a restart.
    let endpoints = |wait| ENDPOINTS.get(Duration::from_secs(30), wait, served_endpoints);
    // Both scans start before either is waited for, within one discovery timeout.
    let start = Instant::now();
    targets(Duration::ZERO);
    endpoints(Duration::ZERO);
    config["remoteOpenTargets"] = targets(FIRST_WAIT);
    config["directEndpoints"] = endpoints(FIRST_WAIT.saturating_sub(start.elapsed()));
}
