use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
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
}

impl Control {
    pub(crate) fn new(stream: TcpStream, context: Context) -> Self {
        Self {
            context,
            stream: BufReader::new(stream),
        }
    }

    pub(crate) fn update_id(&self) -> &str {
        &self.context.update_id
    }

    fn proof(&self, kind: &str) -> Hmac<Sha256> {
        let mut mac = Hmac::<Sha256>::new_from_slice(self.context.token.as_bytes())
            .expect("HMAC accepts any key length");
        mac.update(kind.as_bytes());
        mac.update(b"\0");
        mac.update(self.update_id().as_bytes());
        mac
    }

    pub(crate) async fn send(&mut self, kind: &str, mut value: Value) -> Result<(), String> {
        value["type"] = kind.into();
        value["updateId"] = self.update_id().into();
        value["proof"] = json!(self.proof(kind).finalize().into_bytes().as_slice());
        let mut frame = serde_json::to_vec(&value).map_err(|error| error.to_string())?;
        frame.push(b'\n');
        self.stream
            .get_mut()
            .write_all(&frame)
            .await
            .map_err(|error| error.to_string())
    }

    pub(crate) async fn expect(&mut self, kind: &str) -> Result<Value, String> {
        let mut line = String::new();
        let bytes = (&mut self.stream)
            .take(MAX_FRAME + 1)
            .read_line(&mut line)
            .await
            .map_err(|error| error.to_string())?;
        if bytes as u64 > MAX_FRAME || !line.ends_with('\n') {
            return Err("The staged trial control stream ended or sent an invalid frame".into());
        }
        let value: Value = serde_json::from_str(&line).map_err(|error| error.to_string())?;
        let proof: Vec<u8> =
            serde_json::from_value(value["proof"].clone()).map_err(|error| error.to_string())?;
        if value["type"] != kind
            || value["updateId"] != self.update_id()
            || self.proof(kind).verify_slice(&proof).is_err()
        {
            return Err("The staged trial received an unexpected control message".into());
        }
        Ok(value)
    }
}
