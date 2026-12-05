use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use axum::serve::Listener;
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::{TcpListener, TcpStream};

pub struct NetworkListener {
    listener: TcpListener,
    private_only: bool,
}

pub async fn bind(
    host: Option<&str>,
    port: u16,
    private_only: bool,
) -> io::Result<NetworkListener> {
    let listener = match host {
        Some(host) => {
            let address = tokio::net::lookup_host((host, port))
                .await?
                .next()
                .ok_or_else(|| io::Error::other(format!("No address found for {host}")))?;
            bind_tcp(address)
        }
        None => match bind_tcp(SocketAddr::from((Ipv6Addr::UNSPECIFIED, port))) {
            Err(error) if ipv6_unavailable(&error) => {
                bind_tcp(SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)))
            }
            result => result,
        },
    }?;
    Ok(NetworkListener {
        listener,
        private_only,
    })
}

fn bind_tcp(address: SocketAddr) -> io::Result<TcpListener> {
    let socket = Socket::new(
        Domain::for_address(address),
        Type::STREAM,
        Some(Protocol::TCP),
    )?;
    #[cfg(unix)]
    socket.set_reuse_address(true)?;
    if address.is_ipv6() {
        socket.set_only_v6(false)?;
    }
    socket.set_nonblocking(true)?;
    socket.bind(&address.into())?;
    socket.listen(511)?;
    TcpListener::from_std(socket.into())
}

fn ipv6_unavailable(error: &io::Error) -> bool {
    // ENOPROTOOPT, EPROTONOSUPPORT, and EAFNOSUPPORT are not all mapped to Unsupported by std.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const UNSUPPORTED_IPV6_ERRORS: &[i32] = &[92, 93, 97];
    #[cfg(windows)]
    const UNSUPPORTED_IPV6_ERRORS: &[i32] = &[10042, 10043, 10047];
    #[cfg(target_vendor = "apple")]
    const UNSUPPORTED_IPV6_ERRORS: &[i32] = &[42, 43, 47];
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        windows,
        target_vendor = "apple"
    )))]
    const UNSUPPORTED_IPV6_ERRORS: &[i32] = &[];

    matches!(
        error.kind(),
        io::ErrorKind::Unsupported | io::ErrorKind::AddrNotAvailable
    ) || error
        .raw_os_error()
        .is_some_and(|code| UNSUPPORTED_IPV6_ERRORS.contains(&code))
}

impl Listener for NetworkListener {
    type Io = TcpStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let (stream, peer) = Listener::accept(&mut self.listener).await;
            if self.private_only
                && !accepts_private_connection(
                    stream.local_addr().ok().map(|addr| addr.ip()),
                    peer.ip(),
                )
            {
                continue;
            }
            return (stream, peer);
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.listener.local_addr()
    }
}

fn accepts_private_connection(local: Option<IpAddr>, peer: IpAddr) -> bool {
    local.is_some_and(is_private_ipv4) && is_private_ipv4(peer)
}

fn is_private_ipv4(ip: IpAddr) -> bool {
    let ip = match ip {
        IpAddr::V4(ip) => ip,
        IpAddr::V6(ip) => match ip.to_ipv4_mapped() {
            Some(ip) => ip,
            None => return false,
        },
    };
    matches!(
        ip.octets(),
        [0 | 10 | 127, ..]
            | [100, 64..=127, ..]
            | [172, 16..=31, ..]
            | [192, 168, ..]
            | [198, 18..=19, ..]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_only_requires_private_ipv4_on_both_ends() {
        for (local, peer, accepted) in [
            (Some("127.0.0.1"), "127.255.255.254", true),
            (Some("0.0.0.1"), "10.10.10.10", true),
            (Some("172.16.0.1"), "172.31.255.254", true),
            (Some("::ffff:192.168.1.20"), "::ffff:192.168.1.31", true),
            (Some("100.64.0.1"), "100.127.255.254", true),
            (Some("198.18.0.1"), "198.19.255.254", true),
            (Some("100.63.255.254"), "100.64.0.1", false),
            (Some("100.127.255.254"), "100.128.0.1", false),
            (Some("172.15.255.254"), "172.16.0.1", false),
            (Some("172.31.255.254"), "172.32.0.1", false),
            (Some("198.19.255.254"), "198.20.0.1", false),
            (Some("172.31.4.10"), "203.0.113.7", false),
            (Some("203.0.113.7"), "192.168.1.31", false),
            (Some("127.0.0.1"), "::ffff:169.254.10.1", false),
            (Some("127.0.0.1"), "::1", false),
            (Some("fd7a:115c:a1e0::1"), "127.0.0.1", false),
            (None, "192.168.1.31", false),
        ] {
            assert_eq!(
                accepts_private_connection(
                    local.map(|ip| ip.parse().unwrap()),
                    peer.parse().unwrap()
                ),
                accepted,
                "local: {local:?}, peer: {peer}"
            );
        }
    }

    #[test]
    fn omitted_host_falls_back_only_when_ipv6_is_unavailable() {
        assert!(ipv6_unavailable(&io::ErrorKind::Unsupported.into()));
        assert!(ipv6_unavailable(&io::ErrorKind::AddrNotAvailable.into()));
        assert!(!ipv6_unavailable(&io::ErrorKind::AddrInUse.into()));
        assert!(!ipv6_unavailable(&io::ErrorKind::PermissionDenied.into()));
    }
}
