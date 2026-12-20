//! The `tailscale` CLI, as `packages/tailscale/src/tailscale.ts` drives it.
use regex::Regex;
use serde_json::{Map, Value};
use std::{
    env,
    ffi::OsString,
    io,
    net::{Ipv4Addr, Ipv6Addr, TcpStream, ToSocketAddrs},
    path::PathBuf,
    process::Command,
    sync::{LazyLock, Mutex, PoisonError},
    time::{Duration, Instant},
};

pub(crate) mod desktop;
pub(crate) mod discovery;
pub(crate) mod pair;
pub(crate) mod server;

pub(crate) const DEFAULT_SERVE_PORT: u16 = 443;
/// `tailscale status` has been measured at up to 2.6 s on Windows.
const STATUS_TIMEOUT: Duration = Duration::from_millis(3_500);
const SERVE_TIMEOUT: Duration = Duration::from_secs(10);
const PROBE_TIMEOUT: Duration = Duration::from_millis(2_500);
/// A large tailnet's `status` lists every peer.
const MAX_OUTPUT: u64 = 16 * 1024 * 1024;

/// Carries labels only: stderr can hold auth keys and node names, and these are logged.
#[derive(Debug)]
pub(crate) enum Error {
    Spawn {
        command: &'static str,
        /// No CLI is there at all, as opposed to one that will not run.
        missing: bool,
    },
    Exit {
        command: &'static str,
        code: i32,
        diagnostic: Option<&'static str>,
    },
    Timeout {
        command: &'static str,
        limit: Duration,
    },
    Parse,
    HttpsDisabled,
}
type Result<T> = std::result::Result<T, Error>;

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn { command, .. } => write!(f, "Failed to spawn tailscale {command}."),
            Self::Exit { command, code, .. } => {
                write!(f, "tailscale {command} exited with code {code}.")
            }
            Self::Timeout { command, limit } => write!(
                f,
                "tailscale {command} timed out after {}ms.",
                limit.as_millis()
            ),
            Self::Parse => f.write_str("Failed to decode tailscale status JSON."),
            Self::HttpsDisabled => f.write_str(
                "Tailscale Serve needs HTTPS enabled on the tailnet. Enable HTTPS certificates at https://login.tailscale.com/admin/dns.",
            ),
        }
    }
}
impl std::error::Error for Error {}

static DIAGNOSTICS: LazyLock<[(Regex, &str); 5]> = LazyLock::new(|| {
    [
        ("handler does not exist", "no-existing-handler"),
        ("not logged in|logged out|needs? login", "not-logged-in"),
        // Only answers that confirm no daemon; a dial can also fail for want of permission.
        (
            r"doesn't appear to be running|tailscaled\.service not running|tailscale is stopped|tailscaled: the system cannot find the file specified|failed to connect to local tailscale[\s\S]*(connection refused|no such file or directory|cannot find the file)",
            "not-running",
        ),
        (
            "permission denied|access denied|must be root|operation not permitted",
            "permission-denied",
        ),
        // The macOS apps, and tailscaled without SO_MARK, proxy only to localhost.
        (
            "doesn't support connecting to remote destinations",
            "unsupported-target",
        ),
    ]
    .map(|(pattern, name)| (Regex::new(&format!("(?i){pattern}")).unwrap(), name))
});

fn diagnose(stderr: &str) -> Option<&'static str> {
    (!stderr.trim().is_empty()).then(|| {
        DIAGNOSTICS
            .iter()
            .find(|(pattern, _)| pattern.is_match(stderr))
            .map_or("unknown", |(_, name)| name)
    })
}

pub(crate) struct Status {
    /// `tailscale down` keeps the machine's name, so a name alone does not mean it is reachable.
    pub(crate) running: Option<bool>,
    pub(crate) magic_dns_name: Option<String>,
    pub(crate) tailnet_ipv4_addresses: Vec<String>,
    /// `None` when an older CLI reports no capability map, so `serve` is still attempted.
    pub(crate) https_serve_enabled: Option<bool>,
}

