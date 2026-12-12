use crate::service_trial::{Context, Control};
use serde_json::{Value, json};
use std::{net::Ipv4Addr, path::Path, process::Command, sync::OnceLock, time::Duration};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::Notify,
    time::timeout,
};
use uuid::Uuid;

pub(crate) const ENV: &str = "T3CODE_NATIVE_UPDATE_CONTEXT";
const REQUEST: &str = "request-update";
const RESPONSE: &str = "update-result";
static CLIENT: OnceLock<Context> = OnceLock::new();
static STOP: Notify = Notify::const_new();

pub(crate) fn load_context() {
    if let Some(raw) = std::env::var_os(ENV) {
        // main calls this before spawning threads. Do not pass the launcher credential to providers.
        unsafe { std::env::remove_var(ENV) };
        if let Some(context) = raw
            .to_str()
            .and_then(|raw| serde_json::from_str::<Context>(raw).ok())
            && context.port != 0
            && Uuid::parse_str(&context.token).is_ok_and(|token| token.get_version_num() == 4)
        {
            let _ = CLIENT.set(context);
        }
    }
}

pub(crate) fn available() -> bool {
    CLIENT.get().is_some()
}

pub(crate) async fn shutdown_requested() {
    STOP.notified().await;
}

/// Stops this server so its supervisor starts it again.
pub(crate) fn stop() {
    STOP.notify_one();
}

pub(crate) async fn request(version: &str, database: &Path) -> Result<String, String> {
    let context = CLIENT
        .get()
        .ok_or("The installed launcher cannot activate remote updates.")?;
    let (id, mut control) = timeout(Duration::from_secs(10), async {
        let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, context.port))
            .await
            .map_err(|error| error.to_string())?;
        let mut control = Control::with_payload_proof(stream, context.clone(), true);
        control
            .send(
                REQUEST,
                json!({"targetVersion": version, "dbPath": database}),
            )
            .await?;
        let reply = control.expect(RESPONSE).await?;
        let id = reply["acceptedUpdateId"]
            .as_str()
            .filter(|id| Uuid::parse_str(id).is_ok())
            .ok_or_else(|| {
                reply["reason"]
                    .as_str()
                    .unwrap_or("Could not activate the prepared update.")
                    .to_owned()
            })?;
        Ok::<_, String>((id.to_owned(), control))
    })
    .await
    .map_err(|_| "The service launcher did not answer the update request.".to_owned())??;
    tokio::spawn(async move {
        if timeout(Duration::from_secs(15), control.expect("stop"))
            .await
            .is_ok_and(|result| result.is_ok())
        {
            STOP.notify_one();
        }
    });
    Ok(id)
}

pub(crate) struct Launcher {
    listener: TcpListener,
    context: Context,
}

impl Launcher {
    pub(crate) async fn attach(command: &mut Command) -> Option<Self> {
        let connected = async {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
            let context = Context {
                port: listener.local_addr()?.port(),
                token: Uuid::new_v4().to_string(),
                update_id: Uuid::new_v4().to_string(),
            };
            command.env(ENV, serde_json::to_string(&context)?);
            Ok::<_, std::io::Error>(Self { listener, context })
        }
        .await;
        match connected {
            Ok(channel) => Some(channel),
            Err(error) => {
                eprintln!("[service-launcher] Could not start the native update channel: {error}");
                None
            }
        }
    }

    pub(crate) async fn receive(&self) -> Result<(Control, Value), String> {
        Control::accept(&self.listener, &self.context, REQUEST, true).await
    }
}

pub(crate) async fn reply(
    control: &mut Control,
    result: &Result<String, String>,
) -> Result<(), String> {
    let payload = match result {
        Ok(id) => json!({"acceptedUpdateId": id}),
        Err(reason) => json!({"reason": reason}),
    };
    control.send(RESPONSE, payload).await
}
