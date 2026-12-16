use super::*;
use axum::http::header;
use futures_util::SinkExt;
use std::collections::HashMap;
use std::{
    io,
    path::PathBuf,
    process::{Command as Process, ExitStatus, Stdio},
};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Message as Frame, client::IntoClientRequest},
};

pub(crate) fn configured_executable() -> Option<PathBuf> {
    if std::env::var("T3_TAURI_PREVIEW_BACKEND").as_deref() == Ok("playwright") {
        return None;
    }
    find_executable(
        std::env::var_os("T3_OBSCURA_EXE")
            .as_deref()
            .map(std::path::Path::new),
        std::env::var_os("LOCALAPPDATA")
            .as_deref()
            .map(std::path::Path::new),
        std::env::var_os("PATH").as_deref(),
    )
}

pub(crate) fn executable_name() -> &'static str {
    if cfg!(windows) {
        "obscura.exe"
    } else {
        "obscura"
    }
}

pub(crate) fn find_executable(
    override_path: Option<&std::path::Path>,
    local_app_data: Option<&std::path::Path>,
    path: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    let valid = |path: &std::path::Path| path.is_absolute() && path.is_file();
    if let Some(executable) = override_path {
        return valid(executable).then(|| executable.to_path_buf());
    }
    local_app_data
        .map(|dir| dir.join("T3 Code/tools/obscura").join(executable_name()))
        .into_iter()
        .chain(
            path.into_iter()
                .flat_map(std::env::split_paths)
                .map(|dir| dir.join(executable_name())),
        )
        .find(|candidate| valid(candidate))
}

#[derive(Clone)]
pub(crate) struct Client {
    browser: std::sync::Arc<BrowserOwner>,
    page: Option<std::sync::Arc<PageOwner>>,
    dialog: watch::Sender<(u64, Value)>,
    pub(crate) resume_on_dialog: bool,
}

struct BrowserOwner {
    commands: mpsc::Sender<Request>,
    shutdown: watch::Sender<bool>,
}

impl Drop for BrowserOwner {
    fn drop(&mut self) {
        let _ = self.shutdown.send(true);
    }
}

pub(crate) struct IsolatedContext {
    browser: Client,
    lease: std::sync::Arc<ContextOwner>,
}

impl IsolatedContext {
    pub(crate) async fn close(&self) -> Result<()> {
        let mut completion = self.lease.completion.clone();
        self.lease.release();
        completion
            .wait_for(|result| result.is_some())
            .await
            .map_err(|_| "The Obscura connection closed.")?
            .as_ref()
            .unwrap()
            .clone()
            .map_err(Into::into)
    }

    pub(crate) async fn new_page(&self) -> Result<Client> {
        let mut page = self.browser.browser_client();
        page.attach_page(self.lease.clone(), true).await?;
        Ok(page)
    }

    pub(crate) async fn into_page(mut self) -> Result<Client> {
        let result = self.browser.attach_isolated_page(self.lease.clone()).await;
        if result.is_err() {
            let _ = self.close().await;
        }
        result?;
        Ok(self.browser)
    }
}

struct ContextOwner {
    releases: mpsc::UnboundedSender<ContextRelease>,
    release: std::sync::Mutex<Option<watch::Sender<Option<std::result::Result<(), String>>>>>,
    completion: watch::Receiver<Option<std::result::Result<(), String>>>,
    id: String,
}

struct ContextRelease {
    id: String,
    completion: watch::Sender<Option<std::result::Result<(), String>>>,
}

impl ContextOwner {
    fn release(&self) {
        if let Some(completion) = self.release.lock().unwrap().take() {
            let _ = self.releases.send(ContextRelease {
                id: self.id.clone(),
                completion,
            });
        }
    }

    fn closed(&self) -> bool {
        self.release.lock().unwrap().is_none()
    }
}

impl Drop for ContextOwner {
    fn drop(&mut self) {
        self.release();
    }
}

struct Response {
    value: Value,
    context: Option<std::sync::Arc<ContextOwner>>,
    target: Option<std::sync::Arc<TargetOwner>>,
}

struct PageOwner {
    closed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    _context: Option<std::sync::Arc<ContextOwner>>,
    target_lease: Option<std::sync::Arc<TargetOwner>>,
    _target: String,
    session: String,
}

struct TargetOwner {
    id: String,
    closed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    context: std::sync::Mutex<Option<std::sync::Arc<ContextOwner>>>,
    releases: mpsc::UnboundedSender<String>,
}

impl TargetOwner {
    fn close(&self) {
        if !self.closed.swap(true, std::sync::atomic::Ordering::AcqRel) {
            let _ = self.releases.send(self.id.clone());
            self.context.lock().unwrap().take();
        }
    }
}

impl Drop for TargetOwner {
    fn drop(&mut self) {
        self.close();
    }
}

struct Request {
    target_context: Option<std::sync::Arc<ContextOwner>>,
    closed: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    method: String,
    params: Value,
    session: Option<String>,
    resume_on_dialog: bool,
    auth_challenge_id: Option<Value>,
    dialog_generation: Option<u64>,
    dialog: watch::Sender<(u64, Value)>,
    reply: oneshot::Sender<Result<Response>>,
}