fn object(raw: &str) -> Result<Map<String, Value>> {
    match serde_json::from_str(raw) {
        Ok(Value::Object(object)) => Ok(object),
        _ => Err(Error::Parse),
    }
}

/// A field that may be absent, but must otherwise be an object.
fn optional_object<'a>(
    object: &'a Map<String, Value>,
    key: &str,
) -> Result<Option<&'a Map<String, Value>>> {
    object
        .get(key)
        .map(|value| value.as_object().ok_or(Error::Parse))
        .transpose()
}

pub(crate) fn parse_status(raw: &str) -> Result<Status> {
    let status = object(raw)?;
    let own = optional_object(&status, "Self")?;
    let field = |key| own.and_then(|own| own.get(key));
    Ok(Status {
        running: status.get("BackendState").map(|state| state == "Running"),
        magic_dns_name: field("DNSName")
            .and_then(Value::as_str)
            .map(str::trim)
            .map(|name| name.strip_suffix('.').unwrap_or(name))
            .filter(|name| !name.is_empty())
            .map(str::to_owned),
        tailnet_ipv4_addresses: field("TailscaleIPs")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|address| is_tailscale_ipv4(address))
            .map(str::to_owned)
            .collect(),
        https_serve_enabled: field("CapMap")
            .and_then(Value::as_object)
            .map(|capabilities| capabilities.contains_key("https")),
    })
}

pub(crate) struct ExitNode {
    pub(crate) name: Option<String>,
    /// Parsed as the original parses it; neither side's messages use it.
    #[allow(dead_code)]
    pub(crate) online: bool,
}

/// `ExitNodeStatus` is present only while an exit node is in use; its name is on the marked peer.
pub(crate) fn parse_exit_node(raw: &str) -> Result<Option<ExitNode>> {
    let status = object(raw)?;
    let exit = optional_object(&status, "ExitNodeStatus")?;
    let peers = optional_object(&status, "Peer")?;
    if peers.is_some_and(|peers| !peers.values().all(Value::is_object)) {
        return Err(Error::Parse);
    }
    Ok(exit.map(|exit| {
        let peer = peers.and_then(|peers| peers.values().find(|peer| peer["ExitNode"] == true));
        let text = |key: &str| peer.and_then(|peer| peer[key].as_str());
        // The DNS label is the tailnet machine name; HostName is the OS name and ignores renames.
        let label = text("DNSName")
            .and_then(|name| name.split('.').next())
            .filter(|label| !label.is_empty());
        let host = text("HostName")
            .map(str::trim)
            .filter(|host| !host.is_empty());
        ExitNode {
            name: label.or(host).map(str::to_owned),
            online: exit.get("Online") == Some(&Value::Bool(true)),
        }
    }))
}

/// `tailscale down` clears `WantRunning` but keeps `RunSSH`, so both count.
pub(crate) fn parse_ssh_enabled(raw: &str) -> Result<bool> {
    let prefs = object(raw)?;
    Ok(prefs.get("RunSSH") == Some(&Value::Bool(true))
        && prefs.get("WantRunning") != Some(&Value::Bool(false)))
}

pub(crate) fn is_tailscale_ipv4(address: &str) -> bool {
    // Read as JavaScript's `parseInt` reads each part: leading space, then digits, then anything.
    let parse = |part: &str| {
        let part = part.trim_start();
        let part = part.strip_prefix('+').unwrap_or(part);
        let end = part
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(part.len());
        part[..end].parse::<u8>().ok()
    };
    let parts: Vec<_> = address.split('.').map(parse).collect();
    matches!(parts[..], [Some(100), Some(64..=127), Some(_), Some(_)])
}

pub(crate) fn https_base_url(magic_dns_name: &str, serve_port: u16) -> Option<String> {
    let mut url = url::Url::parse(&format!("https://{magic_dns_name}")).ok()?;
    if serve_port != DEFAULT_SERVE_PORT {
        url.set_port(Some(serve_port)).ok()?;
    }
    url.set_path("/");
    Some(url.into())
}

