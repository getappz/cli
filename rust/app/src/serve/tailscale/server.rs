//! What the server does with Tailscale Serve, as `server.ts` and `managedLimits.ts` do.
use super::{Error, Holder, Route};
use serde_json::Value;
use std::{net::SocketAddr, time::Duration};
use tokio::{sync::oneshot, task::JoinHandle, task::spawn_blocking};

/// The loopback URL host that reaches a server bound at `address`.
fn url_host(address: SocketAddr) -> String {
    match address {
        _ if address.ip().is_unspecified() => "127.0.0.1".into(),
        SocketAddr::V6(address) => format!("[{}]", address.ip()),
        SocketAddr::V4(address) => address.ip().to_string(),
    }
}

#[derive(Clone)]
struct Published {
    serve_port: u16,
    local_port: u16,
    url_host: String,
}

impl Published {
    fn host(&self) -> &str {
        self.url_host.trim_matches(['[', ']'])
    }
    fn holder(&self) -> Result<Holder, Error> {
        super::root_holder(self.serve_port, self.host(), self.local_port)
    }
    fn ensure(&self) -> Result<(), Error> {
        super::ensure_serve(self.local_port, self.serve_port, &self.url_host)
    }
    /// Turns Serve on, returning whether the route is still this server's to repair and remove.
    fn publish(&self) -> bool {
        let port = self.serve_port;
        match self.holder() {
            Ok(Holder::Other) => eprintln!(
                "Tailscale Serve left off; its port already serves another server or app (port {port})"
            ),
            Err(error) => eprintln!(
                "Tailscale Serve left off; its current routes could not be read (port {port}): {error}"
            ),
            Ok(_) => match self.ensure() {
                Ok(()) => println!("Tailscale Serve configured (port {port})"),
                Err(Error::Exit {
                    diagnostic: Some("unsupported-target"),
                    ..
                }) => {
                    eprintln!(
                        "Tailscale Serve left off; this Tailscale install can only proxy to localhost, not {}. Bind --host 127.0.0.1 or 0.0.0.0 instead",
                        self.url_host
                    );
                    return false;
                }
                Err(error) => {
                    eprintln!("Failed to configure Tailscale Serve (port {port}): {error}");
                    return false;
                }
            },
        }
        true
    }
    /// Startup is not the only time the route can go stale, so whoever finds it on a dead port
    /// takes it back.
    fn repair(&self) {
        if self.holder().is_ok_and(|holder| holder == Holder::Dead) && self.ensure().is_ok() {
            println!("Tailscale Serve repaired (port {})", self.serve_port);
        }
    }
    /// Another service may hold the root route by now, or it may sit under a former name, where
    /// `off` would act on the current one; only ours goes.
    fn withdraw(&self) {
        let port = self.serve_port;
        let ours = super::routes_to(self.host(), self.local_port)
            .and_then(|routes| {
                let name = super::status()?
                    .magic_dns_name
                    .map(|name| name.to_lowercase());
                Ok(routes.into_iter().find(|route| {
                    route.serve_port == u64::from(port)
                        && route.mount.as_deref() == Some("/")
                        && route.owner.is_none()
                        && route.ambiguous.is_none()
                        && route.host.as_ref().map(|host| host.to_lowercase()) == name
                }))
            })
            .unwrap_or_default();
        match ours.map(|route| super::disable(&route)) {
            Some(Ok(())) => println!("Tailscale Serve disabled (port {port})"),
            Some(Err(error)) => {
                eprintln!("Failed to disable Tailscale Serve (port {port}): {error}");
            }
            None => println!(
                "Tailscale Serve left on; its root route is not known to be ours (port {port})"
            ),
        }
    }
}

