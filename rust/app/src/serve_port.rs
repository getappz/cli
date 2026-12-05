use std::collections::HashSet;
use std::ffi::OsString;
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::process::ExitCode;
use std::time::Duration;

fn available(address: SocketAddr) -> Option<bool> {
    if TcpStream::connect_timeout(&address, Duration::from_millis(250)).is_ok() {
        return Some(false);
    }
    match TcpListener::bind(address) {
        Ok(_) => Some(true),
        Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => Some(false),
        // The platform probe handles missing IPv6 support and other socket errors.
        Err(_) => None,
    }
}

fn loopback_free(port: u16) -> Option<bool> {
    for ip in [
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
    ] {
        if !available(SocketAddr::new(ip, port))? {
            return Some(false);
        }
    }
    Some(true)
}

fn find_available(preferred: u16, host: Option<&str>) -> Option<u16> {
    let ip = match host {
        None => IpAddr::V4(Ipv4Addr::LOCALHOST),
        // Node selects the platform wildcard for an empty bind host.
        Some("") => return None,
        Some(host) => {
            let mut addresses = (host, preferred).to_socket_addrs().ok()?;
            let first = addresses.next()?.ip();
            // Node's DNS ordering and connection-family fallback are runtime configurable.
            if addresses.any(|address| address.ip() != first) {
                return None;
            }
            first
        }
    };
    let wildcard = matches!(host, Some("0.0.0.0" | "::"));
    let check_loopback = host.is_none()
        || wildcard
        || host == Some("localhost")
        || host
            .and_then(|s| s.parse::<IpAddr>().ok())
            .is_some_and(|ip| ip.is_loopback());
    if preferred != 0 && (!check_loopback || loopback_free(preferred)?) {
        let address = SocketAddr::new(ip, preferred);
        // Connecting to a wildcard address is OS-specific. Node only tests its bind.
        let free = if host.is_none() {
            true
        } else if wildcard {
            TcpListener::bind(address).is_ok()
        } else {
            available(address)?
        };
        if free {
            return Some(preferred);
        }
    }
    for _ in 0..8 {
        let port = TcpListener::bind((ip, 0)).ok()?.local_addr().ok()?.port();
        if !wildcard || loopback_free(port)? {
            return Some(port);
        }
    }
    None
}

fn automatic(preferred: u16, host: Option<&str>) -> Option<String> {
    let mut input = String::new();
    std::io::stdin()
        .take(400_000)
        .read_to_string(&mut input)
        .ok()?;
    let windows: HashSet<u16> = input
        .split_whitespace()
        .map(str::parse)
        .collect::<Result<_, _>>()
        .ok()?;
    for attempt in 0..8 {
        let candidate = if attempt == 0 && !windows.contains(&preferred) {
            preferred
        } else {
            0
        };
        let port = find_available(candidate, host)?;
        if !windows.contains(&port) {
            return Some(port.to_string());
        }
    }
    Some("windows-busy".to_owned())
}

pub fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    if args.first()?.to_str()? != "__serve-port" {
        return None;
    }
    let [_, cli, env, bootstrap, mode, preferred, tail @ ..] = args else {
        return Some(ExitCode::FAILURE);
    };
    let host = match tail {
        [] => None,
        [host] => host.to_str(),
        _ => return Some(ExitCode::FAILURE),
    };
    let parse = |arg: &OsString| arg.to_str()?.parse::<u16>().ok().filter(|p| *p > 0);
    let Some(default) = parse(preferred) else {
        return Some(ExitCode::FAILURE);
    };
    let mut selected = None;
    for arg in [cli, env, bootstrap] {
        if !arg.is_empty() {
            let Some(port) = parse(arg) else {
                return Some(ExitCode::FAILURE);
            };
            selected = selected.or(Some(port));
        }
    }
    let port = match mode.to_str() {
        Some("desktop") => Some(selected.unwrap_or(default).to_string()),
        Some("web") => selected
            .map(|port| port.to_string())
            .or_else(|| automatic(default, host)),
        _ => return Some(ExitCode::FAILURE),
    };
    print!("{}", port.as_deref().unwrap_or("auto"));
    Some(ExitCode::SUCCESS)
}