/// A Serve route: a web handler at `mount` on `serve_port`, or a TCP forward without one.
pub(crate) struct Route {
    pub(crate) serve_port: u64,
    pub(crate) mount: Option<String>,
    /// The machine name a web route serves under.
    pub(crate) host: Option<String>,
    /// A target, such as a name, that may dial this server or another service on the same port.
    pub(crate) ambiguous: Option<String>,
    /// The Tailscale Service it belongs to, or `foreground` for a `tailscale serve` still running.
    pub(crate) owner: Option<String>,
}

impl Route {
    /// The `tailscale` arguments that turn the route off; a foreground route ends with its command.
    /// A web route names its path: without one the CLI removes every handler on the port.
    pub(crate) fn off_args(&self) -> Option<Vec<String>> {
        if self.owner.as_deref() == Some("foreground") {
            return None;
        }
        let mut args = vec!["serve".to_owned()];
        args.extend(
            self.owner
                .as_ref()
                .map(|owner| format!("--service={owner}")),
        );
        match &self.mount {
            None => args.push(format!("--tcp={}", self.serve_port)),
            Some(mount) => args.extend([
                format!("--https={}", self.serve_port),
                format!("--set-path={mount}"),
            ]),
        }
        args.push("off".into());
        Some(args)
    }
}

/// `tailscale serve status --json`, checked for its shape. A node without Serve prints `null`.
fn serve_config(raw: &str) -> Option<Value> {
    fn record(value: Option<&Value>, item: fn(&Value) -> bool) -> bool {
        value.is_none_or(|value| value.as_object().is_some_and(|all| all.values().all(item)))
    }
    fn text(value: Option<&Value>) -> bool {
        value.is_none_or(Value::is_string)
    }
    fn config(value: &Value) -> bool {
        value.is_object()
            && record(value.get("TCP"), |handler| {
                handler.is_object() && text(handler.get("TCPForward"))
            })
            && record(value.get("Web"), |site| {
                site.is_object()
                    && record(site.get("Handlers"), |handler| {
                        handler.is_object() && text(handler.get("Proxy"))
                    })
            })
    }
    let status: Value = serde_json::from_str(raw).ok()?;
    let valid = status.is_null()
        || config(&status)
            && record(status.get("Services"), config)
            && record(status.get("Foreground"), config);
    valid.then_some(status)
}

fn entries<'a>(value: &'a Value, key: &str) -> impl Iterator<Item = (&'a String, &'a Value)> {
    value
        .get(key)
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
}

pub(crate) fn normalize_hostname(host: &str) -> String {
    let host = host.to_lowercase();
    let host = host.strip_prefix('[').unwrap_or(&host);
    let host = host.strip_suffix(']').unwrap_or(host);
    host.trim_end_matches('.').to_owned()
}

#[derive(Clone, Copy)]
enum Reach {
    Exact,
    Either,
}

/// Whether a proxy to `hostname` dials `bind_host`. `0.0.0.0` reaches 127.0.0.1. `[::]` may reach
/// either loopback, and a name such as `localhost` may resolve to whatever the server binds.
fn reaches(hostname: &str, bind_host: &str) -> Option<Reach> {
    let mut address = normalize_hostname(hostname);
    // Compare IPv6 by value: 0:0:0:0:0:ffff:7f00:1 and ::ffff:7f00:1 are 127.0.0.1.
    if let Ok(ip) = address.parse::<Ipv6Addr>() {
        address = ip
            .to_ipv4_mapped()
            .map_or_else(|| ip.to_string(), |mapped| mapped.to_string());
    } else if let Some(mapped) = address.strip_prefix("::ffff:") {
        address = mapped.to_owned();
    }
    // Strict, as Go's ParseIP is; anything else, such as `127.1`, goes to the resolver.
    if !address.contains(':') && address.parse::<Ipv4Addr>().is_err() {
        return Some(Reach::Either);
    }
    if address == "::" {
        return matches!(bind_host, "127.0.0.1" | "::1").then_some(Reach::Either);
    }
    let address = if address == "0.0.0.0" {
        "127.0.0.1"
    } else {
        &address
    };
    (address == bind_host).then_some(Reach::Exact)
}