/// `--tailscale-serve` while the server runs.
pub(crate) struct Served {
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl Served {
    pub(crate) fn start(address: SocketAddr, serve_port: u16) -> Self {
        let published = Published {
            serve_port,
            local_port: address.port(),
            url_host: url_host(address),
        };
        let (stop, mut stopped) = oneshot::channel();
        let task = tokio::spawn(async move {
            let route = published.clone();
            if !spawn_blocking(move || route.publish())
                .await
                .unwrap_or_default()
            {
                return;
            }
            loop {
                tokio::select! {
                    biased;
                    _ = &mut stopped => break,
                    () = tokio::time::sleep(Duration::from_secs(30)) => {
                        let route = published.clone();
                        let _ = spawn_blocking(move || route.repair()).await;
                    }
                }
            }
            let _ = spawn_blocking(move || published.withdraw()).await;
        });
        Self { stop, task }
    }
    /// Removes the route, after any publishing still under way.
    pub(crate) async fn stop(self) {
        let _ = self.stop.send(());
        let _ = self.task.await;
    }
}

fn allows_remote(policy: &Value) -> bool {
    policy["limits"]["clients"]
        .as_array()
        .is_none_or(|clients| clients.iter().any(|client| client == "remote"))
}

fn refusal(policy: &Value, detail: &str) -> String {
    let organization = policy["organization"]
        .as_str()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("Your organization");
    format!("{organization}'s policy does not allow remote clients, {detail}.")
}

/// Why `pair --tailscale` and `--tailscale-serve` are refused under `policy`, when they are.
/// Serve stays on after the command that turns it on, so this comes before anything else.
pub(crate) fn refuse_serve(policy: &Value) -> Option<String> {
    (!allows_remote(policy)).then(|| refusal(policy, "so Tailscale Serve cannot be turned on"))
}

/// Why a server that cannot bind `host:port` does not start under `policy`, when it may not: it
/// could later take over the routes of whatever holds the port.
pub(crate) fn refuse_unbound(policy: &Value, host: &str, port: u16) -> Option<String> {
    (!allows_remote(policy)).then(|| {
        refusal(
            policy,
            &format!(
                "so the server does not start while it cannot bind {host}:{port}; if another app holds that port, the server would take over its Tailscale Serve routes"
            ),
        )
    })
}

/// Turns off the Serve routes that forward to `address`, such as one `pair --tailscale` left from
/// before the policy, and keeps every other route. Fails unless a fresh read shows no route here,
/// since `off` can exit 0 and leave it. The caller holds the port, so the routes are this server's.
pub(crate) fn close_routes_to(policy: &Value, address: SocketAddr) -> Result<(), String> {
    if allows_remote(policy) {
        return Ok(());
    }
    let host = url_host(address);
    let host = host.trim_matches(['[', ']']);
    let read = || match super::routes_to(host, address.port()) {
        Ok(routes) => Ok(routes),
        // Without the CLI, or with Tailscale down or logged out, nothing forwards.
        Err(
            Error::Spawn { missing: true, .. }
            | Error::Exit {
                diagnostic: Some("not-running" | "not-logged-in"),
                ..
            },
        ) => Ok(Vec::new()),
        Err(error) => {
            eprintln!("Tailscale Serve could not be checked: {error}");
            Err(refusal(
                policy,
                if matches!(error, Error::Timeout { .. }) {
                    "so the server does not start until Tailscale Serve can be checked, and Tailscale did not answer; open Tailscale and finish setting it up, or remove it"
                } else {
                    "so the server does not start until Tailscale Serve can be checked"
                },
            ))
        }
    };
    let found = read()?;
    if found.is_empty() {
        return Ok(());
    }
    // `off` acts on the machine's current name, so a web route under a former name stays.
    let current = found
        .iter()
        .any(|route| route.mount.is_some() && route.owner.is_none())
        .then(|| super::status().ok()?.magic_dns_name)
        .flatten()
        .map(|name| name.to_lowercase());
    let former = |route: &Route| {
        route.owner.is_none()
            && current.is_some()
            && route
                .host
                .as_ref()
                .is_some_and(|host| Some(host.to_lowercase()) != current)
    };
    // A Service is shared across the tailnet, and a foreground route lives as long as its command.
    for route in found.iter().filter(|route| {
        route.owner.is_none()
            && route.ambiguous.is_none()
            && (route.mount.is_none() || current.is_some() && !former(route))
    }) {
        if let Err(error) = super::disable(route) {
            eprintln!(
                "Tailscale Serve route could not be turned off (port {}): {error}",
                route.serve_port
            );
        }
    }
    let left = read()?;
    if left.is_empty() {
        println!("Turned off Tailscale Serve the managed policy does not allow");
        return Ok(());
    }
    let describe = |route: &Route| {
        let mount = route
            .mount
            .as_ref()
            .map_or_else(String::new, |mount| format!(" at {mount}"));
        let at = format!("port {}{mount} here", route.serve_port);
        let Some(off) = route.off_args() else {
            return format!("{at}; stop the \"tailscale serve\" command that runs it");
        };
        let name = route.host.as_deref().unwrap_or_default();
        if former(route) {
            return format!(
                "{at} under {name}, a former name of this machine, which \"tailscale serve ... off\" cannot reach; run \"tailscale serve reset\" and set up your other routes again"
            );
        }
        let command = format!("\"tailscale {}\"", off.join(" "));
        // Without the current name, `off` might act on another name's route at this path.
        if current.is_none() && route.owner.is_none() && route.host.is_some() {
            return format!(
                "{at} under {name}; if that is this machine's current name, turn it off with {command}"
            );
        }
        match &route.ambiguous {
            Some(target) => format!(
                "{at}, and its target {target} might be another service on this port; check it, then turn it off with {command}"
            ),
            None => format!("{at}; turn it off with {command}"),
        }
    };
    Err(refusal(
        policy,
        &format!(
            "so the server does not start while Tailscale Serve forwards {}",
            left.iter().map(describe).collect::<Vec<_>>().join(", and ")
        ),
    ))
}
