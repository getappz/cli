use crate::service_state::read_selection;
use hmac::{Hmac, Mac};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::Sha256;
use std::{
    env,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
    time::timeout,
};
use uuid::Uuid;

use super::Result;

const DEADLINE: Duration = Duration::from_secs(30);
const MAX_FRAME: u64 = 4096;
const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Context {
    port: u16,
    token: String,
    update_id: String,
}

pub(super) struct Trial {
    base: PathBuf,
    context: Context,
    stream: BufReader<TcpStream>,
}

impl Trial {
    pub(super) async fn open(dir: &Path) -> Result<Option<Self>> {
        let Some(context) = env::var_os("T3_STANDALONE_TRIAL") else {
            return Ok(None);
        };
        let context: Context =
            serde_json::from_str(context.to_str().ok_or("Invalid staged trial context")?)?;
        if Uuid::parse_str(&context.token)?.get_version_num() != 4 {
            return Err("Invalid staged trial token".into());
        }
        let base = dir
            .parent()
            .filter(|_| dir.file_name().is_some_and(|name| name == "userdata"))
            .ok_or("A staged trial requires a T3 home")?;
        Self::check_pending(base, dir, &context.update_id)?;
        let stream = timeout(
            DEADLINE,
            TcpStream::connect((Ipv4Addr::LOCALHOST, context.port)),
        )
        .await??;
        let mut trial = Self {
            base: base.to_owned(),
            context,
            stream: BufReader::new(stream),
        };
        timeout(DEADLINE, async {
            trial.send("hello", json!({})).await?;
            trial.expect("start").await
        })
        .await??;
        Self::check_pending(&trial.base, dir, &trial.context.update_id)?;
        Ok(Some(trial))
    }

    fn check_pending(base: &Path, dir: &Path, update_id: &str) -> Result<()> {
        let pending = read_selection(base)?
            .and_then(|selection| selection.pending)
            .filter(|pending| pending.id == update_id && pending.target_version == VERSION)
            .ok_or("The staged trial does not match the pending service update")?;
        crate::service_cli::validate_trial_snapshot(base, dir, &pending)?;
        Ok(())
    }

    pub(super) async fn wait_for_commit(mut self, port: u16) -> Result<()> {
        timeout(DEADLINE, async {
            self.send("prepared", json!({"version": VERSION, "port": port}))
                .await?;
            self.expect("committed").await
        })
        .await??;
        let committed = read_selection(&self.base)?.is_some_and(|selection| {
            selection.version == VERSION
                && selection.update_identity.is_some_and(|(id, status)| {
                    id == self.context.update_id && status == "committed"
                })
        });
        if !committed {
            return Err("The staged update was not committed in the service selection".into());
        }
        Ok(())
    }

    fn proof(&self, kind: &str) -> Hmac<Sha256> {
        let mut mac = Hmac::<Sha256>::new_from_slice(self.context.token.as_bytes())
            .expect("HMAC accepts any key length");
        mac.update(kind.as_bytes());
        mac.update(b"\0");
        mac.update(self.context.update_id.as_bytes());
        mac
    }

    async fn send(&mut self, kind: &str, mut value: Value) -> Result<()> {
        value["type"] = kind.into();
        value["updateId"] = self.context.update_id.as_str().into();
        value["proof"] = json!(self.proof(kind).finalize().into_bytes().as_slice());
        let mut frame = serde_json::to_vec(&value)?;
        frame.push(b'\n');
        self.stream.get_mut().write_all(&frame).await?;
        Ok(())
    }

    async fn expect(&mut self, kind: &str) -> Result<()> {
        let mut line = String::new();
        let bytes = (&mut self.stream)
            .take(MAX_FRAME + 1)
            .read_line(&mut line)
            .await?;
        if bytes as u64 > MAX_FRAME || !line.ends_with('\n') {
            return Err("The staged trial control stream ended or sent an invalid frame".into());
        }
        let value: Value = serde_json::from_str(&line)?;
        let proof: Vec<u8> = serde_json::from_value(value["proof"].clone())?;
        if value["type"] != kind
            || value["updateId"] != self.context.update_id
            || self.proof(kind).verify_slice(&proof).is_err()
        {
            return Err("The staged trial received an unexpected control message".into());
        }
        Ok(())
    }
}
