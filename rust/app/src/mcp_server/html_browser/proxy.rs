//! The SOCKS5 proxy every page request goes through, as `apps/server/src/htmlRender/publicProxy.ts`.
//! It connects only to public addresses, so a rendered page cannot reach this machine or its
//! network.

use std::{
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    runtime::Handle,
    task::{JoinHandle, JoinSet},
};

const MAX_FAKE_IP_HOSTS: usize = 3;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// SOCKS5 (RFC 1928) replies.
const OK: u8 = 0;
const REFUSED: u8 = 2;
const UNREACHABLE: u8 = 4;
const UNSUPPORTED: u8 = 7;

/// Hosts refused only because DNS answered with Clash or Mihomo fake-IP addresses.
type FakeHosts = Arc<Mutex<Vec<(String, IpAddr)>>>;

pub(super) struct Proxy {
    pub(super) port: u16,
    pub(super) fake_hosts: FakeHosts,
    /// Owns every connection, so aborting it closes them all.
    accepting: JoinHandle<()>,
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.accepting.abort();
    }
}

pub(super) fn start(runtime: &Handle) -> io::Result<Proxy> {
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let fake_hosts = FakeHosts::default();
    let listener = {
        let _runtime = runtime.enter();
        TcpListener::from_std(listener)?
    };
    let hosts = fake_hosts.clone();
    let accepting = runtime.spawn(async move {
        let mut connections = JoinSet::new();
        while let Ok((client, _)) = listener.accept().await {
            while connections.try_join_next().is_some() {}
            let hosts = hosts.clone();
            connections.spawn(async move {
                let _ = serve(client, hosts).await;
            });
        }
    });
    Ok(Proxy {
        port,
        fake_hosts,
        accepting,
    })
}

async fn serve(mut client: TcpStream, fake_hosts: FakeHosts) -> io::Result<()> {
    let mut greeting = [0; 2];
    client.read_exact(&mut greeting).await?;
    let mut methods = vec![0; usize::from(greeting[1])];
    client.read_exact(&mut methods).await?;
    if greeting[0] != 5 || !methods.contains(&0) {
        return client.write_all(&[5, 0xff]).await;
    }
    client.write_all(&[5, 0]).await?;
    let mut head = [0; 4];
    client.read_exact(&mut head).await?;
    let host = match head[3] {
        1 => {
            let mut bytes = [0; 4];
            client.read_exact(&mut bytes).await?;
            IpAddr::from(bytes).to_string()
        }
        3 => {
            let mut bytes = vec![0; usize::from(client.read_u8().await?)];
            client.read_exact(&mut bytes).await?;
            String::from_utf8_lossy(&bytes).into_owned()
        }
        4 => {
            let mut bytes = [0; 16];
            client.read_exact(&mut bytes).await?;
            IpAddr::from(bytes).to_string()
        }
        _ => return reply(&mut client, UNSUPPORTED).await,
    };
    let port = client.read_u16().await?;
    if head[0] != 5 || head[1] != 1 || head[2] != 0 || port == 0 {
        return reply(&mut client, UNSUPPORTED).await;
    }
    // Connect only to the addresses checked here, to prevent DNS rebinding.
    let Some(addresses) = public_addresses(&host, port, &fake_hosts).await else {
        return reply(&mut client, REFUSED).await;
    };
    // Try each, so a broken IPv6 route does not block IPv4 access.
    for address in addresses {
        if let Ok(Ok(mut upstream)) =
            tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(address)).await
        {
            reply(&mut client, OK).await?;
            tokio::io::copy_bidirectional(&mut client, &mut upstream).await?;
            return Ok(());
        }
    }
    reply(&mut client, UNREACHABLE).await
}

