use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue, Method, header};
use base64::{Engine, engine::general_purpose::STANDARD};
use sha1::{Digest, Sha1};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;

pub struct Handshake {
    public_accept: HeaderValue,
    private_accept: HeaderValue,
}

struct FrameHeader {
    bytes: [u8; 14],
    header_len: usize,
    payload_len: u64,
}

impl FrameHeader {
    async fn read(input: &mut (impl AsyncRead + Unpin), first: u8) -> io::Result<Self> {
        let mut bytes = [0; 14];
        bytes[0] = first;
        bytes[1] = input.read_u8().await?;
        let length = bytes[1] & 127;
        let extended = match length {
            126 => 2,
            127 => 8,
            _ => 0,
        };
        let mask = if bytes[1] & 128 != 0 { 4 } else { 0 };
        let header_len = 2 + extended + mask;
        input.read_exact(&mut bytes[2..header_len]).await?;
        let payload_len = match length {
            126 => u16::from_be_bytes([bytes[2], bytes[3]]) as u64,
            127 => u64::from_be_bytes(bytes[2..10].try_into().unwrap()),
            short => short as u64,
        };
        Ok(Self {
            bytes,
            header_len,
            payload_len,
        })
    }

    async fn forward(
        &self,
        input: &mut (impl AsyncRead + Unpin),
        output: &mut (impl AsyncWrite + Unpin),
        buffer: &mut [u8],
    ) -> io::Result<()> {
        output.write_all(&self.bytes[..self.header_len]).await?;
        let mut remaining = self.payload_len;
        while remaining > 0 {
            let size = remaining.min(buffer.len() as u64) as usize;
            let count = input.read(&mut buffer[..size]).await?;
            if count == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            output.write_all(&buffer[..count]).await?;
            remaining -= count as u64;
        }
        Ok(())
    }
}

// The RPC service owns data frames, subscriptions, cancellation and session invalidation. Never
// buffer an application message: copy payloads through a bounded buffer, including fragments.
pub async fn relay(
    upstream: impl AsyncRead + AsyncWrite + Unpin,
    client: impl AsyncRead + AsyncWrite + Unpin,
) -> io::Result<()> {
    let (mut from_server, mut to_server) = tokio::io::split(upstream);
    let (mut from_client, mut to_client) = tokio::io::split(client);
    let (pongs, mut pending_pongs) = mpsc::channel::<Vec<u8>>(1);
    let closing = AtomicBool::new(false);
    let incoming = async {
        let mut first = [0];
        let mut buffer = [0; 8192];
        while from_client.read(&mut first).await? != 0 {
            let header = FrameHeader::read(&mut from_client, first[0]).await?;
            if first[0] & 15 == 8 {
                closing.store(true, Ordering::Relaxed);
            }
            if !closing.load(Ordering::Relaxed)
                && first[0] == 0x89
                && header.bytes[1] & 128 != 0
                && header.header_len == 6
            {
                let mut pong = vec![0; header.payload_len as usize + 2];
                pong[0] = 0x8a;
                pong[1] = header.payload_len as u8;
                from_client.read_exact(&mut pong[2..]).await?;
                for (i, byte) in pong[2..].iter_mut().enumerate() {
                    *byte ^= header.bytes[2 + i % 4];
                }
                if pongs.send(pong).await.is_err() {
                    break;
                }
            } else {
                header
                    .forward(&mut from_client, &mut to_server, &mut buffer)
                    .await?;
            }
        }
        drop(pongs);
        to_server.shutdown().await
    };
    let outgoing = async {
        let mut first = [0];
        let mut buffer = [0; 8192];
        let mut pongs_open = true;
        loop {
            // A pong is written only between frames; busy RPC streams must not starve control frames.
            tokio::select! {
                count = from_server.read(&mut first) => {
                    if count? == 0 { break; }
                    let header = FrameHeader::read(&mut from_server, first[0]).await?;
                    if first[0] & 15 == 8 { closing.store(true, Ordering::Relaxed); }
                    header.forward(&mut from_server, &mut to_client, &mut buffer).await?;
                }
                pong = pending_pongs.recv(), if pongs_open => match pong {
                    Some(bytes) if !closing.load(Ordering::Relaxed) => to_client.write_all(&bytes).await?,
                    Some(_) => {},
                    None => pongs_open = false,
                }
            }
        }
        drop(pending_pongs);
        to_client.shutdown().await
    };
    // When the authority closes its session, release the client even if its read half stays idle.
    tokio::pin!(outgoing);
    tokio::select! {
        result = &mut outgoing => result,
        result = incoming => { result?; outgoing.await }
    }
}

pub fn supports_frames(headers: &HeaderMap) -> bool {
    let mut extensions = headers.get_all(header::SEC_WEBSOCKET_EXTENSIONS).iter();
    let Some(value) = extensions.next() else {
        return true;
    };
    extensions.next().is_none()
        && value.to_str().is_ok_and(|value| {
            !value.contains(',')
                && value
                    .split(';')
                    .next()
                    .is_some_and(|name| name.trim().eq_ignore_ascii_case("permessage-deflate"))
        })
}

fn accept(key: &[u8]) -> Option<HeaderValue> {
    let mut hash = Sha1::new();
    hash.update(key);
    hash.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    HeaderValue::from_str(&STANDARD.encode(hash.finalize())).ok()
}

