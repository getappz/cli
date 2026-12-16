use std::time::Duration;

const MAX_BODY: usize = 16 * 1024 * 1024;

// Only read operations belong here: dropping a mutation's future cannot undo its side effects.
pub(in crate::serve) fn request(
    url: &str,
    token: &str,
    body: Option<String>,
    cancelled: &dyn Fn() -> bool,
) -> Result<(u16, String), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let result = runtime.block_on(async {
        let client = reqwest::Client::builder()
            .tls_backend_preconfigured(
                rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
                    rustls::crypto::ring::default_provider(),
                ))
                .with_safe_default_protocol_versions()
                .map_err(|e| e.to_string())?
                .with_root_certificates(rustls::RootCertStore::from_iter(
                    webpki_roots::TLS_SERVER_ROOTS.iter().cloned(),
                ))
                .with_no_client_auth(),
            )
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(40))
            .redirect(reqwest::redirect::Policy::limited(5))
            .build()
            .map_err(|e| e.to_string())?;
        let read = async {
            let request = match body {
                Some(body) => client
                    .post(url)
                    .header("Content-Type", "application/json")
                    .body(body),
                None => client.get(url),
            };
            let mut response = request
                .bearer_auth(token)
                .header("User-Agent", "t3-code")
                .header("Accept", "application/vnd.github+json")
                .send()
                .await
                .map_err(|e| e.to_string())?;
            let status = response.status().as_u16();
            if response
                .content_length()
                .is_some_and(|size| size > MAX_BODY as u64)
            {
                return Err("GitHub response exceeded 16 MiB".into());
            }
            let mut bytes = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
                if chunk.len() > MAX_BODY - bytes.len() {
                    return Err("GitHub response exceeded 16 MiB".into());
                }
                bytes.extend_from_slice(&chunk);
            }
            String::from_utf8(bytes)
                .map(|text| (status, text))
                .map_err(|e| e.to_string())
        };
        tokio::pin!(read);
        loop {
            if cancelled() {
                return Err("git command canceled".into());
            }
            tokio::select! {
                result = &mut read => return result,
                _ = tokio::time::sleep(Duration::from_millis(10)) => {}
            }
        }
    });
    // shortcut: OS DNS work can outlive cancellation; use async DNS if resolver teardown must be awaited.
    runtime.shutdown_timeout(Duration::from_millis(100));
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn oversized_body_is_rejected_before_collection() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                socket.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                MAX_BODY + 1
            )
            .unwrap();
        });
        let result = request(&url, "fixture", None, &|| false);
        server.join().unwrap();
        assert_eq!(result.unwrap_err(), "GitHub response exceeded 16 MiB");
    }
}
