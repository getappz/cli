use crate::service_state::{PendingUpdate, read_selection};
use crate::service_trial::{Context, Control, ENV};
use serde_json::json;
use std::{
    env,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{net::TcpStream, time::timeout};
use uuid::Uuid;

use super::Result;

const DEADLINE: Duration = Duration::from_secs(30);
const VERSION: &str = env!("CARGO_PKG_VERSION");

pub(super) struct Trial {
    base: PathBuf,
    control: Control,
}

impl Trial {
    pub(super) async fn open(dir: &Path) -> Result<Option<Self>> {
        let Some(context) = env::var_os(ENV) else {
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
        let pending = Self::pending_update(base, &context.update_id)?;
        crate::service_cli::validate_trial_snapshot(base, dir, &pending)?;
        let stream = timeout(
            DEADLINE,
            TcpStream::connect((Ipv4Addr::LOCALHOST, context.port)),
        )
        .await??;
        let mut trial = Self {
            base: base.to_owned(),
            control: Control::new(stream, context),
        };
        timeout(DEADLINE, async {
            trial.control.send("hello", json!({})).await?;
            trial.control.expect("start").await
        })
        .await??;
        if !crate::service_cli::begin_trial(&trial.base, dir, &pending)? {
            return Err(super::StateDirOwned(dir.to_owned()).into());
        }
        Ok(Some(trial))
    }

    fn pending_update(base: &Path, update_id: &str) -> Result<PendingUpdate> {
        read_selection(base)?
            .and_then(|selection| selection.pending)
            .filter(|pending| pending.id == update_id && pending.target_version == VERSION)
            .ok_or_else(|| "The staged trial does not match the pending service update".into())
    }

    pub(super) async fn wait_for_commit(mut self, port: u16) -> Result<()> {
        timeout(DEADLINE, async {
            self.control
                .send("prepared", json!({"version": VERSION, "port": port}))
                .await?;
            self.control.expect("committed").await
        })
        .await??;
        let committed = read_selection(&self.base)?.is_some_and(|selection| {
            selection.version == VERSION
                && selection.update_identity.is_some_and(|(id, status)| {
                    id == self.control.update_id() && status == "committed"
                })
        });
        if !committed {
            return Err("The staged update was not committed in the service selection".into());
        }
        Ok(())
    }
}