impl Handshake {
    pub fn prepare(req: &mut Request) -> Option<Self> {
        if req.method() != Method::GET
            || req.uri().path() != "/ws"
            || std::env::var("RUST_ANYTHING_UNIT_WEBSOCKET_HANDSHAKE").as_deref() == Ok("original")
        {
            return None;
        }
        let headers = req.headers_mut();
        if headers.get_all(header::SEC_WEBSOCKET_KEY).iter().count() != 1
            || headers.get(header::SEC_WEBSOCKET_VERSION)? != "13"
        {
            return None;
        }
        let public_key = headers.get(header::SEC_WEBSOCKET_KEY)?.as_bytes();
        if public_key.len() != 24 || STANDARD.decode(public_key).ok()?.len() != 16 {
            return None;
        }
        let public_accept = accept(public_key)?;
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).ok()?;
        let private_key = STANDARD.encode(nonce);
        let private_accept = accept(private_key.as_bytes())?;
        headers.insert(
            header::SEC_WEBSOCKET_KEY,
            HeaderValue::from_str(&private_key).ok()?,
        );
        Some(Self {
            public_accept,
            private_accept,
        })
    }

    // The authenticated RPC service owns upgrade authorization and negotiated extensions.
    pub fn finish(self, headers: &mut HeaderMap) -> bool {
        if headers.get_all(header::SEC_WEBSOCKET_ACCEPT).iter().count() != 1
            || headers.get(header::SEC_WEBSOCKET_ACCEPT) != Some(&self.private_accept)
        {
            return false;
        }
        headers.insert(header::SEC_WEBSOCKET_ACCEPT, self.public_accept);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use tokio::io::duplex;
    use tokio::time::{Duration, timeout};

    fn upgrade(key: &str) -> Request {
        Request::builder()
            .uri("/ws?orchestrationProtocol=2")
            .header(header::SEC_WEBSOCKET_KEY, key)
            .header(header::SEC_WEBSOCKET_VERSION, "13")
            .body(Body::empty())
            .unwrap()
    }

    #[test]
    fn validates_the_private_accept_before_issuing_the_public_accept() {
        let public = "dGhlIHNhbXBsZSBub25jZQ==";
        let mut req = upgrade(public);
        let handshake = Handshake::prepare(&mut req).unwrap();
        let private = req.headers().get(header::SEC_WEBSOCKET_KEY).unwrap();
        assert_ne!(private, public);
        let mut headers = HeaderMap::new();
        headers.insert(
            header::SEC_WEBSOCKET_ACCEPT,
            accept(private.as_bytes()).unwrap(),
        );
        assert!(handshake.finish(&mut headers));
        assert_eq!(
            headers[header::SEC_WEBSOCKET_ACCEPT],
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
        let handshake = Handshake::prepare(&mut upgrade(public)).unwrap();
        assert!(!handshake.finish(&mut headers));
        assert!(Handshake::prepare(&mut upgrade("invalid")).is_none());
        req.headers_mut()
            .append(header::SEC_WEBSOCKET_KEY, HeaderValue::from_static(public));
        assert!(Handshake::prepare(&mut req).is_none());
    }

    #[tokio::test]
    async fn pongs_between_fragments_and_preserves_data_and_client_close() {
        timeout(Duration::from_secs(3), async {
            let (mut client, public) = duplex(32);
            let (private, mut service) = duplex(32);
            let task = tokio::spawn(relay(private, public));
            let fragment = [0x01, 0x81, 1, 2, 3, 4, b'A' ^ 1];
            client.write_all(&fragment).await.unwrap();
            let mut frame = [0; 7];
            service.read_exact(&mut frame).await.unwrap();
            assert_eq!(frame, fragment);
            client
                .write_all(&[0x89, 0x83, 1, 2, 3, 4, 96, 96, 96])
                .await
                .unwrap();
            let mut pong = [0; 5];
            client.read_exact(&mut pong).await.unwrap();
            assert_eq!(pong, [0x8a, 3, b'a', b'b', b'c']);
            let last = [0x80, 0x81, 3, 2, 1, 0, b'B' ^ 3];
            client.write_all(&last).await.unwrap();
            service.read_exact(&mut frame).await.unwrap();
            assert_eq!(frame, last);
            let close = [0x88, 0x80, 4, 2, 5, 2];
            client.write_all(&close).await.unwrap();
            let mut observed = [0; 6];
            service.read_exact(&mut observed).await.unwrap();
            assert_eq!(observed, close);
            service.write_all(&[0x88, 0]).await.unwrap();
            let mut observed = [0; 2];
            client.read_exact(&mut observed).await.unwrap();
            assert_eq!(observed, [0x88, 0]);
            drop(client);
            drop(service);
            task.await.unwrap().unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn streams_large_payloads_before_receiving_an_entire_frame() {
        timeout(Duration::from_secs(3), async {
            let (mut client, public) = duplex(128);
            let (private, mut service) = duplex(128);
            let task = tokio::spawn(relay(private, public));
            let mut header = vec![0x82, 127];
            header.extend_from_slice(&65536u64.to_be_bytes());
            service.write_all(&header).await.unwrap();
            let mut observed = [0; 10];
            client.read_exact(&mut observed).await.unwrap();
            assert_eq!(observed.as_slice(), header);
            let mut sample = [0; 64];
            for offset in 0..1024 {
                let bytes = [offset as u8; 64];
                service.write_all(&bytes).await.unwrap();
                client.read_exact(&mut sample).await.unwrap();
                assert_eq!(sample, bytes);
            }
            drop(client);
            drop(service);
            task.await.unwrap().unwrap();
        })
        .await
        .unwrap();
    }
}
