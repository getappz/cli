//! `pair --tailscale`, as `cli/pair.ts` does it.
use super::{Error, Holder, Probe};
use serde_json::Value;
use std::{fmt, fs, path::Path, thread, time::Duration};

const PROBE_ATTEMPTS: u32 = 5;
const PROBE_TIMEOUT: Duration = Duration::from_millis(2_500);

pub(crate) enum Refusal {
    Unavailable,
    NoMagicDns,
    ServeNotEnabled,
    OtherEnvironment(u16),
    ServeFailed(u16),
    OperatorRequired,
    TargetRefused(String),
    PortOccupied(u16),
    NotProxiable(String),
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => f.write_str("Could not talk to Tailscale. Is tailscaled running? Try `tailscale status`."),
            Self::NoMagicDns => f.write_str("This machine has no MagicDNS name. Run `tailscale up` and enable MagicDNS."),
            Self::ServeNotEnabled => f.write_str("Tailscale Serve is not enabled on your tailnet. Enable HTTPS certificates at https://login.tailscale.com/admin/dns, then run this command again."),
            Self::OtherEnvironment(port) => write!(f, "Tailscale Serve on HTTPS port {port} already fronts a different T3 Code server. Pass --tailscale-serve-port to publish this one on another port."),
            Self::ServeFailed(port) => write!(f, "tailscale serve failed for HTTPS port {port}. Run `tailscale serve --https={port} --bg <local-url>` by hand to see why."),
            Self::OperatorRequired => f.write_str("Tailscale refused the Serve config because this user is not its operator. Run `sudo tailscale set --operator=$USER` once, then run this command again."),
            Self::TargetRefused(host) => write!(f, "This Tailscale install can only proxy to localhost, and the server listens on {host}. Restart it with `--host 127.0.0.1` or `--host 0.0.0.0`, then run this command again."),
            Self::PortOccupied(port) => write!(f, "HTTPS port {port} on the tailnet already serves something that is not a T3 Code server. Pass --tailscale-serve-port to publish this one on another port."),
            Self::NotProxiable(url) => write!(f, "Tailscale Serve can only proxy plain-HTTP local targets, and this dev server runs at {url}. Pair without --tailscale instead."),
        }
    }
}

/// The port Serve must proxy to for the server `runtime` describes, and the host when it is not
/// plain loopback.
pub(crate) fn local_target(runtime: &Value) -> Result<(u16, Option<String>), Refusal> {
    let port = runtime["port"]
        .as_u64()
        .and_then(|port| u16::try_from(port).ok())
        .unwrap_or_default();
    if let Some(dev) = runtime["devUrl"].as_str() {
        let url = url::Url::parse(dev)
            .ok()
            .filter(|url| url.scheme() == "http");
        let Some(url) = url else {
            return Err(Refusal::NotProxiable(dev.to_owned()));
        };
        let host = url.host_str().unwrap_or_default();
        let loopback = matches!(host, "" | "localhost" | "127.0.0.1") || host.starts_with("127.");
        return Ok((
            url.port_or_known_default().unwrap_or(80),
            (!loopback).then(|| host.to_owned()),
        ));
    }
    let host = runtime["host"]
        .as_str()
        .filter(|host| !matches!(*host, "0.0.0.0" | "::" | "[::]"))
        .map(|host| {
            if host.contains(':') && !host.starts_with('[') {
                format!("[{host}]")
            } else {
                host.to_owned()
            }
        });
    Ok((port, host))
}

/// The HTTPS base URL on the tailnet that pairs with the server running on `dir`, turning Serve on
/// for it, with the notes to print.
pub(crate) fn pairing_base(dir: &Path, serve_port: u16) -> Result<(String, Vec<String>), Refusal> {
    let unavailable = |_: Error| Refusal::Unavailable;
    let status = super::status().map_err(unavailable)?;
    let name = status.magic_dns_name.ok_or(Refusal::NoMagicDns)?;
    // Without the capability `tailscale serve` blocks on an enablement URL until it times out,
    // which names neither the setting nor where to change it.
    if status.https_serve_enabled == Some(false) {
        return Err(Refusal::ServeNotEnabled);
    }
    let base = super::https_base_url(&name, serve_port).ok_or(Refusal::Unavailable)?;
    let read = |file: &str| fs::read_to_string(dir.join(file)).unwrap_or_default();
    let runtime: Value = serde_json::from_str(&read("server-runtime.json")).unwrap_or_default();
    let environment = read("environment-id");
    let ours = |id: &str| id == environment.trim();

    // Only unreachable ports or this environment's mappings are safe to reconfigure.
    match super::probe(&base, PROBE_TIMEOUT) {
        Probe::Environment(id) if !ours(&id) => {
            return Err(Refusal::OtherEnvironment(serve_port));
        }
        // A dev backend also answers /.well-known, but /pair needs the web origin.
        Probe::Environment(_) if runtime["devUrl"].is_null() => return Ok((base, Vec::new())),
        Probe::NotT3 => return Err(Refusal::PortOccupied(serve_port)),
        Probe::Environment(_) | Probe::Unreachable => {}
    }
    let (local_port, local_host) = local_target(&runtime)?;
    let target = local_host.as_deref().unwrap_or("127.0.0.1");
    // The probe above fails whenever this host cannot reach its own MagicDNS name, so the Serve
    // config, not the probe, decides whether the port is free.
    let holder = super::root_holder(serve_port, target.trim_matches(['[', ']']), local_port)
        .map_err(unavailable)?;
    if holder == Holder::Other {
        return Err(Refusal::PortOccupied(serve_port));
    }
    super::ensure_serve(local_port, serve_port, target).map_err(|error| {
        let diagnostic = match error {
            Error::Exit { diagnostic, .. } => diagnostic,
            _ => None,
        };
        match (diagnostic, &local_host) {
            (Some("unsupported-target"), Some(host)) => Refusal::TargetRefused(host.clone()),
            // Only Linux tailscaled has an operator; elsewhere a denial needs another fix.
            (Some("permission-denied"), _) if cfg!(target_os = "linux") => {
                Refusal::OperatorRequired
            }
            _ => Refusal::ServeFailed(serve_port),
        }
    })?;
    let mut notes = vec![format!(
        "Tailscale Serve now maps {base} to this server and persists across restarts. Remove it with `tailscale serve --https={serve_port} --set-path=/ off`."
    )];
    for attempt in 1..=PROBE_ATTEMPTS {
        match super::probe(&base, PROBE_TIMEOUT) {
            Probe::Environment(id) if ours(&id) => return Ok((base, notes)),
            Probe::Environment(_) => return Err(Refusal::OtherEnvironment(serve_port)),
            _ if attempt < PROBE_ATTEMPTS => thread::sleep(Duration::from_secs(1)),
            _ => {}
        }
    }
    notes.push("The HTTPS endpoint has not answered yet. First use can take a moment while Tailscale provisions certificates.".into());
    Ok((base, notes))
}