/// The URL Tailscale's proxy dials for a handler's `Proxy`, expanded as `expandProxyArg` does.
fn expand_proxy(proxy: &str) -> String {
    if !proxy.is_empty() && proxy.bytes().all(|b| b.is_ascii_digit()) {
        format!("http://127.0.0.1:{proxy}")
    } else if let Some(rest) = proxy.strip_prefix("https+insecure://") {
        format!("https://{rest}")
    } else if ["http://", "https://", "unix:"]
        .iter()
        .any(|scheme| proxy.starts_with(scheme))
    {
        proxy.to_owned()
    } else {
        format!("http://{proxy}")
    }
}

/// The host and port a target dials, read as Go's `url.Parse` reads it rather than as a WHATWG
/// URL, which rejects `box.1` and rewrites `127.1`; none for a Unix socket.
fn dialed(url: &str) -> Option<(&str, u64)> {
    static TARGET: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(https?|tcp)://(?:[^@/?#]*@)?(\[[^\]]*\]|[^/?#:]*)(?::([0-9]*))?")
            .unwrap()
    });
    let found = TARGET.captures(url)?;
    let port = match found.get(3).map(|port| port.as_str()) {
        Some(port) if !port.is_empty() => port.parse().unwrap_or(u64::MAX),
        _ if found[1].eq_ignore_ascii_case("https") => 443,
        _ => 80,
    };
    Some((found.get(2)?.as_str(), port))
}

fn reaches_target<'a>(url: &'a str, host: &str, port: u16) -> Option<(Reach, &'a str)> {
    let (hostname, dialed_port) = dialed(url)?;
    if dialed_port != u64::from(port) {
        return None;
    }
    Some((reaches(hostname, host)?, hostname))
}

/// The port a `host:port` key of the `Web` map serves.
fn web_port(host_port: &str) -> Option<(&str, u64)> {
    let (host, port) = host_port.rsplit_once(':')?;
    Some((host, port.parse().ok()?))
}

fn routes_in(config: &Value, owner: Option<&str>, host: &str, port: u16) -> Vec<Route> {
    let reached = |url: &str| {
        reaches_target(url, host, port).map(|(reach, hostname)| match reach {
            Reach::Either => Some(hostname.to_owned()),
            Reach::Exact => None,
        })
    };
    let owner = owner.map(str::to_owned);
    let mut tcp: Vec<_> = entries(config, "TCP")
        .filter_map(|(serve_port, handler)| {
            let forward = handler["TCPForward"]
                .as_str()
                .filter(|forward| !forward.starts_with("unix:"))?;
            Some(Route {
                serve_port: serve_port.parse().ok()?,
                mount: None,
                host: None,
                ambiguous: reached(&format!("tcp://{forward}"))?,
                owner: owner.clone(),
            })
        })
        .collect();
    // JavaScript lists numeric keys in ascending order.
    tcp.sort_by_key(|route| route.serve_port);
    for (host_port, site) in entries(config, "Web") {
        let Some((name, serve_port)) = web_port(host_port) else {
            continue;
        };
        for (mount, handler) in entries(site, "Handlers") {
            let Some(proxy) = handler["Proxy"].as_str() else {
                continue;
            };
            let Some(ambiguous) = reached(&expand_proxy(proxy)) else {
                continue;
            };
            tcp.push(Route {
                serve_port,
                mount: Some(mount.clone()),
                host: Some(name.to_owned()),
                ambiguous,
                owner: owner.clone(),
            });
        }
    }
    tcp
}

/// The Serve routes that forward to the server bound at `host:port`, or `None` when the status
/// cannot be read.
pub(crate) fn parse_routes_to(raw: &str, host: &str, port: u16) -> Option<Vec<Route>> {
    let status = serve_config(raw)?;
    let mut routes = routes_in(&status, None, host, port);
    for (name, service) in entries(&status, "Services") {
        routes.extend(routes_in(service, Some(name), host, port));
    }
    for (_, session) in entries(&status, "Foreground") {
        routes.extend(routes_in(session, Some("foreground"), host, port));
    }
    Some(routes)
}