impl Client {
    fn connected(
        mut socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
        child: impl Send + 'static,
    ) -> Self {
        let (commands, mut requests) = mpsc::channel::<Request>(8);
        let (dialog, _) = watch::channel((0, Value::Null));
        let state = dialog.clone();
        let (shutdown, mut closing) = watch::channel(false);
        let (target_releases, mut targets_released) = mpsc::unbounded_channel::<String>();
        let (lease_releases, mut released) = mpsc::unbounded_channel::<ContextRelease>();
        tokio::spawn(async move {
            let _child = child;
            let mut sequence = 0u64;
            let mut sessions = HashMap::from([(None, state)]);
            let mut contexts = std::collections::HashSet::<String>::new();
            let mut context_leases = HashMap::<String, std::sync::Weak<ContextOwner>>::new();
            let mut disposals = HashMap::new();
            let mut completions =
                HashMap::<u64, watch::Sender<Option<std::result::Result<(), String>>>>::new();
            let mut targets = HashMap::<String, String>::new();
            let mut target_leases = HashMap::<String, std::sync::Weak<TargetOwner>>::new();
            let mut session_targets = HashMap::<String, String>::new();
            let mut session_contexts = HashMap::<String, String>::new();
            let mut main_frames = HashMap::new();
            let mut pending = HashMap::<u64, Request>::new();
            loop {
                tokio::select! {
                    biased;
                    _ = closing.changed() => break,
                    _ = async {
                        match disposals.values().min().copied() {
                            Some(deadline) => tokio::time::sleep_until(deadline).await,
                            None => std::future::pending().await,
                        }
                    } => {
                        let now = tokio::time::Instant::now();
                        disposals.retain(|id, deadline| {
                            if *deadline > now { return true; }
                            if let Some(completion) = completions.remove(id) {
                                completion.send_replace(Some(Err("The Obscura context close timed out.".into())));
                            }
                            false
                        });
                    }
                    Some(target) = targets_released.recv() => {
                        target_leases.remove(&target);
                        targets.remove(&target);
                        session_targets.retain(|session, owner| {
                            if owner != &target { return true; }
                            sessions.remove(&Some(session.clone()));
                            main_frames.remove(&Some(session.clone()));
                            session_contexts.remove(session);
                            pending.retain(|_, request| request.session.as_ref() != Some(session));
                            false
                        });
                        sequence += 1;
                        let close = json!({"id":sequence,"method":"Target.closeTarget","params":{"targetId":target}});
                        if socket.send(Frame::Text(close.to_string().into())).await.is_err() { break; }
                    }
                    Some(release) = released.recv() => {
                        let context = release.id;
                        context_leases.remove(&context);
                        for (target, owner) in &targets {
                            if owner == &context {
                                if let Some(lease) = target_leases.remove(target).and_then(|lease| lease.upgrade()) {
                                    lease.closed.store(true, std::sync::atomic::Ordering::Release);
                                    lease.context.lock().unwrap().take();
                                }
                            }
                        }
                        targets.retain(|_, owner| owner != &context);
                        session_contexts.retain(|session, owner| {
                            if owner != &context { return true; }
                            session_targets.remove(session);
                            sessions.remove(&Some(session.clone()));
                            main_frames.remove(&Some(session.clone()));
                            false
                        });
                        pending.retain(|_, request| matches!(request.method.as_str(), "Target.createBrowserContext" | "Target.disposeBrowserContext") || !request.closed.as_ref().is_some_and(|closed| closed.load(std::sync::atomic::Ordering::Acquire)));
                        if contexts.remove(&context) {
                            sequence += 1;
                            disposals.insert(sequence, tokio::time::Instant::now() + BUDGET);
                            completions.insert(sequence, release.completion);
                            let dispose = json!({"id":sequence,"method":"Target.disposeBrowserContext",
                                "params":{"browserContextId":context}});
                            if socket.send(Frame::Text(dispose.to_string().into())).await.is_err() { break; }
                        }
                    }
                    request = requests.recv() => {
                        let Some(request) = request else { break };
                        if request.closed.as_ref().is_some_and(|closed| closed.load(std::sync::atomic::Ordering::Acquire)) {
                            let _ = request.reply.send(Err("The Obscura page closed.".into()));
                            continue;
                        }
                        if request.target_context.as_ref().is_some_and(|context| context.closed()) {
                            let _ = request.reply.send(Err("The Obscura context closed.".into()));
                            continue;
                        }
                        pending.retain(|_, request| !request.reply.is_closed() || request.target_context.is_some() || matches!(request.method.as_str(), "Target.createBrowserContext" | "Target.disposeBrowserContext"));
                        let state = &request.dialog;
                        let resolving = matches!(request.method.as_str(), "Page.handleJavaScriptDialog" | "Fetch.continueWithAuth");
                        if resolving && (state.borrow().1.is_null()
                            || pending.values().any(|other| other.session == request.session && matches!(other.method.as_str(), "Page.handleJavaScriptDialog" | "Fetch.continueWithAuth")))
                        {
                            let _ = request.reply.send(Err("No dialog is pending.".into()));
                            continue;
                        }
                        if (request.method == "Page.handleJavaScriptDialog" && request.dialog_generation != Some(state.borrow().0))
                            || (request.method == "Page.handleJavaScriptDialog" && state.borrow().1["type"] == "auth")
                            || (request.method == "Fetch.continueWithAuth" && (request.params["requestId"] != state.borrow().1["requestId"] || request.auth_challenge_id.as_ref() != state.borrow().1.get("authChallengeId"))) {
                            let _ = request.reply.send(Err("The browser dialog has changed. Read its current status before responding.".into()));
                            continue;
                        }
                        if !state.borrow().1.is_null() && !resolving {
                            let _ = request.reply.send(Err(DIALOG_PENDING.into()));
                            continue;
                        }
                        sequence += 1;
                        let mut wire = json!({"id":sequence,"method":request.method,"params":request.params});
                        if let Some(session) = &request.session {
                            wire["sessionId"] = json!(session);
                            sessions.insert(Some(session.clone()), request.dialog.clone());
                        }
                        if socket.send(Frame::Text(wire.to_string().into())).await.is_err() {
                            break;
                        }
                        if request.method == "Fetch.continueWithAuth" {
                            state.send_modify(|state| state.1 = Value::Null);
                        }
                        if request.method == "Target.disposeBrowserContext" {
                            if let Some(context) = request.params["browserContextId"].as_str() {
                                contexts.remove(context);
                                disposals.insert(sequence, tokio::time::Instant::now() + BUDGET);
                            }
                        }
                        pending.insert(sequence, request);
                    }
                    frame = socket.next() => {
                        let Some(Ok(frame)) = frame else { break };
                        let Frame::Text(text) = frame else { continue };
                        let Ok(wire) = serde_json::from_str::<Value>(&text) else { continue };
                        if let Some(id) = wire["id"].as_u64() {
                            if completions.contains_key(&id) && wire.get("sessionId").is_some() { continue; }
                            if pending.get(&id).is_some_and(|request| wire.get("sessionId").is_some()
                                && wire["sessionId"].as_str() != request.session.as_deref()) { continue; }
                            disposals.remove(&id);
                            if let Some(completion) = completions.remove(&id) {
                                completion.send_replace(Some(match wire["error"]["message"].as_str() {
                                    Some(message) => Err(message.to_owned()),
                                    None => Ok(()),
                                }));
                            }
                            if let Some(request) = pending.remove(&id) {
                                let result = match wire["error"]["message"].as_str() {
                                    Some(message) => Err(message.to_owned().into()),
                                    None => Ok(Response { value: wire["result"].clone(), context: None, target: None }),
                                };
                                if request.method == "Page.getFrameTree" && wire.get("error").is_none() {
                                    main_frames.insert(request.session.clone(), wire["result"]["frameTree"]["frame"]["id"].as_str().map(str::to_owned));
                                }
                                let mut result = result;
                                if wire.get("error").is_none() {
                                    match request.method.as_str() {
                                        "Target.disposeBrowserContext" => {
                                            if let Some(context) = request.params["browserContextId"].as_str() { contexts.remove(context); }
                                        }
                                        "Target.createBrowserContext" => {
                                            if let Some(id) = wire["result"]["browserContextId"].as_str().filter(|id| !id.is_empty()) {
                                                contexts.insert(id.to_owned());
                                                if let Ok(response) = &mut result {
                                                    let (completion, result) = watch::channel(None);
                                                    response.context = Some(std::sync::Arc::new(ContextOwner { releases: lease_releases.clone(), release: std::sync::Mutex::new(Some(completion)), completion: result, id: id.to_owned() }));
                                                    context_leases.insert(id.to_owned(), std::sync::Arc::downgrade(response.context.as_ref().unwrap()));
                                                }
                                            }
                                        }
                                        "Target.createTarget" => {
                                            if let (Some(target), Some(context), Ok(response)) = (wire["result"]["targetId"].as_str().filter(|id| !id.is_empty()), request.target_context.clone(), &mut result) {
                                                let lease = std::sync::Arc::new(TargetOwner { id: target.to_owned(), closed: Default::default(), context: std::sync::Mutex::new(Some(context)), releases: target_releases.clone() });
                                                target_leases.insert(target.to_owned(), std::sync::Arc::downgrade(&lease));
                                                response.target = Some(lease);
                                            }
                                            if let (Some(target), Some(context)) = (wire["result"]["targetId"].as_str(), request.params["browserContextId"].as_str()) {
                                                targets.insert(target.to_owned(), context.to_owned());
                                            }
                                        }
                                        "Target.attachToTarget" if !request.reply.is_closed() && request.params["targetId"].as_str().is_some_and(|target| targets.contains_key(target)) => {
                                            if let Some(session) = wire["result"]["sessionId"].as_str() {
                                                sessions.insert(Some(session.to_owned()), request.dialog.clone());
                                                if let Some(target) = request.params["targetId"].as_str() { session_targets.insert(session.to_owned(), target.to_owned()); }
                                                if let Some(context) = request.params["targetId"].as_str().and_then(|target| targets.get(target)) {
                                                    session_contexts.insert(session.to_owned(), context.clone());
                                                }
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                                let _ = request.reply.send(result);
                            }
                            continue;
                        }
                        if wire["method"] == "Target.detachedFromTarget"
                            && wire["params"]["sessionId"].as_str().is_some_and(|session| sessions.contains_key(&Some(session.to_owned())))
                        {
                            if let Some(lease) = wire["params"]["sessionId"].as_str().and_then(|session| session_targets.get(session)).and_then(|target| target_leases.get(target)).and_then(std::sync::Weak::upgrade) {
                                lease.close();
                                continue;
                            }
                            if let Some(context) = wire["params"]["sessionId"].as_str().and_then(|session| session_contexts.get(session).cloned()) {
                                if let Some(lease) = context_leases.get(&context).and_then(std::sync::Weak::upgrade) {
                                    lease.release();
                                }
                            }
                            continue;
                        }
                        let target_session = wire["sessionId"].as_str().map(str::to_owned);
                        let Some(state) = sessions.get(&target_session) else { continue };
                        let main_frame = main_frames.entry(target_session.clone()).or_insert(None);
                        if wire["method"] == "Page.frameNavigated" && wire["params"]["frame"].get("parentId").is_none() {
                            *main_frame = wire["params"]["frame"]["id"].as_str().map(str::to_owned);
                        }
                        let abandons_auth = wire["method"] == "Network.requestWillBeSent"
                            && wire["params"]["type"] == "Document"
                            && main_frame.is_some()
                            && wire["params"]["frameId"].as_str() == main_frame.as_deref()
                            && wire["params"]["request"]["url"].as_str()
                                .and_then(|raw| url::Url::parse(raw).ok())
                                .is_none_or(|url| matches!(url.scheme(),
                                    "about" | "blob" | "chrome" | "data" | "devtools" | "file"
                                    | "filesystem" | "http" | "https" | "javascript" | "view-source"));
                        if wire["method"] == "Fetch.requestPaused" || (wire["method"] == "Fetch.authRequired" && !state.borrow().1.is_null()) {
                            sequence += 1;
                            let auth = wire["method"] == "Fetch.authRequired";
                            let mut response = json!({"id":sequence,
                                "method":if auth { "Fetch.continueWithAuth" } else { "Fetch.continueRequest" },
                                "params":{"requestId":wire["params"]["requestId"]}});
                            if auth {
                                response["params"]["authChallengeResponse"] = json!({"response":"CancelAuth"});
                            }
                            if let Some(session) = &target_session { response["sessionId"] = json!(session); }
                            if socket.send(Frame::Text(response.to_string().into())).await.is_err() { break; }
                            continue;
                        }
                        if (wire["method"] == "Page.javascriptDialogOpening" || abandons_auth) && state.borrow().1["type"] == "auth" {
                            sequence += 1;
                            let mut response = json!({"id":sequence,"method":"Fetch.continueWithAuth",
                                "params":{"requestId":state.borrow().1["requestId"],
                                    "authChallengeResponse":{"response":"CancelAuth"}}});
                            if let Some(session) = &target_session { response["sessionId"] = json!(session); }
                            if socket.send(Frame::Text(response.to_string().into())).await.is_err() { break; }
                        }
                        if abandons_auth && state.borrow().1["type"] == "auth" {
                            state.send_modify(|state| state.1 = Value::Null);
                        }
                        let mut opened = false;
                        state.send_if_modified(|state| {
                            match wire["method"].as_str() {
                                Some("Page.javascriptDialogOpening") => {
                                    opened = true;
                                    state.0 += 1;
                                }
                                Some("Fetch.authRequired") => {
                                    opened = true;
                                    state.0 += 1;
                                    let challenge = &wire["params"]["authChallenge"];
                                    let realm = challenge["realm"].as_str().unwrap_or_default();
                                    state.1 = json!({"type":"auth", "authChallengeId":Uuid::new_v4().to_string(),
                                        "requestId":wire["params"]["requestId"], "url":challenge["origin"],
                                        "message":format!("{}{} asks you to sign in.{}",
                                            if challenge["source"] == "Proxy" { "The proxy " } else { "" },
                                            challenge["origin"].as_str().unwrap_or_default(),
                                            if realm.is_empty() { String::new() } else { format!(" It says: {realm}") }),
                                        "defaultPrompt":""});
                                    return true;
                                }
                                Some("Page.javascriptDialogClosed") => {}
                                _ => return false,
                            }
                            update_dialog(&mut state.1, wire["method"].as_str().unwrap(), &wire["params"]);
                            true
                        });
                        if opened {
                            for (_, request) in pending.extract_if(|_, request| {
                                request.session == target_session && (wire["method"] == "Fetch.authRequired" || !request.resume_on_dialog) && !matches!(request.method.as_str(), "Page.handleJavaScriptDialog" | "Fetch.continueWithAuth")
                            }) {
                                let _ = request.reply.send(Err(DIALOG_PENDING.into()));
                            }
                        }
                    }
                }
            }
            requests.close();
            let mut creating: Vec<_> = pending
                .iter()
                .filter(|(_, request)| request.method == "Target.createBrowserContext")
                .map(|(id, _)| *id)
                .collect();
            drop(pending);
            // Register live leases before sending disposals so later close callers share the reply.
            for lease in context_leases.values().filter_map(std::sync::Weak::upgrade) {
                lease.release();
            }
            let mut queued_completions = HashMap::new();
            while let Ok(release) = released.try_recv() {
                queued_completions.insert(release.id, release.completion);
            }
            // Keep the process guard alive through cleanup replies, under one shutdown budget.
            let _ = tokio::time::timeout_at(tokio::time::Instant::now() + BUDGET, async {
                loop {
                    for context in contexts.drain() {
                        sequence += 1;
                        if let Some(completion) = queued_completions.remove(&context) {
                            completions.insert(sequence, completion);
                        }
                        disposals.insert(sequence, tokio::time::Instant::now() + BUDGET);
                        let dispose = json!({"id":sequence,"method":"Target.disposeBrowserContext",
                            "params":{"browserContextId":context}});
                        if socket
                            .send(Frame::Text(dispose.to_string().into()))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    if disposals.is_empty() && creating.is_empty() {
                        break;
                    }
                    let Some(Ok(frame)) = socket.next().await else {
                        break;
                    };
                    let Frame::Text(text) = frame else {
                        if socket.flush().await.is_err() {
                            break;
                        }
                        continue;
                    };
                    let Ok(wire) = serde_json::from_str::<Value>(&text) else {
                        continue;
                    };
                    let Some(id) = wire["id"].as_u64() else {
                        continue;
                    };
                    if wire.get("sessionId").is_some() {
                        continue;
                    }
                    disposals.remove(&id);
                    if let Some(completion) = completions.remove(&id) {
                        completion.send_replace(Some(match wire["error"]["message"].as_str() {
                            Some(message) => Err(message.to_owned()),
                            None => Ok(()),
                        }));
                    }
                    if creating.contains(&id) {
                        creating.retain(|pending_id| *pending_id != id);
                        if wire.get("error").is_none() {
                            if let Some(context) = wire["result"]["browserContextId"]
                                .as_str()
                                .filter(|id| !id.is_empty())
                            {
                                contexts.insert(context.to_owned());
                            }
                        }
                    }
                }
            })
            .await;
            for (_, completion) in completions {
                completion.send_replace(Some(Err(
                    "The Obscura connection closed before context close completed.".into(),
                )));
            }
        });
        Self {
            browser: std::sync::Arc::new(BrowserOwner { commands, shutdown }),
            page: None,
            dialog,
            resume_on_dialog: false,
        }
    }

    #[cfg(test)]
    pub(crate) async fn test_connection(endpoint: String) -> Result<Self> {
        let (socket, _) = connect_async(endpoint).await?;
        Ok(Self::connected(socket, ()))
    }

    pub(crate) async fn start_browser<F>(
        executable: &std::path::Path,
        spawn: impl FnOnce(Process) -> io::Result<F>,
    ) -> Result<Self>
    where
        F: FnMut() -> io::Result<Option<ExitStatus>> + Send + 'static,
    {
        let ready = tempfile::tempdir()?;
        let path = ready.path().join("ready.json");
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let mut child = Process::new(executable);
        child
            .args([
                "serve",
                "--host",
                "127.0.0.1",
                "--port",
                "0",
                "--ready-file",
            ])
            .arg(&path)
            .env("OBSCURA_CDP_TOKEN", &token)
            .env_remove("T3_STANDALONE_PREVIEW_SECRET")
            .env_remove("OBSCURA_ALLOW_PRIVATE_NETWORK")
            .env_remove("OBSCURA_ALLOW_FILE_ACCESS")
            .env("OBSCURA_NAV_TIMEOUT_MS", "8000")
            .env("OBSCURA_CDP_COMMAND_TIMEOUT_MS", "10000")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if std::env::var("T3_OBSCURA_ALLOW_PRIVATE_NETWORK").as_deref() == Ok("1") {
            child.arg("--allow-private-network");
        }
        let mut child = spawn(child)?;
        let port = loop {
            if let Ok(bytes) = tokio::fs::read(&path).await {
                if let Ok(ready) = serde_json::from_slice::<Value>(&bytes) {
                    break ready["port"]
                        .as_u64()
                        .and_then(|port| u16::try_from(port).ok())
                        .filter(|port| *port != 0)
                        .ok_or("Missing Obscura CDP port")?;
                }
            }
            if child()?.is_some() {
                return Err("Obscura exited during startup.".into());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let mut handshake =
            format!("ws://127.0.0.1:{port}/devtools/browser").into_client_request()?;
        handshake
            .headers_mut()
            .insert(header::AUTHORIZATION, format!("Bearer {token}").parse()?);
        let (socket, _) = connect_async(handshake).await?;
        Ok(Self::connected(socket, child))
    }

    fn browser_client(&self) -> Self {
        Self {
            browser: self.browser.clone(),
            page: None,
            dialog: watch::channel((0, Value::Null)).0,
            resume_on_dialog: self.resume_on_dialog,
        }
    }

    pub(crate) async fn create_isolated_context(&self) -> Result<IsolatedContext> {
        let mut browser = self.browser_client();
        let response = browser
            .request(
                "Target.createBrowserContext",
                json!({"disposeOnDetach":true}),
            )
            .await?;
        Ok(IsolatedContext {
            browser,
            lease: response.context.ok_or("Missing Obscura browser context")?,
        })
    }

    #[cfg(test)]
    async fn open_isolated_page(&mut self) -> Result<()> {
        let page = self.create_isolated_context().await?.into_page().await?;
        *self = page;
        Ok(())
    }

    async fn attach_isolated_page(&mut self, context: std::sync::Arc<ContextOwner>) -> Result<()> {
        self.attach_page(context, false).await
    }

    async fn attach_page(
        &mut self,
        context: std::sync::Arc<ContextOwner>,
        scoped: bool,
    ) -> Result<()> {
        if context.closed() {
            return Err("The Obscura context closed.".into());
        }
        self.dialog = watch::channel((0, Value::Null)).0;
        let target = self
            .request_with_context(
                "Target.createTarget",
                json!({"url":"about:blank","browserContextId":context.id}),
                scoped.then(|| context.clone()),
            )
            .await?;
        let target_lease = target.target;
        if context.closed() {
            return Err("The Obscura context closed.".into());
        }
        let target = target.value["targetId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or("Missing Obscura target")?;
        let session = self
            .command(
                "Target.attachToTarget",
                json!({"targetId":target,"flatten":true}),
            )
            .await?;
        if context.closed() {
            return Err("The Obscura context closed.".into());
        }
        self.page = Some(std::sync::Arc::new(PageOwner {
            closed: target_lease
                .as_ref()
                .map(|target| target.closed.clone())
                .unwrap_or_default(),
            _context: (!scoped).then_some(context),
            target_lease,
            _target: target.to_owned(),
            session: session["sessionId"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or("Missing Obscura CDP session")?
                .to_owned(),
        }));
        Ok(())
    }

    pub(crate) async fn command(&mut self, method: &str, params: Value) -> Result<Value> {
        Ok(self.request(method, params).await?.value)
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Response> {
        self.request_with_context(method, params, None).await
    }

    async fn request_with_context(
        &mut self,
        method: &str,
        mut params: Value,
        target_context: Option<std::sync::Arc<ContextOwner>>,
    ) -> Result<Response> {
        if self
            .page
            .as_ref()
            .is_some_and(|page| page.closed.load(std::sync::atomic::Ordering::Acquire))
        {
            return Err("The Obscura page closed.".into());
        }
        let auth_challenge_id = params
            .as_object_mut()
            .and_then(|params| params.remove("authChallengeId"));
        let (reply, response) = oneshot::channel();
        let dialog_generation = params
            .as_object_mut()
            .and_then(|params| params.remove("dialogGeneration"))
            .and_then(|generation| generation.as_u64());
        self.browser
            .commands
            .send(Request {
                target_context,
                closed: self.page.as_ref().map(|page| page.closed.clone()),
                method: method.to_owned(),
                params,
                session: self.page.as_ref().map(|page| page.session.clone()),
                resume_on_dialog: self.resume_on_dialog,
                auth_challenge_id,
                dialog_generation,
                dialog: self.dialog.clone(),
                reply,
            })
            .await
            .map_err(|_| "The Obscura connection closed.")?;
        match response.await {
            Ok(_)
                if self
                    .page
                    .as_ref()
                    .is_some_and(|page| page.closed.load(std::sync::atomic::Ordering::Acquire)) =>
            {
                Err("The Obscura page closed.".into())
            }
            Ok(result) => result,
            Err(_) => Err("The Obscura connection closed.".into()),
        }
    }

    pub(crate) fn close(&self) {
        if let Some(page) = &self.page {
            if let Some(target) = &page.target_lease {
                target.close();
            } else if !page.closed.swap(true, std::sync::atomic::Ordering::AcqRel) {
                if let Some(context) = &page._context {
                    context.release();
                }
            }
        } else {
            let _ = self.browser.shutdown.send(true);
        }
    }

    pub(crate) fn dialog(&self) -> (u64, Value) {
        self.dialog.borrow().clone()
    }

    pub(crate) fn clear_dialog(&self, generation: u64) {
        self.dialog.send_if_modified(|state| {
            if state.0 != generation || state.1.is_null() {
                return false;
            }
            state.1 = Value::Null;
            true
        });
    }

    #[cfg(test)]
    pub(crate) async fn wait_for_dialog(&self) {
        self.dialog
            .subscribe()
            .wait_for(|state| !state.1.is_null())
            .await
            .unwrap();
    }

    pub(crate) async fn execute<T: Command>(&mut self, command: T) -> Result<T::Response> {
        let result = self
            .command(
                command.identifier().as_ref(),
                serde_json::to_value(command)?,
            )
            .await?;
        Ok(T::response_from_value(result)?)
    }

    pub(crate) async fn snapshot(
        &mut self,
        save: bool,
        artifacts: &std::path::Path,
    ) -> Result<Value> {
        let url = self
            .execute(GetFrameTreeParams::default())
            .await?
            .frame_tree
            .frame
            .url;
        if !safe_url(&json!(url)) {
            return Err("Obscura left the supported HTTP(S) document.".into());
        }
        let title = self
            .execute(
                EvaluateParams::builder()
                    .expression("document.title")
                    .return_by_value(true)
                    .build()?,
            )
            .await?
            .result
            .value
            .unwrap_or(Value::Null);
        let tree = self.execute(GetFullAxTreeParams::default()).await?;
        let mut access = String::new();
        let mut visible = String::new();
        for node in tree.nodes.into_iter().filter(|node| !node.ignored) {
            let Some(Value::String(role)) = node.role.and_then(|role| role.value) else {
                continue;
            };
            let name = node
                .name
                .and_then(|name| name.value)
                .and_then(|name| {
                    name.as_str()
                        .map(|s| s.chars().take(1_000).collect::<String>())
                })
                .unwrap_or_default();
            if role == "StaticText" && visible.len() < 20_000 && !name.is_empty() {
                visible.push_str(&name);
                visible.push('\n');
            }
            if access.len() < 20_000 {
                access.push_str(&format!("- {} {}\n", role, serde_json::to_string(&name)?));
            }
        }
        let captured = self
            .execute(
                CaptureScreenshotParams::builder()
                    .format(CaptureScreenshotFormat::Png)
                    .build(),
            )
            .await?;
        let png = STANDARD.decode(AsRef::<str>::as_ref(&captured.data))?;
        if png.len() < 24 || !png.starts_with(b"\x89PNG\r\n\x1a\n") {
            return Err("Invalid Obscura PNG capture.".into());
        }
        if save {
            tokio::fs::create_dir_all(artifacts).await?;
            let path = artifacts.join(format!("browser-screenshot-{}.png", Uuid::new_v4()));
            tokio::fs::write(&path, &png).await?;
            return Ok(json!({"url":url,"screenshotPath":path}));
        }
        let width = u32::from_be_bytes(png[16..20].try_into()?);
        let height = u32::from_be_bytes(png[20..24].try_into()?);
        Ok(
            json!({"url":url,"title":title,"loading":false,"visibleText":visible,"accessibilityTree":access,
            "consoleEntries":[],"networkEntries":[],"actionTimeline":[],
            "screenshot":{"mimeType":"image/png","width":width,"height":height}}),
        )
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn context_close_waits_for_result_and_survives_canceled_waiter() {
        for mode in [
            "success",
            "error",
            "timeout",
            "disconnect",
            "shutdown",
            "queued_shutdown",
            "shutdown_late_success",
            "shutdown_late_error",
            "shutdown_late_disconnect",
        ] {
            let late_close = mode.starts_with("shutdown_late_");
            let rejected = matches!(mode, "error" | "shutdown_late_error");
            let disconnected = matches!(mode, "disconnect" | "shutdown_late_disconnect");
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("ws://{}", listener.local_addr().unwrap());
            let (disposed, mut disposal) = oneshot::channel();
            let (finish, finished) = oneshot::channel();
            let peer = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                let mut disposed = Some(disposed);
                let mut finished = Some(finished);
                let mut count = 0;
                let mut created = 0;
                let mut survivor_disposed = false;
                while let Some(Ok(Frame::Text(text))) = socket.next().await {
                    let wire: Value = serde_json::from_str(&text).unwrap();
                    let result = match wire["method"].as_str().unwrap() {
                        "Target.createBrowserContext" => {
                            created += 1;
                            json!({"browserContextId":if created == 1 { "awaited" } else { "survivor" }})
                        }
                        "Target.createTarget" => {
                            json!({"targetId":wire["params"]["browserContextId"]})
                        }
                        "Target.attachToTarget" => json!({"sessionId":wire["params"]["targetId"]}),
                        "Target.closeTarget" => json!({"success":true}),
                        "Target.disposeBrowserContext" => {
                            if wire["params"]["browserContextId"] == "survivor" {
                                assert!(!survivor_disposed);
                                survivor_disposed = true;
                                socket
                                    .send(Frame::Text(
                                        json!({"id":wire["id"],"result":{}}).to_string().into(),
                                    ))
                                    .await
                                    .unwrap();
                                continue;
                            }
                            count += 1;
                            assert_eq!(count, 1, "duplicate context disposal");
                            socket
                                .send(Frame::Text(
                                    json!({"id":wire["id"],"sessionId":"wrong","result":{}})
                                        .to_string()
                                        .into(),
                                ))
                                .await
                                .unwrap();
                            disposed.take().unwrap().send(()).unwrap();
                            finished.take().unwrap().await.unwrap();
                            if disconnected {
                                break;
                            }
                            if rejected {
                                socket
                                    .send(Frame::Text(
                                        json!({"id":wire["id"],"error":{"message":"close failed"}})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await
                                    .unwrap();
                                continue;
                            }
                            json!({})
                        }
                        "Browser.getVersion" => json!({"alive":true}),
                        "Runtime.evaluate" => {
                            assert_eq!(wire["sessionId"], "survivor");
                            assert!(!survivor_disposed);
                            json!({"alive":true})
                        }
                        method => panic!("unexpected {method}"),
                    };
                    socket
                        .send(Frame::Text(
                            json!({"id":wire["id"],"result":result}).to_string().into(),
                        ))
                        .await
                        .unwrap();
                }
                assert_eq!(count, 1);
            });
            let mut browser = Client::test_connection(endpoint).await.unwrap();
            let context = browser.create_isolated_context().await.unwrap();
            let closing_page = context.new_page().await.unwrap();
            let survivor = browser.create_isolated_context().await.unwrap();
            let mut surviving_page = survivor.new_page().await.unwrap();
            if late_close {
                browser.close();
                (&mut disposal).await.unwrap();
            }
            let mut closing = Box::pin(context.close());
            let pending = std::future::poll_fn(|cx| {
                std::task::Poll::Ready(std::future::Future::poll(closing.as_mut(), cx).is_pending())
            })
            .await;
            assert!(pending, "context close returned before the disposal reply");
            if mode == "queued_shutdown" {
                browser.close();
            }
            if !late_close {
                disposal.await.unwrap();
            }
            assert!(
                std::future::poll_fn(|cx| std::task::Poll::Ready(
                    std::future::Future::poll(closing.as_mut(), cx).is_pending()
                ))
                .await
            );
            drop(closing);
            if mode == "timeout" {
                tokio::time::pause();
                tokio::time::advance(BUDGET).await;
                assert!(
                    context
                        .close()
                        .await
                        .unwrap_err()
                        .to_string()
                        .contains("timed out")
                );
                tokio::time::resume();
            }
            if mode == "shutdown" {
                browser.close();
            }
            finish.send(()).unwrap();
            for _ in 0..2 {
                let result = context.close().await;
                assert_eq!(
                    result.is_err(),
                    rejected || disconnected || mode == "timeout",
                    "unexpected close result for {mode}: {result:?}",
                );
                if rejected {
                    let error = result.unwrap_err();
                    assert_eq!(error.to_string(), "close failed");
                }
            }
            assert!(context.new_page().await.is_err());
            if mode != "queued_shutdown" && !late_close {
                assert!(
                    closing_page
                        .page
                        .as_ref()
                        .unwrap()
                        .closed
                        .load(std::sync::atomic::Ordering::Acquire)
                );
            }
            if !disconnected && !late_close && !matches!(mode, "shutdown" | "queued_shutdown") {
                assert_eq!(
                    surviving_page
                        .command("Runtime.evaluate", json!({}))
                        .await
                        .unwrap()["alive"],
                    true
                );
                assert_eq!(
                    browser
                        .command("Browser.getVersion", json!({}))
                        .await
                        .unwrap()["alive"],
                    true
                );
            }
            drop(closing_page);
            drop(surviving_page);
            drop(survivor);
            drop(context);
            drop(browser);
            tokio::time::timeout(BUDGET, peer).await.unwrap().unwrap();
        }
    }
    use super::*;

    #[tokio::test]
    async fn shutdown_releases_process_at_deadline_without_disposal_reply() {
        for mode in ["close", "multi_close", "detach", "canceled_creation"] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("ws://{}", listener.local_addr().unwrap());
            let peer = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                let mut count = 0;
                let mut disposals = 0;
                loop {
                    let frame = socket.next().await.unwrap().unwrap();
                    let wire: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                    let result = match wire["method"].as_str().unwrap() {
                        "Target.createBrowserContext" => {
                            if mode == "canceled_creation" {
                                let frame = socket.next().await.unwrap().unwrap();
                                let next: Value =
                                    serde_json::from_str(frame.to_text().unwrap()).unwrap();
                                assert_eq!(next["method"], "Browser.getVersion");
                                socket
                                    .send(Frame::Text(
                                        json!({"id":next["id"],"result":{}}).to_string().into(),
                                    ))
                                    .await
                                    .unwrap();
                            }
                            count += 1;
                            json!({"browserContextId":format!("private{count}")})
                        }
                        "Target.createTarget" => json!({"targetId":"page"}),
                        "Target.attachToTarget" => json!({"sessionId":"attached"}),
                        "Page.enable" => {
                            socket.send(Frame::Text(json!({"method":"Target.detachedFromTarget","params":{"sessionId":"attached"}}).to_string().into())).await.unwrap();
                            json!({})
                        }
                        "Target.disposeBrowserContext" => {
                            assert!(
                                wire["params"]["browserContextId"]
                                    .as_str()
                                    .unwrap()
                                    .starts_with("private")
                            );
                            assert!(wire.get("sessionId").is_none());
                            disposals += 1;
                            if mode == "multi_close" && disposals == 1 {
                                continue;
                            }
                            return socket;
                        }
                        method => panic!("unexpected command {method}"),
                    };
                    socket
                        .send(Frame::Text(
                            json!({"id":wire["id"],"result":result}).to_string().into(),
                        ))
                        .await
                        .unwrap();
                }
            });
            let (socket, _) = connect_async(endpoint).await.unwrap();
            let (released, mut release) = oneshot::channel();
            let mut client = Client::connected(socket, ChildLifetime(Some(released)));
            if mode != "canceled_creation" {
                client.open_isolated_page().await.unwrap();
            }
            let mut second = client.clone();
            if mode == "multi_close" {
                second.page = None;
                second.open_isolated_page().await.unwrap();
            }
            // A blocking task prevents paused time from auto-advancing during socket I/O.
            let (clock_hold, clock_gate) = std::sync::mpsc::channel::<()>();
            let (started, ready) = oneshot::channel();
            let clock_guard = tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                let _ = clock_gate.recv();
            });
            ready.await.unwrap();
            tokio::time::pause();
            if mode == "canceled_creation" {
                let mut clone = client.clone();
                let mut creation =
                    Box::pin(clone.command("Target.createBrowserContext", json!({})));
                assert!(futures_util::poll!(&mut creation).is_pending());
                drop(creation);
                client
                    .command("Browser.getVersion", json!({}))
                    .await
                    .unwrap();
            } else if mode == "detach" {
                // Session commands establish the page routing used by detach events.
                client.command("Page.enable", json!({})).await.unwrap();
            } else {
                let _ = client.browser.shutdown.send(true);
            }
            let mut socket = peer.await.unwrap();
            tokio::time::advance(BUDGET - Duration::from_millis(1)).await;
            socket.send(Frame::Ping(vec![1].into())).await.unwrap();
            assert!(matches!(
                socket.next().await.unwrap().unwrap(),
                Frame::Pong(_)
            ));
            assert!(matches!(
                release.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
            // Tokio timers have millisecond resolution; cross the deadline tick.
            tokio::time::advance(Duration::from_millis(2)).await;
            let _ = socket.send(Frame::Ping(vec![2].into())).await;
            if mode == "detach" || mode == "canceled_creation" {
                assert!(matches!(socket.next().await, Some(Ok(Frame::Pong(_)))));
                let _ = client.browser.shutdown.send(true);
            } else {
                assert!(!matches!(socket.next().await, Some(Ok(Frame::Pong(_)))));
            }
            release.await.unwrap();
            drop(clock_hold);
            clock_guard.await.unwrap();
            tokio::time::resume();
        }
    }

    #[tokio::test]
    async fn closing_client_disposes_context_before_disconnect() {
        for (detached, disposal_error, keep_open) in [
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (true, true, false),
            (true, true, true),
            (true, false, true),
        ] {
            let (disposing, disposal_started) = oneshot::channel();
            let (release, released) = oneshot::channel();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("ws://{}", listener.local_addr().unwrap());
            let peer = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                let mut disposals = 0;
                let mut gate = Some((disposing, released));
                while let Some(Ok(Frame::Text(text))) = socket.next().await {
                    let wire: Value = serde_json::from_str(&text).unwrap();
                    let result = match wire["method"].as_str().unwrap() {
                        "Target.createBrowserContext" => json!({"browserContextId":"private"}),
                        "Target.createTarget" => json!({"targetId":"page"}),
                        "Target.attachToTarget" => json!({"sessionId":"attached"}),
                        "Page.getFrameTree" => json!({"frameTree":{"frame":{"id":"main"}}}),
                        "Target.disposeBrowserContext" => {
                            assert!(wire.get("sessionId").is_none());
                            assert_eq!(wire["params"], json!({"browserContextId":"private"}));
                            disposals += 1;
                            if detached {
                                let (disposing, released) = gate.take().unwrap();
                                disposing.send(()).unwrap();
                                released.await.unwrap();
                            }
                            socket.send(Frame::Ping(vec![1].into())).await.unwrap();
                            assert!(matches!(
                                socket.next().await.unwrap().unwrap(),
                                Frame::Pong(_)
                            ));
                            json!({})
                        }
                        method => panic!("unexpected command {method}"),
                    };
                    socket
                        .send(Frame::Text(
                            if disposal_error && wire["method"] == "Target.disposeBrowserContext" {
                                json!({"id":wire["id"],"error":{"message":"disposal rejected"}})
                            } else {
                                json!({"id":wire["id"],"result":result})
                            }
                            .to_string()
                            .into(),
                        ))
                        .await
                        .unwrap();
                    if detached && wire["method"] == "Page.getFrameTree" {
                        socket.send(Frame::Text(json!({"method":"Target.detachedFromTarget","params":{"sessionId":"attached"}}).to_string().into())).await.unwrap();
                    }
                }
                assert_eq!(disposals, 1, "shutdown left its isolated context alive");
            });
            let (socket, _) = connect_async(endpoint).await.unwrap();
            let (released, release_process) = oneshot::channel();
            let mut client = Client::connected(socket, ChildLifetime(Some(released)));
            client.open_isolated_page().await.unwrap();
            client
                .command("Page.getFrameTree", json!({}))
                .await
                .unwrap();
            let clone = client.clone();
            if detached {
                disposal_started.await.unwrap();
            }
            if !keep_open {
                let _ = client.browser.shutdown.send(true);
                let _ = clone.browser.shutdown.send(true);
            }
            if detached {
                release.send(()).unwrap();
            }
            if keep_open {
                let _ = client.browser.shutdown.send(true);
            }
            tokio::time::timeout(BUDGET, release_process)
                .await
                .unwrap()
                .unwrap();
            assert!(
                client
                    .command("Browser.getVersion", json!({}))
                    .await
                    .is_err()
            );
            drop(client);
            drop(clone);
            tokio::time::timeout(BUDGET, peer).await.unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn shutdown_drains_in_flight_context_creation() {
        for (disposal_error, canceled, keep_open) in [
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (false, true, true),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("ws://{}", listener.local_addr().unwrap());
            let (created, creation) = oneshot::channel();
            let (release, released) = oneshot::channel();
            let (disposed, disposal) = oneshot::channel();
            let peer = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                let frame = socket.next().await.unwrap().unwrap();
                let create: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                assert_eq!(create["method"], "Target.createBrowserContext");
                created.send(()).unwrap();
                if canceled {
                    let frame = socket.next().await.unwrap().unwrap();
                    let next: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                    assert_eq!(next["method"], "Browser.getVersion");
                    socket
                        .send(Frame::Text(
                            json!({"id":next["id"],"result":{}}).to_string().into(),
                        ))
                        .await
                        .unwrap();
                }
                released.await.unwrap();
                socket
                    .send(Frame::Text(
                        json!({"id":create["id"],"result":{"browserContextId":"late"}})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
                let frame = socket
                    .next()
                    .await
                    .expect("shutdown discarded the creation reply")
                    .unwrap();
                let dispose: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                assert_eq!(dispose["method"], "Target.disposeBrowserContext");
                assert_eq!(dispose["params"], json!({"browserContextId":"late"}));
                assert!(dispose.get("sessionId").is_none());
                // A browser-level round trip proves the connection survives until disposal replies.
                socket.send(Frame::Ping(vec![1].into())).await.unwrap();
                let pong = socket.next().await.unwrap().unwrap();
                assert!(matches!(pong, Frame::Pong(_)));
                let reply = if disposal_error {
                    json!({"id":dispose["id"],"error":{"message":"disposal rejected"}})
                } else {
                    json!({"id":dispose["id"],"result":{}})
                };
                socket
                    .send(Frame::Text(reply.to_string().into()))
                    .await
                    .unwrap();
                disposed.send(()).unwrap();
                if keep_open {
                    let frame = socket.next().await.unwrap().unwrap();
                    let next: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                    assert_eq!(next["method"], "Browser.getVersion");
                    socket
                        .send(Frame::Text(
                            json!({"id":next["id"],"result":{}}).to_string().into(),
                        ))
                        .await
                        .unwrap();
                }
                assert!(!matches!(socket.next().await, Some(Ok(Frame::Text(_)))));
            });
            let mut client = Client::test_connection(endpoint).await.unwrap();
            let mut closing = client.clone();
            let command = tokio::spawn(async move {
                client
                    .command(
                        "Target.createBrowserContext",
                        json!({"disposeOnDetach":true}),
                    )
                    .await
            });
            creation.await.unwrap();
            if canceled {
                command.abort();
                assert!(command.await.unwrap_err().is_cancelled());
                closing
                    .command("Browser.getVersion", json!({}))
                    .await
                    .unwrap();
                if !keep_open {
                    let _ = closing.browser.shutdown.send(true);
                }
                release.send(()).unwrap();
                if keep_open {
                    tokio::time::timeout(BUDGET, disposal)
                        .await
                        .unwrap()
                        .unwrap();
                    // Acknowledged cleanup must not expire the surviving browser.
                    tokio::time::pause();
                    tokio::time::advance(BUDGET + Duration::from_millis(1)).await;
                    tokio::time::resume();
                    closing
                        .command("Browser.getVersion", json!({}))
                        .await
                        .unwrap();
                    let _ = closing.browser.shutdown.send(true);
                }
                tokio::time::timeout(BUDGET, peer).await.unwrap().unwrap();
                continue;
            }
            let _ = closing.browser.shutdown.send(true);
            release.send(()).unwrap();
            tokio::time::timeout(BUDGET, peer).await.unwrap().unwrap();
            assert!(command.await.unwrap().is_err());
        }
    }

    #[tokio::test]
    async fn detached_page_disposes_only_its_context_once() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("ws://{}", listener.local_addr().unwrap());
        let (disposed, disposal) = oneshot::channel();
        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut disposals = 0;
            let mut disposed = Some(disposed);
            while let Some(Ok(Frame::Text(text))) = socket.next().await {
                let wire: Value = serde_json::from_str(&text).unwrap();
                let method = wire["method"].as_str().unwrap();
                let result = match method {
                    "Target.createBrowserContext" => json!({"browserContextId":"private"}),
                    "Target.createTarget" => json!({"targetId":"page"}),
                    "Target.attachToTarget" => json!({"sessionId":"attached"}),
                    "Page.getFrameTree" => json!({"frameTree":{"frame":{"id":"main"}}}),
                    "Target.disposeBrowserContext" => {
                        assert!(wire.get("sessionId").is_none());
                        assert_eq!(wire["params"], json!({"browserContextId":"private"}));
                        disposals += 1;
                        disposed.take().unwrap().send(()).unwrap();
                        json!({})
                    }
                    _ => panic!("unexpected command {method}"),
                };
                socket
                    .send(Frame::Text(
                        json!({"id":wire["id"],"result":result}).to_string().into(),
                    ))
                    .await
                    .unwrap();
                if method == "Page.getFrameTree" {
                    for session in ["unrelated", "attached", "attached"] {
                        socket.send(Frame::Text(json!({"method":"Target.detachedFromTarget","params":{"sessionId":session}}).to_string().into())).await.unwrap();
                    }
                    socket.send(Frame::Text(json!({"method":"Page.javascriptDialogOpening","sessionId":"attached","params":{"type":"alert","message":"barrier"}}).to_string().into())).await.unwrap();
                }
            }
            assert_eq!(disposals, 1, "closed page left its isolated context alive");
        });
        let mut client = Client::test_connection(endpoint).await.unwrap();
        client.open_isolated_page().await.unwrap();
        client
            .command("Page.getFrameTree", json!({}))
            .await
            .unwrap();
        tokio::time::timeout(BUDGET, disposal)
            .await
            .unwrap()
            .unwrap();
        client.clear_dialog(client.dialog().0);
        let _ = client.browser.shutdown.send(true);
        peer.await.unwrap();
        assert!(client.command("Runtime.evaluate", json!({})).await.is_err());
        let _ = client.browser.shutdown.send(true);
    }

    #[tokio::test]
    async fn failed_page_setup_disposes_context_before_returning() {
        for (failed_method, disposal_error) in [
            ("Target.createTarget", false),
            ("Target.attachToTarget", false),
            ("Target.createTarget", true),
            ("Target.attachToTarget", true),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("ws://{}", listener.local_addr().unwrap());
            let (disposing, disposal_started) = oneshot::channel();
            let (acknowledge, acknowledged) = oneshot::channel();
            let peer = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                let mut disposed = false;
                let mut disposal_gate = Some((disposing, acknowledged));
                loop {
                    let frame = socket.next().await.unwrap().unwrap();
                    let wire: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                    let method = wire["method"].as_str().unwrap();
                    let response = if method == failed_method {
                        json!({"id":wire["id"],"error":{"message":"setup refused"}})
                    } else {
                        let result = match method {
                            "Target.createBrowserContext" => json!({"browserContextId":"private"}),
                            "Target.createTarget" => json!({"targetId":"page"}),
                            "Target.disposeBrowserContext" => {
                                assert_eq!(wire["params"], json!({"browserContextId":"private"}));
                                disposed = true;
                                let (disposing, acknowledged) = disposal_gate.take().unwrap();
                                disposing.send(()).unwrap();
                                acknowledged.await.unwrap();
                                if disposal_error {
                                    socket.send(Frame::Text(json!({"id":wire["id"],"error":{"message":"cleanup refused"}}).to_string().into())).await.unwrap();
                                    let _ = socket.next().await;
                                    return;
                                }
                                json!({})
                            }
                            "Runtime.evaluate" => {
                                assert!(disposed, "failed setup left its context alive");
                                break;
                            }
                            _ => panic!("unexpected command {method}"),
                        };
                        json!({"id":wire["id"],"result":result})
                    };
                    socket
                        .send(Frame::Text(response.to_string().into()))
                        .await
                        .unwrap();
                }
            });
            let (socket, _) = connect_async(endpoint).await.unwrap();
            let (released, release) = oneshot::channel();
            let mut client = Client::connected(socket, ChildLifetime(Some(released)));
            let clone = client.clone();
            let result = {
                let setup = client.open_isolated_page();
                tokio::pin!(setup);
                tokio::select! {
                    _ = disposal_started => {}
                    result = &mut setup => panic!("setup returned before disposal: {result:?}"),
                }
                assert!(futures_util::poll!(&mut setup).is_pending());
                acknowledge.send(()).unwrap();
                setup.await
            };
            assert_eq!(result.unwrap_err().to_string(), "setup refused");
            assert!(client.page.is_none());
            if disposal_error {
                let _ = client.browser.shutdown.send(true);
                tokio::time::timeout(BUDGET, release)
                    .await
                    .unwrap()
                    .unwrap();
                tokio::time::timeout(BUDGET, peer).await.unwrap().unwrap();
                drop(clone);
                continue;
            }
            // A subsequent browser command must follow the disposal acknowledgement.
            let _ = client.command("Runtime.evaluate", json!({})).await;
            peer.await.unwrap();
            let _ = client.browser.shutdown.send(true);
        }
    }

    #[tokio::test]
    async fn canceled_page_setup_disposes_context_with_browser_clone_alive() {
        for canceled_method in [
            "Target.createTarget",
            "Target.attachToTarget",
            "Target.disposeBrowserContext",
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("ws://{}", listener.local_addr().unwrap());
            let (started, ready) = oneshot::channel();
            let (acknowledge, acknowledged) = oneshot::channel();
            let peer = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                let mut started = Some(started);
                loop {
                    let frame = socket.next().await.unwrap().unwrap();
                    let wire: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                    if wire["method"] == canceled_method
                        && canceled_method != "Target.disposeBrowserContext"
                    {
                        started.take().unwrap().send(()).unwrap();
                        continue;
                    }
                    let result = match wire["method"].as_str().unwrap() {
                        "Target.createBrowserContext" => json!({"browserContextId":"private"}),
                        "Target.createTarget"
                            if canceled_method == "Target.disposeBrowserContext" =>
                        {
                            socket
                                .send(Frame::Text(
                                    json!({"id":wire["id"],"error":{"message":"setup refused"}})
                                        .to_string()
                                        .into(),
                                ))
                                .await
                                .unwrap();
                            continue;
                        }
                        "Target.createTarget" => json!({"targetId":"page"}),
                        "Target.disposeBrowserContext" => {
                            if canceled_method == "Target.disposeBrowserContext" {
                                started.take().unwrap().send(()).unwrap();
                            }
                            assert_eq!(wire["params"], json!({"browserContextId":"private"}));
                            assert!(wire.get("sessionId").is_none());
                            socket.send(Frame::Ping(vec![1].into())).await.unwrap();
                            assert!(matches!(
                                socket.next().await.unwrap().unwrap(),
                                Frame::Pong(_)
                            ));
                            acknowledged.await.unwrap();
                            socket
                                .send(Frame::Text(
                                    json!({"id":wire["id"],"result":{}}).to_string().into(),
                                ))
                                .await
                                .unwrap();
                            if canceled_method == "Target.disposeBrowserContext" {
                                if let Some(Ok(Frame::Text(text))) = socket.next().await {
                                    let command: Value = serde_json::from_str(&text).unwrap();
                                    assert_eq!(command["method"], "Browser.getVersion");
                                    socket
                                        .send(Frame::Text(
                                            json!({"id":command["id"],"result":{}})
                                                .to_string()
                                                .into(),
                                        ))
                                        .await
                                        .unwrap();
                                }
                            }
                            return;
                        }
                        method => panic!("unexpected command {method}"),
                    };
                    socket
                        .send(Frame::Text(
                            json!({"id":wire["id"],"result":result}).to_string().into(),
                        ))
                        .await
                        .unwrap();
                }
            });
            let (socket, _) = connect_async(endpoint).await.unwrap();
            let (released, mut release) = oneshot::channel();
            let mut client = Client::connected(socket, ChildLifetime(Some(released)));
            let mut clone = client.clone();
            let setup = tokio::spawn(async move {
                client.open_isolated_page().await.unwrap();
            });
            ready.await.unwrap();
            setup.abort();
            assert!(setup.await.unwrap_err().is_cancelled());
            assert!(matches!(
                release.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
            acknowledge.send(()).unwrap();
            if canceled_method == "Target.disposeBrowserContext" {
                assert!(
                    clone.command("Browser.getVersion", json!({})).await.is_ok(),
                    "canceled cleanup closed the surviving browser"
                );
            }
            tokio::time::timeout(BUDGET, peer).await.unwrap().unwrap();
            release.await.unwrap();
            drop(clone);
        }
    }

    #[tokio::test]
    async fn canceled_setup_drains_delivered_context_before_resuming() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("ws://{}", listener.local_addr().unwrap());
        let (acknowledge, acknowledged) = oneshot::channel();
        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            for method in [
                "Target.createBrowserContext",
                "Browser.getVersion",
                "Target.disposeBrowserContext",
            ] {
                let frame = socket.next().await.unwrap().unwrap();
                let wire: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                assert_eq!(wire["method"], method);
                let result = if method == "Target.createBrowserContext" {
                    json!({"browserContextId":"delivered"})
                } else {
                    json!({})
                };
                if method == "Target.disposeBrowserContext" {
                    assert_eq!(wire["params"], json!({"browserContextId":"delivered"}));
                    assert!(wire.get("sessionId").is_none());
                    socket.send(Frame::Ping(vec![1].into())).await.unwrap();
                    assert!(matches!(
                        socket.next().await.unwrap().unwrap(),
                        Frame::Pong(_)
                    ));
                    acknowledged.await.unwrap();
                    socket
                        .send(Frame::Text(
                            json!({"id":wire["id"],"result":result}).to_string().into(),
                        ))
                        .await
                        .unwrap();
                    return;
                }
                socket
                    .send(Frame::Text(
                        json!({"id":wire["id"],"result":result}).to_string().into(),
                    ))
                    .await
                    .unwrap();
            }
        });
        let (socket, _) = connect_async(endpoint).await.unwrap();
        let (released, mut release) = oneshot::channel();
        let mut client = Client::connected(socket, ChildLifetime(Some(released)));
        let mut clone = client.clone();
        let mut setup = Box::pin(client.open_isolated_page());
        assert!(futures_util::poll!(&mut setup).is_pending());
        // FIFO replies deliver the context while setup remains deliberately unpolled.
        clone
            .command("Browser.getVersion", json!({}))
            .await
            .unwrap();
        drop(setup);
        assert!(matches!(
            release.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        acknowledge.send(()).unwrap();
        tokio::time::timeout(BUDGET, peer).await.unwrap().unwrap();
        release.await.unwrap();
        drop(clone);
    }

    #[tokio::test]
    async fn context_cleanup_preserves_peer_page() {
        for mode in [
            "detach",
            "drop",
            "cancel",
            "delivered",
            "shutdown",
            "close",
            "close_pending",
            "retry",
            "reopen",
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("ws://{}", listener.local_addr().unwrap());
            let (started, ready) = oneshot::channel();
            let (disposed, disposal) = oneshot::channel();
            let peer = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                let mut count = 0;
                let mut failed = false;
                let mut late = None;
                let mut started = Some(started);
                let mut disposed = Some(disposed);
                let mut contexts = std::collections::HashSet::new();
                while let Some(Ok(Frame::Text(text))) = socket.next().await {
                    let wire: Value = serde_json::from_str(&text).unwrap();
                    let result = match wire["method"].as_str().unwrap() {
                        "Target.createBrowserContext" => {
                            assert!(
                                wire.get("sessionId").is_none(),
                                "context creation must use the browser channel"
                            );
                            if mode == "retry" && count == 1 && !failed {
                                failed = true;
                                socket.send(Frame::Text(json!({"id":wire["id"],"error":{"message":"context creation failed"}}).to_string().into())).await.unwrap();
                                continue;
                            }
                            count += 1;
                            json!({"browserContextId":format!("c{count}")})
                        }
                        "Target.createTarget" => {
                            if count == 2 && mode == "cancel" {
                                started.take().unwrap().send(()).unwrap();
                                continue;
                            }
                            json!({"targetId":wire["params"]["browserContextId"]})
                        }
                        "Target.attachToTarget" => json!({"sessionId":wire["params"]["targetId"]}),
                        "Target.disposeBrowserContext" => {
                            let id = wire["params"]["browserContextId"]
                                .as_str()
                                .unwrap()
                                .to_owned();
                            assert!(wire.get("sessionId").is_none());
                            assert!(contexts.insert(id.clone()), "duplicate disposal");
                            if let Some(reply) = late.take() {
                                socket.send(Frame::Text(reply)).await.unwrap();
                            }
                            if id == "c2" {
                                disposed.take().unwrap().send(()).unwrap();
                            }
                            json!({})
                        }
                        "Page.getFrameTree" => {
                            socket.send(Frame::Text(json!({"method":"Target.detachedFromTarget","params":{"sessionId":"c2"}}).to_string().into())).await.unwrap();
                            json!({})
                        }
                        "Runtime.evaluate"
                            if mode == "close_pending" && wire["sessionId"] == "c2" =>
                        {
                            late = Some(
                                json!({"id":wire["id"],"sessionId":"c2","result":{"alive":true}})
                                    .to_string()
                                    .into(),
                            );
                            started.take().unwrap().send(()).unwrap();
                            continue;
                        }
                        "Browser.getVersion" | "Runtime.evaluate" => json!({"alive":true}),
                        method => panic!("unexpected {method}"),
                    };
                    socket
                        .send(Frame::Text(
                            json!({"id":wire["id"],"result":result}).to_string().into(),
                        ))
                        .await
                        .unwrap();
                }
                assert_eq!(
                    contexts,
                    (1..=if mode == "reopen" { 3 } else { 2 })
                        .map(|id| format!("c{id}"))
                        .collect()
                );
            });
            let mut first = Client::test_connection(endpoint).await.unwrap();
            first.open_isolated_page().await.unwrap();
            let mut second = first.clone();
            if mode == "retry" {
                assert!(second.open_isolated_page().await.is_err());
                assert_eq!(
                    second.command("Runtime.evaluate", json!({})).await.unwrap()["alive"],
                    true
                );
            }
            if mode == "cancel" {
                let setup = tokio::spawn(async move { second.open_isolated_page().await });
                ready.await.unwrap();
                setup.abort();
                assert!(setup.await.unwrap_err().is_cancelled());
            } else if mode == "delivered" {
                let mut setup = Box::pin(second.open_isolated_page());
                assert!(futures_util::poll!(&mut setup).is_pending());
                first
                    .command("Browser.getVersion", json!({}))
                    .await
                    .unwrap();
                drop(setup);
                drop(second);
            } else {
                second.open_isolated_page().await.unwrap();
                if mode == "detach" {
                    second
                        .command("Page.getFrameTree", json!({}))
                        .await
                        .unwrap();
                }
                if mode == "close_pending" {
                    let mut clone = second.clone();
                    let command =
                        tokio::spawn(
                            async move { clone.command("Runtime.evaluate", json!({})).await },
                        );
                    ready.await.unwrap();
                    second.close();
                    assert!(command.await.unwrap().is_err());
                }
                if mode == "close" {
                    let mut clone = second.clone();
                    second.close();
                    second.close();
                    assert!(clone.command("Runtime.evaluate", json!({})).await.is_err());
                }
                if mode == "shutdown" {
                    let _ = first.browser.shutdown.send(true);
                }
                drop(second);
            }
            tokio::time::timeout(BUDGET, disposal)
                .await
                .unwrap()
                .unwrap();
            if mode != "shutdown" {
                if mode == "reopen" {
                    let reopened = first
                        .create_isolated_context()
                        .await
                        .unwrap()
                        .into_page()
                        .await
                        .unwrap();
                    reopened.close();
                    drop(reopened);
                }
                assert_eq!(
                    first.command("Runtime.evaluate", json!({})).await.unwrap()["alive"],
                    true
                );
                drop(first);
            }
            tokio::time::timeout(BUDGET, peer).await.unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn reusable_context_closes_only_its_target_and_releases_last_page() {
        for mode in [
            "close",
            "detach",
            "drop",
            "cancel",
            "late_creation",
            "failed_setup",
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("ws://{}", listener.local_addr().unwrap());
            let (started, ready) = oneshot::channel();
            let peer = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                let mut started = Some(started);
                let mut targets = 0;
                let mut late = None;
                let mut closed = std::collections::HashSet::new();
                let mut disposed = false;
                while let Some(Ok(Frame::Text(text))) = socket.next().await {
                    let wire: Value = serde_json::from_str(&text).unwrap();
                    let result = match wire["method"].as_str().unwrap() {
                        "Target.createBrowserContext" => json!({"browserContextId":"shared"}),
                        "Target.createTarget" => {
                            targets += 1;
                            assert_eq!(wire["params"]["browserContextId"], "shared");
                            if mode == "late_creation" && targets == 2 {
                                late = Some(json!({"id":wire["id"],"result":{"targetId":"p2"}}));
                                started.take().unwrap().send(()).unwrap();
                                continue;
                            }
                            json!({"targetId":format!("p{targets}")})
                        }
                        "Target.attachToTarget" => {
                            if mode == "failed_setup" && wire["params"]["targetId"] == "p2" {
                                socket
                                    .send(Frame::Text(
                                        json!({"id":wire["id"],"error":{"message":"setup failed"}})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await
                                    .unwrap();
                                continue;
                            }
                            if mode == "cancel" && wire["params"]["targetId"] == "p2" {
                                started.take().unwrap().send(()).unwrap();
                                continue;
                            }
                            json!({"sessionId":wire["params"]["targetId"]})
                        }
                        "Target.closeTarget" => {
                            assert!(wire.get("sessionId").is_none());
                            assert!(
                                closed.insert(
                                    wire["params"]["targetId"].as_str().unwrap().to_owned()
                                ),
                                "duplicate target close"
                            );
                            json!({"success":true})
                        }
                        "Target.disposeBrowserContext" => {
                            assert_eq!(
                                closed.len(),
                                2,
                                "context disposed while a peer target survived"
                            );
                            assert!(!disposed);
                            disposed = true;
                            json!({})
                        }
                        "Page.getFrameTree" => {
                            socket.send(Frame::Text(json!({"method":"Target.detachedFromTarget","params":{"sessionId":"p2"}}).to_string().into())).await.unwrap();
                            json!({})
                        }
                        "Runtime.evaluate" => {
                            assert_eq!(wire["sessionId"], "p1");
                            assert!(!disposed, "closing peer disposed the shared context");
                            assert_eq!(closed.len(), 1);
                            json!({"alive":true})
                        }
                        "Browser.getVersion" => {
                            if let Some(reply) = late.take() {
                                socket
                                    .send(Frame::Text(reply.to_string().into()))
                                    .await
                                    .unwrap();
                            }
                            json!({"disposed":disposed})
                        }
                        method => panic!("unexpected {method}"),
                    };
                    socket
                        .send(Frame::Text(
                            json!({"id":wire["id"],"result":result}).to_string().into(),
                        ))
                        .await
                        .unwrap();
                }
                assert!(disposed, "last page did not release context");
            });
            let mut browser = Client::test_connection(endpoint).await.unwrap();
            let context = std::sync::Arc::new(browser.create_isolated_context().await.unwrap());
            let mut first = context.new_page().await.unwrap();
            if mode == "cancel" || mode == "late_creation" {
                let context = context.clone();
                let setup = tokio::spawn(async move { context.new_page().await });
                ready.await.unwrap();
                setup.abort();
                assert!(setup.await.err().unwrap().is_cancelled());
                browser
                    .command("Browser.getVersion", json!({}))
                    .await
                    .unwrap();
            } else if mode == "failed_setup" {
                assert!(context.new_page().await.is_err());
            } else {
                let mut second = context.new_page().await.unwrap();
                if mode == "detach" {
                    assert!(
                        second
                            .command("Page.getFrameTree", json!({}))
                            .await
                            .is_err()
                    );
                } else if mode == "close" {
                    second.close();
                    second.close();
                    assert!(second.command("Runtime.evaluate", json!({})).await.is_err());
                }
                drop(second);
            }
            drop(context);
            assert_eq!(
                first.command("Runtime.evaluate", json!({})).await.unwrap()["alive"],
                true
            );
            let mut clone = first.clone();
            first.close();
            assert!(clone.command("Runtime.evaluate", json!({})).await.is_err());
            assert_eq!(
                browser
                    .command("Browser.getVersion", json!({}))
                    .await
                    .unwrap()["disposed"],
                true
            );
            drop(clone);
            drop(first);
            drop(browser);
            tokio::time::timeout(BUDGET, peer).await.unwrap().unwrap();
        }
    }

    struct ChildLifetime(Option<oneshot::Sender<()>>);

    impl Drop for ChildLifetime {
        fn drop(&mut self) {
            let _ = self.0.take().unwrap().send(());
        }
    }

    #[tokio::test]
    async fn browser_ownership_cleans_up_last_clone_explicit_close_and_failed_setup() {
        for mode in ["last_clone", "close", "failed_setup"] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("ws://{}", listener.local_addr().unwrap());
            let peer = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                let frame = socket.next().await.unwrap().unwrap();
                let wire: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                assert_eq!(
                    wire["method"],
                    if mode == "failed_setup" {
                        "Target.createBrowserContext"
                    } else {
                        "Runtime.evaluate"
                    }
                );
                socket
                    .send(Frame::Text(
                        json!({"id":wire["id"],"result":{}}).to_string().into(),
                    ))
                    .await
                    .unwrap();
                let _ = socket.next().await;
            });
            let (socket, _) = connect_async(endpoint).await.unwrap();
            let (released, release) = oneshot::channel();
            let mut client = Client::connected(socket, ChildLifetime(Some(released)));
            let mut clone = client.clone();
            if mode == "failed_setup" {
                assert!(client.open_isolated_page().await.is_err());
                assert!(client.page.is_none());
                drop(client);
                drop(clone);
            } else {
                drop(client);
                clone
                    .command("Runtime.evaluate", json!({"expression":"1"}))
                    .await
                    .unwrap();
                if mode == "close" {
                    let _ = clone.browser.shutdown.send(true);
                    assert!(clone.command("Runtime.evaluate", json!({})).await.is_err());
                }
                drop(clone);
            }
            tokio::time::timeout(BUDGET, release)
                .await
                .unwrap()
                .unwrap();
            tokio::time::timeout(BUDGET, peer).await.unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn headless_pages_use_an_isolated_context_and_refuse_missing_contexts() {
        for context in [json!({"browserContextId":"private"}), json!({})] {
            let valid = context.get("browserContextId").is_some();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("ws://{}", listener.local_addr().unwrap());
            let peer = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                let steps = if valid { 3 } else { 1 };
                for step in 0..steps {
                    let frame = socket.next().await.unwrap().unwrap();
                    let wire: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
                    assert!(wire.get("sessionId").is_none());
                    let result = match step {
                        0 => {
                            assert_eq!(wire["method"], "Target.createBrowserContext");
                            assert_eq!(wire["params"], json!({"disposeOnDetach":true}));
                            context.clone()
                        }
                        1 => {
                            assert_eq!(wire["method"], "Target.createTarget");
                            assert_eq!(
                                wire["params"],
                                json!({"url":"about:blank","browserContextId":"private"})
                            );
                            json!({"targetId":"page"})
                        }
                        _ => {
                            assert_eq!(wire["method"], "Target.attachToTarget");
                            assert_eq!(wire["params"], json!({"targetId":"page","flatten":true}));
                            json!({"sessionId":"attached"})
                        }
                    };
                    socket
                        .send(Frame::Text(
                            json!({"id":wire["id"],"result":result}).to_string().into(),
                        ))
                        .await
                        .unwrap();
                }
                let _ = socket.next().await;
            });
            let mut client = Client::test_connection(endpoint).await.unwrap();
            let result = tokio::time::timeout(BUDGET, client.open_isolated_page())
                .await
                .unwrap();
            assert_eq!(result.is_ok(), valid);
            assert_eq!(
                client.page.as_ref().map(|page| page.session.as_str()),
                valid.then_some("attached")
            );
            if let Some(page) = &client.page {
                assert_eq!(page._context.as_ref().unwrap().id, "private");
                assert_eq!(page._target, "page");
                let clone = client.clone();
                assert!(std::sync::Arc::ptr_eq(page, clone.page.as_ref().unwrap()));
            }
            let _ = client.browser.shutdown.send(true);
            peer.await.unwrap();
        }
    }

    #[tokio::test]
    async fn page_sessions_route_dialogs_and_replies_independently() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("ws://{}", listener.local_addr().unwrap());
        let (opened, opening) = oneshot::channel();
        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            for session in ["first", "second"] {
                for method in ["Target.createTarget", "Target.attachToTarget"] {
                    let request = socket.next().await.unwrap().unwrap();
                    let request: Value = serde_json::from_str(request.to_text().unwrap()).unwrap();
                    assert_eq!(request["method"], method);
                    let result = if method == "Target.createTarget" {
                        json!({"targetId":session})
                    } else {
                        json!({"sessionId":session})
                    };
                    socket
                        .send(Frame::Text(
                            json!({"id":request["id"],"result":result})
                                .to_string()
                                .into(),
                        ))
                        .await
                        .unwrap();
                }
            }
            opening.await.unwrap();
            let request = socket.next().await.unwrap().unwrap();
            let request: Value = serde_json::from_str(request.to_text().unwrap()).unwrap();
            assert_eq!(request["sessionId"], "second");
            assert_eq!(request["method"], "Runtime.evaluate");
            socket
                .send(Frame::Text(
                    json!({"sessionId":"first","method":"Page.javascriptDialogOpening",
                "params":{"type":"alert","message":"first only"}})
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
            socket
                .send(Frame::Text(
                    json!({"id":request["id"],"sessionId":"first","result":{"owner":"wrong"}})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            socket
                .send(Frame::Text(
                    json!({"id":request["id"],"sessionId":"second","result":{"owner":"second"}})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
        });
        let mut first = Client::test_connection(endpoint).await.unwrap();
        let mut second = first.clone();
        first
            .attach_isolated_page(std::sync::Arc::new(ContextOwner {
                id: "one".into(),
                releases: mpsc::unbounded_channel().0,
                release: std::sync::Mutex::new(Some(watch::channel(None).0)),
                completion: watch::channel(None).1,
            }))
            .await
            .unwrap();
        second
            .attach_isolated_page(std::sync::Arc::new(ContextOwner {
                id: "two".into(),
                releases: mpsc::unbounded_channel().0,
                release: std::sync::Mutex::new(Some(watch::channel(None).0)),
                completion: watch::channel(None).1,
            }))
            .await
            .unwrap();
        opened.send(()).unwrap();
        let surviving = second.clone();
        let pending =
            tokio::spawn(
                async move { second.command("Runtime.evaluate", json!({})).await.unwrap() },
            );
        tokio::time::timeout(BUDGET, first.wait_for_dialog())
            .await
            .unwrap();
        assert!(
            surviving.dialog().1.is_null(),
            "a peer consumed another page's dialog"
        );
        assert_eq!(pending.await.unwrap()["owner"], "second");
        peer.await.unwrap();
    }

    #[tokio::test]
    async fn main_navigation_abandons_auth_but_subframes_and_app_links_do_not() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("ws://{}", listener.local_addr().unwrap());
        let (navigate, navigation) = oneshot::channel();
        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            for wire in [
                json!({"method":"Page.frameNavigated","params":{"frame":{"id":"main"}}}),
                json!({"method":"Fetch.authRequired","params":{"requestId":"protected",
                    "authChallenge":{"origin":"https://example.test"}}}),
            ] {
                socket
                    .send(Frame::Text(wire.to_string().into()))
                    .await
                    .unwrap();
            }
            navigation.await.unwrap();
            for wire in [
                json!({"method":"Network.requestWillBeSent","params":{"type":"Document","frameId":"child"}}),
                json!({"method":"Network.requestWillBeSent","params":{"type":"Document","frameId":"main","request":{"url":"mailto:person@example.test"}}}),
                json!({"method":"Fetch.authRequired","params":{"requestId":"second",
                    "authChallenge":{"origin":"https://example.test"}}}),
            ] {
                socket
                    .send(Frame::Text(wire.to_string().into()))
                    .await
                    .unwrap();
            }
            let rejected = socket.next().await.unwrap().unwrap();
            let rejected: Value = serde_json::from_str(rejected.to_text().unwrap()).unwrap();
            assert_eq!(
                rejected["params"],
                json!({"requestId":"second",
                "authChallengeResponse":{"response":"CancelAuth"}})
            );
            socket
                .send(Frame::Text(
                    json!({"method":"Network.requestWillBeSent",
                "params":{"type":"Document","frameId":"main"}})
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
            let cancelled = tokio::time::timeout(BUDGET, socket.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let cancelled: Value = serde_json::from_str(cancelled.to_text().unwrap()).unwrap();
            assert_eq!(cancelled["method"], "Fetch.continueWithAuth");
            assert_eq!(
                cancelled["params"],
                json!({"requestId":"protected",
                "authChallengeResponse":{"response":"CancelAuth"}})
            );
            let request = socket.next().await.unwrap().unwrap();
            let request: Value = serde_json::from_str(request.to_text().unwrap()).unwrap();
            assert_eq!(request["method"], "Runtime.evaluate");
            socket
                .send(Frame::Text(
                    json!({"id":request["id"],"result":{}}).to_string().into(),
                ))
                .await
                .unwrap();
        });
        let mut client = Client::test_connection(endpoint).await.unwrap();
        tokio::time::timeout(BUDGET, client.wait_for_dialog())
            .await
            .unwrap();
        navigate.send(()).unwrap();
        tokio::time::timeout(
            BUDGET,
            client
                .dialog
                .subscribe()
                .wait_for(|state| state.1.is_null()),
        )
        .await
        .unwrap()
        .unwrap();
        client
            .command("Runtime.evaluate", json!({"expression":"1"}))
            .await
            .unwrap();
        peer.await.unwrap();
    }

    #[tokio::test]
    async fn queued_reply_cannot_answer_a_replacement_javascript_dialog() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("ws://{}", listener.local_addr().unwrap());
        let (replace, replacement) = oneshot::channel();
        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            socket
                .send(Frame::Text(
                    json!({"method":"Page.javascriptDialogOpening",
                "params":{"type":"confirm","message":"first"}})
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
            replacement.await.unwrap();
            socket
                .send(Frame::Text(
                    json!({"method":"Page.javascriptDialogOpening",
                "params":{"type":"confirm","message":"replacement"}})
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
            let reply = socket.next().await.unwrap().unwrap();
            let reply: Value = serde_json::from_str(reply.to_text().unwrap()).unwrap();
            assert_eq!(reply["method"], "Page.handleJavaScriptDialog");
            assert_eq!(reply["params"], json!({"accept":false}));
            socket
                .send(Frame::Text(
                    json!({"id":reply["id"],"result":{}}).to_string().into(),
                ))
                .await
                .unwrap();
        });
        let mut client = Client::test_connection(endpoint).await.unwrap();
        tokio::time::timeout(BUDGET, client.wait_for_dialog())
            .await
            .unwrap();
        let generation = client.dialog().0;
        replace.send(()).unwrap();
        tokio::time::timeout(
            BUDGET,
            client
                .dialog
                .subscribe()
                .wait_for(|state| state.0 != generation),
        )
        .await
        .unwrap()
        .unwrap();
        let result = tokio::time::timeout(
            BUDGET,
            client.command(
                "Page.handleJavaScriptDialog",
                json!({"accept":true,"dialogGeneration":generation}),
            ),
        )
        .await
        .unwrap();
        assert_eq!(
            result.unwrap_err().to_string(),
            "The browser dialog has changed. Read its current status before responding."
        );
        client
            .command(
                "Page.handleJavaScriptDialog",
                json!({"accept":false,"dialogGeneration":client.dialog().0}),
            )
            .await
            .unwrap();
        peer.await.unwrap();
    }

    #[tokio::test]
    async fn javascript_dialog_cancels_the_replaced_auth_challenge() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("ws://{}", listener.local_addr().unwrap());
        let (open, opened) = tokio::sync::oneshot::channel();
        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            socket.send(Message::Text(json!({"method":"Fetch.authRequired","params":{
                "requestId":"protected","authChallenge":{"origin":"https://example.test","realm":"","source":"Server"}
            }}).to_string().into())).await.unwrap();
            opened.await.unwrap();
            socket
                .send(Message::Text(
                    json!({"method":"Page.javascriptDialogOpening",
                        "params":{"type":"alert","message":"Hello","url":"https://example.test"}
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
            let cancelled = tokio::time::timeout(BUDGET, socket.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let cancelled: Value = serde_json::from_str(cancelled.to_text().unwrap()).unwrap();
            assert_eq!(cancelled["method"], "Fetch.continueWithAuth");
            assert_eq!(
                cancelled["params"],
                json!({"requestId":"protected","authChallengeResponse":{"response":"CancelAuth"}})
            );
            let reply = socket.next().await.unwrap().unwrap();
            let reply: Value = serde_json::from_str(reply.to_text().unwrap()).unwrap();
            assert_eq!(reply["method"], "Page.handleJavaScriptDialog");
            for wire in [
                json!({"id":cancelled["id"],"result":{}}),
                json!({"method":"Page.javascriptDialogClosed","params":{}}),
                json!({"id":reply["id"],"result":{}}),
            ] {
                socket
                    .send(Message::Text(wire.to_string().into()))
                    .await
                    .unwrap();
            }
        });
        let mut client = Client::test_connection(endpoint).await.unwrap();
        tokio::time::timeout(BUDGET, client.wait_for_dialog())
            .await
            .unwrap();
        assert_eq!(client.dialog().1["type"], "auth");
        let stale_reply = tokio::time::timeout(
            BUDGET,
            client.command(
                "Page.handleJavaScriptDialog",
                json!({"accept":true,"dialogGeneration":client.dialog().0}),
            ),
        )
        .await
        .expect("a stale JavaScript reply must not reach the auth challenge");
        assert_eq!(
            stale_reply.unwrap_err().to_string(),
            "The browser dialog has changed. Read its current status before responding."
        );
        assert_eq!(client.dialog().1["type"], "auth");
        open.send(()).unwrap();
        tokio::time::timeout(
            BUDGET,
            client
                .dialog
                .subscribe()
                .wait_for(|state| state.1["type"] == "alert"),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(client.dialog().1["type"], "alert");
        client
            .command(
                "Page.handleJavaScriptDialog",
                json!({"accept":true,"dialogGeneration":client.dialog().0}),
            )
            .await
            .unwrap();
        assert!(client.dialog().1.is_null());
        peer.await.unwrap();
    }
}
