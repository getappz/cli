use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;
use std::time::Duration;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};

pub(crate) const ENV: &str = "T3_STANDALONE_TRIAL";
const MAX_FRAME: u64 = 4096;

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Context {
    pub(crate) port: u16,
    pub(crate) token: String,
    pub(crate) update_id: String,
}

pub(crate) struct Control {
    context: Context,
    stream: BufReader<TcpStream>,
    signed_payload: bool,
}

impl Control {
    pub(crate) fn new(stream: TcpStream, context: Context) -> Self {
        Self::with_payload_proof(stream, context, false)
    }

    pub(crate) fn with_payload_proof(
        stream: TcpStream,
        context: Context,
        signed_payload: bool,
    ) -> Self {
        Self {
            context,
            stream: BufReader::new(stream),
            signed_payload,
        }
    }

    pub(crate) async fn accept(
        listener: &TcpListener,
        context: &Context,
        kind: &'static str,
        signed_payload: bool,
    ) -> Result<(Self, Value), String> {
        let mut peers = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                biased;
                result = peers.join_next(), if !peers.is_empty() => {
                    if let Some(Ok(Some(request))) = result {
                        return Ok(request);
                    }
                }
                connection = listener.accept(), if peers.len() < 16 => {
                    let (stream, _) = connection.map_err(|error| error.to_string())?;
                    let mut control = Self::with_payload_proof(stream, context.clone(), signed_payload);
                    peers.spawn(async move {
                        let message = tokio::time::timeout(Duration::from_secs(2), control.expect(kind))
                            .await.ok()?.ok()?;
                        Some((control, message))
                    });
                }
            }
        }
    }

    pub(crate) fn update_id(&self) -> &str {
        &self.context.update_id
    }

    fn proof(&self, kind: &str, value: &Value) -> Hmac<Sha256> {
        let mut mac = Hmac::<Sha256>::new_from_slice(self.context.token.as_bytes())
            .expect("HMAC accepts any key length");
        mac.update(kind.as_bytes());
        mac.update(b"\0");
        mac.update(self.update_id().as_bytes());
        if self.signed_payload {
            mac.update(b"\0");
            mac.update(value.to_string().as_bytes());
        }
        mac
    }

    fn frame_limit(&self) -> u64 {
        if self.signed_payload {
            64 * 1024
        } else {
            MAX_FRAME
        }
    }

    pub(crate) async fn send(&mut self, kind: &str, mut value: Value) -> Result<(), String> {
        value["type"] = kind.into();
        value["updateId"] = self.update_id().into();
        value["proof"] = json!(self.proof(kind, &value).finalize().into_bytes().as_slice());
        let mut frame = serde_json::to_vec(&value).map_err(|error| error.to_string())?;
        frame.push(b'\n');
        if frame.len() as u64 > self.frame_limit() {
            return Err("The launcher control frame is too large".into());
        }
        self.stream
            .get_mut()
            .write_all(&frame)
            .await
            .map_err(|error| error.to_string())
    }

    pub(crate) async fn expect(&mut self, kind: &str) -> Result<Value, String> {
        let mut line = String::new();
        let limit = self.frame_limit();
        let bytes = (&mut self.stream)
            .take(limit + 1)
            .read_line(&mut line)
            .await
            .map_err(|error| error.to_string())?;
        if bytes as u64 > limit || !line.ends_with('\n') {
            return Err("The launcher control stream ended or sent an invalid frame".into());
        }
        let mut value: Value = serde_json::from_str(&line).map_err(|error| error.to_string())?;
        let proof = value
            .as_object_mut()
            .and_then(|fields| fields.remove("proof"))
            .ok_or("The launcher control message is missing its proof")?;
        let proof: Vec<u8> = serde_json::from_value(proof).map_err(|error| error.to_string())?;
        if value["type"] != kind
            || value["updateId"] != self.update_id()
            || self.proof(kind, &value).verify_slice(&proof).is_err()
        {
            return Err("The launcher received an unexpected control message".into());
        }
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_native_update_proof_covers_the_requested_version() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let context = Context {
            port: address.port(),
            token: uuid::Uuid::new_v4().to_string(),
            update_id: uuid::Uuid::new_v4().to_string(),
        };
        let stream = TcpStream::connect(address).await.unwrap();
        let mut sender = Control::with_payload_proof(stream, context.clone(), true);
        let (stream, _) = listener.accept().await.unwrap();
        let mut receiver = Control::with_payload_proof(stream, context.clone(), true);
        let mut message = json!({
            "type": "request-update", "updateId": context.update_id, "targetVersion": "1.0.0"
        });
        message["proof"] = json!(
            sender
                .proof("request-update", &message)
                .finalize()
                .into_bytes()
                .as_slice()
        );
        message["targetVersion"] = "2.0.0".into();
        sender
            .stream
            .get_mut()
            .write_all(format!("{message}\n").as_bytes())
            .await
            .unwrap();
        assert!(receiver.expect("request-update").await.is_err());
    }
}