/// A handler at the root of a Serve port: this server's, or another with the loopback port it dials.
pub(crate) enum RootHolder {
    Ours,
    Other(Option<(String, u64)>),
}

fn is_loopback_name(host: &str) -> bool {
    host == "localhost"
        || host == "::1"
        || host.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_loopback())
}

/// What answers at the root of `serve_port` outside any Tailscale Service, or `None` when the
/// status cannot be read.
pub(crate) fn parse_root_holders(
    raw: &str,
    serve_port: u16,
    host: &str,
    port: u16,
) -> Option<Vec<RootHolder>> {
    let config = serve_config(raw)?;
    let mut holders = Vec::new();
    if config["TCP"][serve_port.to_string()]["TCPForward"].is_string() {
        holders.push(RootHolder::Other(None));
    }
    for (host_port, site) in entries(&config, "Web") {
        let Some(root) = site.get("Handlers").and_then(|handlers| handlers.get("/")) else {
            continue;
        };
        if web_port(host_port).map(|(_, served)| served) != Some(u64::from(serve_port)) {
            continue;
        }
        let Some(proxy) = root["Proxy"].as_str() else {
            holders.push(RootHolder::Other(None));
            continue;
        };
        let url = expand_proxy(proxy);
        holders.push(if reaches_target(&url, host, port).is_some() {
            RootHolder::Ours
        } else {
            RootHolder::Other(
                dialed(&url)
                    .map(|(host, port)| (normalize_hostname(host), port))
                    .filter(|(host, _)| is_loopback_name(host)),
            )
        });
    }
    Some(holders)
}

/// The CLI on `PATH`, or on the login shell's for a server a desktop started, whose own is short.
fn program() -> Option<PathBuf> {
    let name = if cfg!(windows) {
        "tailscale.exe"
    } else {
        "tailscale"
    };
    let find = |path: OsString| {
        env::split_paths(&path)
            .filter(|directory| directory.is_absolute())
            .map(|directory| directory.join(name))
            .find(|file| file.is_file())
    };
    find(env::var_os("PATH").unwrap_or_default())
        .or_else(|| find(super::desktop_providers::host_path()))
}

fn run(command: &'static str, args: &[&str], limit: Duration) -> Result<String> {
    let spawn = |missing| Error::Spawn { command, missing };
    let mut process = Command::new(program().ok_or_else(|| spawn(true))?);
    process.arg(command).args(args);
    let output =
        super::desktop_providers::capture(&mut process, limit, MAX_OUTPUT).map_err(|error| {
            match error.kind() {
                io::ErrorKind::TimedOut => Error::Timeout { command, limit },
                kind => spawn(matches!(
                    kind,
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                )),
            }
        })?;
    if !output.ok {
        return Err(Error::Exit {
            command,
            code: output.code.unwrap_or(-1),
            diagnostic: diagnose(&output.err),
        });
    }
    Ok(output.out)
}

pub(crate) fn status() -> Result<Status> {
    parse_status(&run("status", &["--json"], STATUS_TIMEOUT)?)
}

pub(crate) fn exit_node() -> Result<Option<ExitNode>> {
    parse_exit_node(&run("status", &["--json"], STATUS_TIMEOUT)?)
}

pub(crate) fn ssh_enabled() -> Result<bool> {
    parse_ssh_enabled(&run("debug", &["prefs"], STATUS_TIMEOUT)?)
}

/// Puts `http://{local_host}:{local_port}` at the root of `serve_port` over HTTPS.
pub(crate) fn ensure_serve(local_port: u16, serve_port: u16, local_host: &str) -> Result<()> {
    // Without the capability `tailscale serve` prints an enablement notice and exits 0, or blocks
    // on it, having configured nothing either way.
    if status().is_ok_and(|status| status.https_serve_enabled == Some(false)) {
        return Err(Error::HttpsDisabled);
    }
    let https = format!("--https={serve_port}");
    let target = format!("http://{local_host}:{local_port}");
    run("serve", &["--bg", &https, &target], SERVE_TIMEOUT).map(drop)
}