async fn reply(client: &mut TcpStream, code: u8) -> io::Result<()> {
    client.write_all(&[5, code, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
    if code != OK {
        client.shutdown().await?;
    }
    Ok(())
}

/// The host's addresses, only when all of them are public.
async fn public_addresses(
    host: &str,
    port: u16,
    fake_hosts: &FakeHosts,
) -> Option<Vec<SocketAddr>> {
    let literal = host.parse::<IpAddr>().ok();
    let addresses: Vec<SocketAddr> = match literal {
        Some(address) => vec![SocketAddr::new(address, port)],
        None => tokio::net::lookup_host((host, port)).await.ok()?.collect(),
    };
    check(host, literal.is_some(), addresses, fake_hosts)
}

fn check(
    host: &str,
    literal: bool,
    addresses: Vec<SocketAddr>,
    fake_hosts: &FakeHosts,
) -> Option<Vec<SocketAddr>> {
    let first = addresses.first()?.ip();
    if !addresses.iter().any(|address| is_local(address.ip())) {
        return Some(addresses);
    }
    let fake = !literal
        && addresses
            .iter()
            .all(|address| matches!(address.ip(), IpAddr::V4(ip) if is_fake_ip(ip)));
    let mut hosts = fake_hosts.lock().unwrap();
    if fake && hosts.len() < MAX_FAKE_IP_HOSTS && !hosts.iter().any(|(name, _)| name == host) {
        hosts.push((host.to_owned(), first));
    }
    None
}

/// 198.18.0.0/15, where Clash and Mihomo fake-IP DNS answers from.
fn is_fake_ip(ip: Ipv4Addr) -> bool {
    matches!(ip.octets(), [198, 18 | 19, ..])
}

fn is_local(ip: IpAddr) -> bool {
    // An IPv4-mapped address reaches the IPv4 one.
    match ip.to_canonical() {
        ip if is_own(ip) => true,
        IpAddr::V4(ip) => {
            let [a, b, ..] = ip.octets();
            matches!(a, 0 | 10 | 127 | 224..)
                || (a == 100 && (64..128).contains(&b))
                || (a == 169 && b == 254)
                || (a == 172 && (16..32).contains(&b))
                || (a == 192 && b == 168)
                || is_fake_ip(ip)
        }
        IpAddr::V6(ip) => {
            let segments = ip.segments();
            // ::/96, 64:ff9b:1::/48, 2001::/32, fc00::/7, fe80::/10 and ff00::/8 carry or name
            // addresses translators may route without checking.
            if segments[..6] == [0; 6]
                || segments[..3] == [0x64, 0xff9b, 1]
                || segments[..2] == [0x2001, 0]
                || segments[0] & 0xfe00 == 0xfc00
                || segments[0] & 0xffc0 == 0xfe80
                || segments[0] & 0xff00 == 0xff00
            {
                return true;
            }
            // NAT64 and 6to4 carry an IPv4 address; public targets stay reachable through them.
            let embedded = if segments[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                6
            } else if segments[0] == 0x2002 {
                1
            } else {
                return false;
            };
            let [a, b] = segments[embedded].to_be_bytes();
            let [c, d] = segments[embedded + 1].to_be_bytes();
            is_local(IpAddr::from([a, b, c, d]))
        }
    }
}

/// Whether this machine holds the address, even a public one: only such an address can be bound.
/// Where `ip_nonlocal_bind` is set, every address binds and so every request is refused.
fn is_own(ip: IpAddr) -> bool {
    UdpSocket::bind((ip, 0)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn request(port: u16, version: u8, target: &[u8]) -> u8 {
        let mut socket = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        socket.write_all(&[5, 1, 0]).await.unwrap();
        let mut chosen = [0; 2];
        socket.read_exact(&mut chosen).await.unwrap();
        socket.write_all(&[version, 1, 0]).await.unwrap();
        socket.write_all(target).await.unwrap();
        let mut answer = [0; 10];
        socket.read_exact(&mut answer).await.unwrap();
        answer[1]
    }

    fn target(address: &str, port: u16) -> Vec<u8> {
        let mut bytes = match address.parse::<IpAddr>() {
            Ok(IpAddr::V4(ip)) => [vec![1], ip.octets().to_vec()].concat(),
            Ok(IpAddr::V6(ip)) => [vec![4], ip.octets().to_vec()].concat(),
            Err(_) => [vec![3, address.len() as u8], address.as_bytes().to_vec()].concat(),
        };
        bytes.extend(port.to_be_bytes());
        bytes
    }

    #[tokio::test]
    async fn refuses_local_targets_by_address_or_by_name() {
        let proxy = start(&Handle::current()).unwrap();
        for address in [
            "127.0.0.1",
            "10.1.2.3",
            "169.254.169.254",
            "172.31.0.1",
            "192.168.1.1",
            "100.64.0.1",
            "198.18.0.1",
            "224.0.0.1",
            "localhost",
            "::1",
            "::ffff:127.0.0.1",
            "64:ff9b::7f00:1",
            "64:ff9b::a00:1",
            "2002:7f00:1::1",
            "2001::1",
            "::7f00:1",
            "fd00::1",
            "fe80::1",
        ] {
            let answer = request(proxy.port, 5, &target(address, 80)).await;
            assert_eq!(answer, REFUSED, "{address}");
        }
        assert_eq!(
            request(proxy.port, 5, &target("1.1.1.1", 0)).await,
            UNSUPPORTED
        );
        assert_eq!(
            request(proxy.port, 4, &target("1.1.1.1", 80)).await,
            UNSUPPORTED
        );
    }

    #[test]
    fn public_addresses_pass_and_fake_ip_names_are_recorded() {
        let hosts = FakeHosts::default();
        let at = |list: &[&str]| -> Vec<SocketAddr> {
            list.iter()
                .map(|ip| SocketAddr::new(ip.parse().unwrap(), 443))
                .collect()
        };
        for public in ["93.184.215.14", "2606:4700::1111", "64:ff9b::5db8:d70e"] {
            assert!(
                check("a.test", false, at(&[public]), &hosts).is_some(),
                "{public}"
            );
        }
        assert!(check("cdn.test", false, at(&["198.18.2.40"]), &hosts).is_none());
        let mixed = at(&["93.184.215.14", "198.18.2.41"]);
        assert!(check("mixed.test", false, mixed, &hosts).is_none());
        assert_eq!(
            *hosts.lock().unwrap(),
            [("cdn.test".to_owned(), "198.18.2.40".parse().unwrap())]
        );
    }

    #[test]
    fn an_address_of_this_machine_is_local_even_if_public() {
        // The address the default route would use; binding it works only because it is ours.
        let socket = UdpSocket::bind("0.0.0.0:0").unwrap();
        if socket.connect("192.0.2.1:9").is_ok() {
            assert!(is_own(socket.local_addr().unwrap().ip()));
        }
        assert!(!is_own("93.184.215.14".parse().unwrap()));
    }
}
