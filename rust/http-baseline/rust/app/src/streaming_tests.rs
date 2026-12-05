use super::{Original, proxy};
use axum::Router;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

async fn listen() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").await.unwrap()
}

async fn connect_proxy(
    backend: &TcpListener,
) -> (tokio::task::JoinHandle<()>, BufReader<TcpStream>) {
    let original = Original::for_port(backend.local_addr().unwrap().port(), None);
    let front = listen().await;
    let address = front.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(front, Router::new().fallback(proxy).with_state(original))
            .await
            .unwrap();
    });
    (
        task,
        BufReader::new(TcpStream::connect(address).await.unwrap()),
    )
}

async fn read_headers(socket: &mut BufReader<TcpStream>) -> String {
    let mut headers = String::new();
    while !headers.ends_with("\r\n\r\n") {
        assert_ne!(
            socket.read_line(&mut headers).await.unwrap(),
            0,
            "{headers}"
        );
    }
    headers
}

#[tokio::test]
async fn rejected_upgrade_sockets_are_not_reused_by_regular_requests() {
    let backend = listen().await;
    let (proxy, mut client) = connect_proxy(&backend).await;
    let server = async {
        let mut rejected = BufReader::new(backend.accept().await.unwrap().0);
        assert!(read_headers(&mut rejected).await.starts_with("GET /ws "));
        rejected
            .get_mut()
            .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
        // A fresh socket must arrive while the rejected connection is still finishing.
        let mut next = BufReader::new(backend.accept().await.unwrap().0);
        assert!(read_headers(&mut next).await.starts_with("POST /next "));
        next.get_mut()
            .write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
            .await
            .unwrap();
    };
    let requests = async {
        client.get_mut().write_all(b"GET /ws HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n").await.unwrap();
        assert!(read_headers(&mut client).await.starts_with("HTTP/1.1 401 "));
        client
            .get_mut()
            .write_all(b"POST /next HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
        assert!(read_headers(&mut client).await.starts_with("HTTP/1.1 204 "));
    };
    tokio::time::timeout(Duration::from_secs(4), async {
        tokio::join!(server, requests)
    })
    .await
    .unwrap();
    proxy.abort();
}

async fn read_chunk(socket: &mut BufReader<TcpStream>) -> Vec<u8> {
    let mut size = String::new();
    socket.read_line(&mut size).await.unwrap();
    let mut data = vec![0; usize::from_str_radix(size.trim(), 16).unwrap()];
    socket.read_exact(&mut data).await.unwrap();
    let mut end = [0; 2];
    socket.read_exact(&mut end).await.unwrap();
    assert_eq!(&end, b"\r\n");
    data
}

#[tokio::test]
async fn forwards_upload_bytes_before_the_client_finishes() {
    let backend = listen().await;
    let (proxy, mut downstream) = connect_proxy(&backend).await;
    let (first_chunk, received) = oneshot::channel();
    let upstream = async {
        let mut socket = BufReader::new(backend.accept().await.unwrap().0);
        let headers = read_headers(&mut socket).await.to_ascii_lowercase();
        assert!(headers.starts_with("post /upload "));
        assert!(headers.contains("\r\nx-end: kept\r\n"));
        assert!(!headers.contains("\r\nx-hop:"));
        let mut body = [0; 6];
        socket.read_exact(&mut body[..3]).await.unwrap();
        assert_eq!(&body[..3], b"abc");
        first_chunk.send(()).unwrap();
        socket.read_exact(&mut body[3..]).await.unwrap();
        assert_eq!(&body, b"abcdef");
        socket
            .write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
            .await
            .unwrap();
    };
    let client = async {
        downstream
            .write_all(b"POST /upload HTTP/1.1\r\nHost: test\r\nContent-Length: 6\r\nConnection: X-Hop\r\nX-Hop: local\r\nX-End: kept\r\n\r\nabc")
            .await
            .unwrap();
        received.await.unwrap();
        downstream.write_all(b"def").await.unwrap();
        assert!(
            read_headers(&mut downstream)
                .await
                .starts_with("HTTP/1.1 204 ")
        );
    };
    let result = tokio::time::timeout(Duration::from_secs(4), async {
        tokio::join!(upstream, client)
    })
    .await;
    proxy.abort();
    result.expect("the upstream must receive data while the upload is still open");
}

#[tokio::test]
async fn forwards_response_bytes_before_the_upstream_finishes() {
    let backend = listen().await;
    let (proxy, mut downstream) = connect_proxy(&backend).await;
    let (first_chunk, received) = oneshot::channel();
    let upstream = async {
        let mut socket = BufReader::new(backend.accept().await.unwrap().0);
        assert!(read_headers(&mut socket).await.starts_with("GET /stream "));
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: X-Hop\r\nX-Hop: local\r\nX-End: kept\r\n\r\n3\r\nabc\r\n")
            .await
            .unwrap();
        received.await.unwrap();
        socket.write_all(b"3\r\ndef\r\n0\r\n\r\n").await.unwrap();
    };
    let client = async {
        downstream
            .write_all(b"GET /stream HTTP/1.1\r\nHost: test\r\n\r\n")
            .await
            .unwrap();
        let headers = read_headers(&mut downstream).await.to_ascii_lowercase();
        assert!(headers.starts_with("http/1.1 200 "));
        assert!(headers.contains("\r\ntransfer-encoding: chunked\r\n"));
        assert!(headers.contains("\r\nx-end: kept\r\n"));
        assert!(!headers.contains("\r\nx-hop:"));
        assert_eq!(read_chunk(&mut downstream).await, b"abc");
        first_chunk.send(()).unwrap();
        assert_eq!(read_chunk(&mut downstream).await, b"def");
        assert!(read_chunk(&mut downstream).await.is_empty());
    };
    let result = tokio::time::timeout(Duration::from_secs(4), async {
        tokio::join!(upstream, client)
    })
    .await;
    proxy.abort();
    result.expect("the downstream must receive data while the upstream response is still open");
}