/// Turns `route` off, when it has a command that can.
pub(crate) fn disable(route: &Route) -> Result<()> {
    let Some(args) = route.off_args() else {
        return Ok(());
    };
    let args: Vec<_> = args.iter().skip(1).map(String::as_str).collect();
    run("serve", &args, SERVE_TIMEOUT).map(drop)
}

fn serve_status() -> Result<String> {
    run("serve", &["status", "--json"], STATUS_TIMEOUT)
}

pub(crate) fn routes_to(host: &str, port: u16) -> Result<Vec<Route>> {
    parse_routes_to(&serve_status()?, host, port).ok_or(Error::Parse)
}

/// Whether something accepts connections at `host:port`.
pub(crate) fn has_listener(host: &str, port: u16) -> bool {
    (host, port).to_socket_addrs().is_ok_and(|mut addresses| {
        addresses
            .any(|address| TcpStream::connect_timeout(&address, Duration::from_millis(250)).is_ok())
    })
}

/// Who holds the root of a Serve port. `Dead` is only loopback ports nothing listens on, as an
/// unclean exit leaves; `Other` is a live server or app, whose route must be left alone.
#[derive(PartialEq)]
pub(crate) enum Holder {
    Nobody,
    Ours,
    Other,
    Dead,
}

pub(crate) fn root_holder(serve_port: u16, host: &str, port: u16) -> Result<Holder> {
    let holders =
        parse_root_holders(&serve_status()?, serve_port, host, port).ok_or(Error::Parse)?;
    let live = |holder: &RootHolder| match holder {
        RootHolder::Other(Some((host, port))) => {
            u16::try_from(*port).is_ok_and(|port| has_listener(host, port))
        }
        _ => true,
    };
    Ok(if holders.is_empty() {
        Holder::Nobody
    } else if holders
        .iter()
        .any(|holder| matches!(holder, RootHolder::Ours))
    {
        Holder::Ours
    } else if holders.iter().any(live) {
        Holder::Other
    } else {
        Holder::Dead
    })
}

/// What answers the environment descriptor request at a base URL.
pub(crate) enum Probe {
    Unreachable,
    NotT3,
    Environment(String),
}

pub(crate) fn probe(base_url: &str, limit: Duration) -> Probe {
    let url = format!(
        "{}/.well-known/t3/environment",
        base_url.trim_end_matches('/')
    );
    let agent = ureq::AgentBuilder::new()
        .timeout(limit.min(PROBE_TIMEOUT))
        .build();
    let body = match agent.get(&url).call() {
        Ok(reply) => reply.into_string(),
        // Serve answers these while nothing listens behind it.
        Err(ureq::Error::Status(502..=504, _) | ureq::Error::Transport(_)) => {
            return Probe::Unreachable;
        }
        Err(_) => return Probe::NotT3,
    };
    let Ok(body) = body else {
        return Probe::Unreachable;
    };
    let descriptor: Value = serde_json::from_str(&body).unwrap_or_default();
    let named = |value: &Value| value.as_str().is_some_and(|text| !text.trim().is_empty());
    match descriptor["environmentId"].as_str() {
        Some(id)
            if named(&descriptor["label"])
                && named(&descriptor["serverVersion"])
                && descriptor["platform"].is_object()
                && descriptor["capabilities"].is_object() =>
        {
            Probe::Environment(id.to_owned())
        }
        _ => Probe::NotT3,
    }
}

/// This machine's MagicDNS name, asked again at most once a minute.
pub(crate) fn magic_dns_name() -> Option<String> {
    static NAME: Mutex<Option<(Instant, Option<String>)>> = Mutex::new(None);
    // Held across the command, so that concurrent requests share one.
    let mut cached = NAME.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((at, name)) = &*cached
        && at.elapsed() < Duration::from_secs(60)
    {
        return name.clone();
    }
    let name = status().ok().and_then(|status| status.magic_dns_name);
    *cached = Some((Instant::now(), name.clone()));
    name
}

#[cfg(test)]
mod tests;
