//! The one place HTTP clients are built, so they all connect the same way.

use std::io;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{LazyLock, mpsc};
use std::time::{Duration, Instant};

/// Finding an address counts towards ureq's connect timeout (10 s or more
/// everywhere in the CLI), so leave at least half of it for the connection.
const RACE_LIMIT: Duration = Duration::from_secs(5);
/// How long an address gets before the next one is tried alongside it.
const HEAD_START: Duration = Duration::from_millis(250);

/// Alternate between the families, IPv4 first.
fn order(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let (v4, v6): (Vec<_>, Vec<_>) = addrs.into_iter().partition(SocketAddr::is_ipv4);
    let (mut v4, mut v6) = (v4.into_iter(), v6.into_iter());
    let mut out = Vec::new();
    loop {
        let pair = [v4.next(), v6.next()];
        if pair == [None, None] {
            return out;
        }
        out.extend(pair.into_iter().flatten());
    }
}

/// Connect to each address in turn, starting the next one when the last has
/// not answered within `HEAD_START`, and return the first that connects.
fn race(addrs: &[SocketAddr]) -> Option<SocketAddr> {
    let deadline = Instant::now() + RACE_LIMIT;
    let (tx, rx) = mpsc::channel();
    let mut waiting = addrs.iter().copied();
    let mut running = 0;
    while let Some(addr) = waiting.next() {
        let tx = tx.clone();
        // Not joined: an attempt that loses ends by itself at its timeout.
        // `thread::spawn` would panic where no more threads can be started.
        let attempt = std::thread::Builder::new().spawn(move || {
            let connected = TcpStream::connect_timeout(&addr, RACE_LIMIT).is_ok();
            let _ = tx.send(connected.then_some(addr));
        });
        running += usize::from(attempt.is_ok());
        let until = if waiting.len() == 0 {
            deadline
        } else {
            deadline.min(Instant::now() + HEAD_START)
        };
        // When every attempt so far has failed, start the next one at once.
        while running > 0 {
            match rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
                Ok(Some(winner)) => return Some(winner),
                Ok(None) => running -= 1,
                Err(_) => break,
            }
        }
        if Instant::now() >= deadline {
            break;
        }
    }
    None
}

/// ureq tries addresses one at a time and gives each half of the connect time
/// that is left. Where IPv6 packets vanish, a host with three IPv6 addresses
/// listed first cost 15 + 7.5 + 3.75 s on every request. So find an address
/// that connects first (RFC 8305, "Happy Eyeballs"), and give ureq only that
/// one: it then gets all of the time that is left.
fn resolve(netloc: &str) -> io::Result<Vec<SocketAddr>> {
    let addrs: Vec<_> = netloc.to_socket_addrs()?.collect();
    let mixed = addrs.iter().any(SocketAddr::is_ipv4) && addrs.iter().any(SocketAddr::is_ipv6);
    if !mixed {
        return Ok(addrs);
    }
    let addrs = order(addrs);
    Ok(race(&addrs).map_or(addrs, |winner| vec![winner]))
}

/// Use instead of `ureq::builder()`.
#[must_use]
pub fn builder() -> ureq::AgentBuilder {
    ureq::builder().resolver(resolve)
}

/// Use instead of `ureq::request()`.
pub fn request(method: &str, url: &str) -> ureq::Request {
    static READS: LazyLock<ureq::Agent> = LazyLock::new(|| builder().build());
    // ureq repeats a read whose reused connection turned out to be closed, but
    // not a request with a body: those always get a new connection.
    static WRITES: LazyLock<ureq::Agent> =
        LazyLock::new(|| builder().max_idle_connections(0).build());
    let agent = if method == "GET" { &READS } else { &WRITES };
    agent.request(method, url)
}

/// Use instead of `ureq::get()`.
pub fn get(url: &str) -> ureq::Request {
    request("GET", url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    fn addrs(list: &[&str]) -> Vec<SocketAddr> {
        list.iter().map(|a| a.parse().unwrap()).collect()
    }

    #[test]
    fn ipv4_goes_first_and_families_alternate() {
        assert_eq!(
            order(addrs(&[
                "[2606:4700::1]:443",
                "[2606:4700::2]:443",
                "[2606:4700::3]:443",
                "172.67.71.53:443",
                "104.26.14.18:443",
            ])),
            addrs(&[
                "172.67.71.53:443",
                "[2606:4700::1]:443",
                "104.26.14.18:443",
                "[2606:4700::2]:443",
                "[2606:4700::3]:443",
            ])
        );
    }

    #[test]
    fn a_single_family_keeps_its_order() {
        for list in [
            addrs(&["[2606:4700::1]:443", "[2606:4700::2]:443"]),
            addrs(&["104.26.14.18:443", "172.67.71.53:443"]),
            vec![],
        ] {
            assert_eq!(order(list.clone()), list);
        }
    }

    /// 192.0.2.0/24 and 2001:db8::/32 are reserved for documentation, so a
    /// connection to them hangs or is refused, whichever family is dead.
    #[test]
    fn a_dead_address_in_either_family_costs_little() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let live = server.local_addr().unwrap();
        for dead in ["192.0.2.1:443", "[2001:db8::1]:443"] {
            let dead = dead.parse().unwrap();
            for list in [[dead, live], [live, dead]] {
                let started = Instant::now();
                assert_eq!(race(&list), Some(live));
                assert!(started.elapsed() < Duration::from_secs(2));
            }
        }
        assert_eq!(race(&[]), None);
    }

    #[test]
    fn many_dead_addresses_stop_at_the_limit() {
        let dead: Vec<SocketAddr> = (1..=40)
            .map(|i| SocketAddr::from(([192, 0, 2, i], 443)))
            .collect();
        let started = Instant::now();
        assert_eq!(race(&dead), None);
        assert!(started.elapsed() < RACE_LIMIT + Duration::from_secs(1));
    }

    /// Answers two requests and returns how many connections they used.
    fn connections(method: &'static str) -> usize {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", server.local_addr().unwrap());
        let client = std::thread::spawn(move || {
            for _ in 0..2 {
                let body = request(method, &url).call().unwrap().into_string();
                assert_eq!(body.unwrap(), "ok");
            }
        });
        let (mut opened, mut answered) = (0, 0);
        while answered < 2 {
            let (mut stream, _) = server.accept().unwrap();
            opened += 1;
            let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
            while answered < 2 {
                // A closed connection ends the lines before the blank one.
                if !lines.by_ref().map_while(Result::ok).any(|l| l.is_empty()) {
                    break;
                }
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                    .unwrap();
                answered += 1;
            }
        }
        client.join().unwrap();
        opened
    }

    #[test]
    fn reads_share_a_connection_and_writes_do_not() {
        assert_eq!(connections("GET"), 1);
        assert_eq!(connections("POST"), 2);
    }
}
