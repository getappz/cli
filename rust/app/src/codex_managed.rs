mod account;
mod ipc;
pub(crate) mod signin;
#[cfg(test)]
mod tests;

use crate::provider_run;
use serde_json::{Value, json};
use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Command, ExitCode},
    sync::{Arc, Mutex},
    thread,
};
use tokio::{
    sync::{Semaphore, oneshot},
    task::JoinSet,
};

const IPC_ERROR: &str =
    "Could not prepare the private managed Codex token listener. Restart T3 and retry.";
const MODEL_PROVIDER: &str = "model_provider=\"openai_token_sharing\"";
const PRIVATE_ENV: &[&str] = &[
    "ACCESS_TOKEN",
    "OPENAI_API_KEY",
    "OPENAI_BASE_URL",
    "T3CODE_CODEX_LAUNCH_ARGS",
];

pub(crate) struct Launch {
    pub(crate) executable: PathBuf,
    pub(crate) environment: Vec<(String, String)>,
    pub(crate) launch_args: Vec<String>,
    pub(crate) profile: String,
    pub(crate) runtime_lease: std::fs::File,
}

#[derive(Default)]
pub(crate) struct Broker {
    listener: Mutex<Option<Running>>,
}

struct Running {
    endpoint: String,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

type Renew = dyn Fn(&str, &str) -> Result<account::Renewed, account::RenewalError> + Send + Sync;

impl Running {
    fn start(dir: PathBuf, environment_id: String, renew: Arc<Renew>) -> Result<Self, String> {
        let (ready, endpoint) = std::sync::mpsc::sync_channel(1);
        let (stop, stopped) = oneshot::channel();
        let thread = thread::Builder::new()
            .name("t3-codex-token-broker".into())
            .spawn(move || {
                let Ok(runtime) = runtime() else { return };
                runtime.block_on(async {
                    let Ok(listener) = ipc::Listener::bind() else {
                        return;
                    };
                    if ready.send(listener.endpoint()).is_ok() {
                        serve(listener, dir, environment_id, renew, stopped).await;
                    }
                });
            })
            .map_err(|_| IPC_ERROR)?;
        let endpoint = endpoint.recv().map_err(|_| IPC_ERROR)?;
        Ok(Self {
            endpoint,
            stop: Some(stop),
            thread: Some(thread),
        })
    }
}

async fn serve(
    mut listener: ipc::Listener,
    dir: PathBuf,
    environment_id: String,
    renew: Arc<Renew>,
    mut stopped: oneshot::Receiver<()>,
) {
    let mut connections = JoinSet::new();
    let jobs = Arc::new(Semaphore::new(16));
    let closing = tokio_util::sync::CancellationToken::new();
    loop {
        tokio::select! {
            biased;
            _ = &mut stopped => break,
            _ = connections.join_next(), if !connections.is_empty() => {},
            stream = listener.accept() => match stream {
                Ok(mut stream) if connections.len() < 32 => {
                    let (dir, environment_id, renew, jobs) =
                        (dir.clone(), environment_id.clone(), renew.clone(), jobs.clone());
                    let closing = closing.clone();
                    connections.spawn(async move {
                        let request = tokio::select! {
                            biased;
                            _ = closing.cancelled() => return,
                            request = ipc::request(&mut stream) => request,
                        };
                        let Ok(request) = request else { return };
                        if environment_id != request.environment_id {
                            return;
                        }
                        let Ok(_permit) = jobs.try_acquire_owned() else { return };
                        let slot = account::slot(&dir, &request.instance_id);
                        // The rotation belongs to the server. A disconnected helper cannot
                        // cancel an exchange after the old refresh token has been spent.
                        let result = tokio::task::spawn_blocking(move || {
                            account::access(&slot, Some(&request.profile_key), |client, refresh| renew(client, refresh),
                                remember(&dir, &request.instance_id))
                        }).await;
                        if let Ok(Ok(account)) = result {
                            let _ = ipc::respond(&mut stream, account.access_token).await;
                        }
                    });
                }
                Ok(_) => {}
                Err(error) if matches!(error.kind(), io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted) => {},
                Err(_) => break,
            },
        }
    }
    closing.cancel();
    drop(listener);
    while connections.join_next().await.is_some() {}
}

fn runtime() -> io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

pub(crate) fn managed(instance: &Value) -> bool {
    instance["config"]["setupMode"] == "managed"
}

pub(crate) fn reserved_environment(name: &str) -> bool {
    PRIVATE_ENV
        .iter()
        .any(|key| name == *key || (cfg!(windows) && name.eq_ignore_ascii_case(key)))
}

pub(crate) fn apply_environment(
    command: &mut Command,
    environment: &[(String, String)],
    launch_args: &[String],
) {
    provider_run::apply_environment(command, environment);
    if launch_args
        .get(1)
        .is_some_and(|value| value == MODEL_PROVIDER)
    {
        for key in PRIVATE_ENV {
            command.env_remove(key);
        }
    }
}

impl Broker {
    pub(crate) fn prepare(
        &self,
        dir: &Path,
        id: &str,
        instance: &Value,
        mut environment: Vec<(String, String)>,
    ) -> Result<Launch, String> {
        if !matches!(crate::policy_cli::installed_policy(), Ok(None)) {
            return Err("Managed provider execution is unavailable".into());
        }
        let runtime_lease = crate::codex_install::managed::lease(dir)?;
        let (executable, _) = installed(dir)?;
        let environment_id =
            crate::environment_id::load(&dir.join("environment-id")).map_err(|_| IPC_ERROR)?;
        let endpoint = {
            let mut listener = self
                .listener
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if listener.as_ref().is_none_or(|running| {
                running
                    .thread
                    .as_ref()
                    .is_none_or(thread::JoinHandle::is_finished)
            }) {
                *listener = Some(Running::start(
                    dir.to_owned(),
                    environment_id.clone(),
                    Arc::new(account::renew),
                )?);
            }
            listener.as_ref().unwrap().endpoint.clone()
        };
        let profile = account::access(
            &account::slot(dir, id),
            None,
            account::renew,
            remember(dir, id),
        )?
        .profile_key();
        let home = crate::serve::provider_configuration::managed_codex_home(dir, id, instance)?;
        environment.retain(|(name, _)| name != "CODEX_HOME" && !reserved_environment(name));
        environment.push(("CODEX_HOME".into(), home));

        let command = std::env::current_exe().map_err(|_| IPC_ERROR)?;
        let command = command.to_str().ok_or(IPC_ERROR)?;
        let auth_args = json!([
            "__managed-chatgpt-token",
            endpoint,
            id,
            environment_id,
            profile
        ]);
        let provider = format!(
            "model_providers.openai_token_sharing={{name=\"OpenAI Token Sharing\",base_url=\"https://api.openai.com/v1\",model_catalog_url=\"https://api.openai.com/v1/models\",wire_api=\"responses\",requires_openai_auth=false,supports_websockets=false,auth={{command={},args={auth_args},timeout_ms={},refresh_interval_ms=0}}}}",
            json!(command),
            ipc::COMMAND_TIMEOUT_MS,
        );
        let launch_args = [
            MODEL_PROVIDER.to_owned(),
            provider,
            "features.api_key_model_discovery=true".into(),
            "features.multi_agent=false".into(),
            "features.multi_agent_v2=false".into(),
            "agents.enabled=false".into(),
        ]
        .into_iter()
        .flat_map(|setting| ["-c".into(), setting])
        .collect();
        Ok(Launch {
            executable,
            environment,
            launch_args,
            profile,
            runtime_lease,
        })
    }
}

pub(crate) fn installed(dir: &Path) -> Result<(PathBuf, String), String> {
    crate::codex_install::managed::resolve(dir)
}

/// Node remembers a disconnected account on its registration so reconnecting stays bound to it.
fn remember<'a>(dir: &'a Path, instance: &'a str) -> impl FnOnce(&account::Account) + 'a {
    move |active| {
        let _ = signin::remember(dir, instance, active);
    }
}

pub(crate) fn access_token(
    dir: &Path,
    instance: &str,
    profile: &str,
) -> Result<String, &'static str> {
    account::access(
        &account::slot(dir, instance),
        Some(profile),
        account::renew,
        remember(dir, instance),
    )
    .map(|account| account.access_token)
}

