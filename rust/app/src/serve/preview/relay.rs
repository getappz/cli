use super::{Result, engine};
use serde_json::{Value, json};
use std::{env, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
    sync::Mutex,
};
use uuid::Uuid;

pub(super) const PORT_ENV: &str = "T3_STANDALONE_PREVIEW_RELAY";
pub(super) const SECRET_ENV: &str = "T3_STANDALONE_PREVIEW_SECRET";
pub(super) const GATES_ENV: &str = "T3_STANDALONE_PREVIEW_GATES";

pub(super) struct Relay {
    socket: Mutex<Option<BufReader<TcpStream>>>,
    port: u16,
    secret: String,
    gate_port: u16,
}

impl Relay {
    async fn connect(port: u16, secret: &str) -> Result<BufReader<TcpStream>> {
        let mut socket = TcpStream::connect(("127.0.0.1", port)).await?;
        socket.write_all(format!("{secret}\n").as_bytes()).await?;
        Ok(BufReader::new(socket))
    }

    pub(super) async fn configured() -> Result<Option<Self>> {
        let Some(port) = env::var_os(PORT_ENV) else {
            return Ok(None);
        };
        let port: u16 = port
            .to_str()
            .ok_or("Invalid Preview relay port.")?
            .parse()?;
        let gate_port: u16 = env::var(GATES_ENV)?.parse()?;
        let secret = env::var(SECRET_ENV)?;
        if secret.is_empty() || secret.len() > 128 || secret.chars().any(char::is_whitespace) {
            return Err("Invalid Preview relay secret.".into());
        }
        let socket = Self::connect(port, &secret).await?;
        Ok(Some(Self {
            socket: Mutex::new(Some(socket)),
            port,
            secret,
            gate_port,
        }))
    }

    pub(super) async fn command(&self, request: Value) -> Result<()> {
        if !self.request(request).await? {
            return Err("The WebView2 Preview tab is unavailable.".into());
        }
        Ok(())
    }

    pub(super) async fn exists(&self, id: &str) -> Result<bool> {
        self.request(json!({"type":"exists","tabId":id})).await
    }

    async fn request(&self, request: Value) -> Result<bool> {
        let mut connection = self.socket.lock().await;
        let mut stream = match connection.take() {
            Some(stream) => stream,
            None => Self::connect(self.port, &self.secret).await?,
        };
        let accepted = tokio::time::timeout(Duration::from_secs(4), async {
            stream.write_all(format!("{request}\n").as_bytes()).await?;
            let mut line = String::new();
            (&mut stream).take(8).read_line(&mut line).await?;
            match line.as_str() {
                "true\n" => Ok(true),
                "false\n" => Ok(false),
                _ => Err(std::io::Error::other(
                    "Invalid WebView2 Preview relay reply.",
                )),
            }
        })
        .await??;
        *connection = Some(stream);
        Ok(accepted)
    }

    pub(super) async fn attach(&self, id: &str) -> Result<engine::Cdp> {
        let gate = Uuid::new_v4().simple().to_string();
        let mut cdp =
            engine::connect_webview(format!("ws://127.0.0.1:{}/{gate}", self.gate_port)).await?;
        self.command(json!({"type":"gate","tabId":id,"gate":gate}))
            .await?;
        if !cdp.await_webview_gate().await {
            return Err("The WebView2 Preview gate did not open.".into());
        }
        Ok(cdp)
    }
}
