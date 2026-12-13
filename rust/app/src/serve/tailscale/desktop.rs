//! The desktop app's `getAdvertisedEndpoints` for Tailscale, as `tailscaleEndpointProvider.ts`
//! builds its MagicDNS entry. The server it runs binds loopback only, so there are no tailnet IP
//! entries.
use super::{PROBE_TIMEOUT, Probe};
use serde_json::{Value, json};
use std::{ffi::OsStr, process::ExitCode};

fn endpoint(url: &str, reachable: bool) -> Value {
    let (compatibility, status, description) = if reachable {
        (
            "compatible",
            "available",
            "HTTPS endpoint served by Tailscale Serve.",
        )
    } else {
        (
            "requires-configuration",
            "unavailable",
            "MagicDNS hostname. Configure Tailscale Serve for HTTPS access.",
        )
    };
    json!({
        "id": format!("tailscale-magicdns:{url}"),
        "label": "Tailscale HTTPS",
        "provider": {
            "id": "tailscale",
            "label": "Tailscale",
            "kind": "private-network",
            "isAddon": true,
        },
        "httpBaseUrl": url,
        "wsBaseUrl": url.replacen("https:", "wss:", 1),
        "reachability": "private-network",
        "compatibility": {"hostedHttpsApp": compatibility, "desktopApp": "compatible"},
        "source": "desktop-addon",
        "status": status,
        "description": description,
    })
}

/// Whether `url` answers as the server at `local_url`.
fn serves(url: &str, local_url: &str) -> bool {
    matches!(
        (super::probe(local_url, PROBE_TIMEOUT), super::probe(url, PROBE_TIMEOUT)),
        (Probe::Environment(own), Probe::Environment(served)) if own == served
    )
}

/// `__tailscale-endpoints <local URL> <Serve port> <Serve enabled>`, printing the endpoints.
pub(crate) fn print(local_url: &OsStr, serve_port: &OsStr, enabled: &OsStr) -> ExitCode {
    let (Some(local_url), Some(serve_port)) = (
        local_url.to_str(),
        serve_port.to_str().and_then(|port| port.parse::<u16>().ok()),
    ) else {
        return ExitCode::FAILURE;
    };
    let url = super::status()
        .ok()
        .and_then(|status| super::https_base_url(&status.magic_dns_name?, serve_port));
    let endpoints: Vec<_> = url
        .iter()
        .map(|url| endpoint(url, enabled == "true" && serves(url, local_url)))
        .collect();
    println!("{}", Value::from(endpoints));
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::endpoint;

    #[test]
    fn an_endpoint_that_answers_is_offered_to_the_hosted_app() {
        let served = endpoint("https://box.tail0000.ts.net:8443/", true);
        assert_eq!(served["wsBaseUrl"], "wss://box.tail0000.ts.net:8443/");
        assert_eq!(served["status"], "available");
        assert_eq!(served["compatibility"]["hostedHttpsApp"], "compatible");
    }
}