pub(crate) fn auth(dir: &Path, instance: &str) -> Result<(Value, String), &'static str> {
    let account = account::inspect(&account::slot(dir, instance))?;
    if !account.sharing() {
        return Err("Token sharing is disabled. Sign in with ChatGPT and enable token sharing.");
    }
    let mut auth = json!({
        "subscriptionSharing": true, "profileId": account.client_id(),
        "status": "authenticated", "type": "chatgpt", "label": "ChatGPT",
    });
    if let Some(email) = account
        .email
        .as_deref()
        .map(str::trim)
        .filter(|email| !email.is_empty())
    {
        auth["email"] = json!(email);
    }
    Ok((auth, account.profile_key()))
}

pub(crate) fn helper(args: &[std::ffi::OsString]) -> ExitCode {
    fn run(args: &[std::ffi::OsString]) -> Option<()> {
        let [endpoint, instance, environment, profile] = args else {
            return None;
        };
        let request = ipc::Request {
            version: 1,
            instance_id: instance.to_str()?.to_owned(),
            environment_id: environment.to_str()?.to_owned(),
            profile_key: profile.to_str()?.to_owned(),
        };
        let token = runtime()
            .ok()?
            .block_on(ipc::token(endpoint.to_str()?, request))
            .ok()?;
        io::stdout().lock().write_all(token.as_bytes()).ok()
    }
    if run(args).is_some() {
        ExitCode::SUCCESS
    } else {
        eprintln!("Could not access the managed ChatGPT connection. Reconnect in Appz Studio.");
        ExitCode::FAILURE
    }
}
