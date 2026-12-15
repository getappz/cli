#[path = "../../../http-baseline/rust/app/src/native_preview/engine.rs"]
mod engine;
mod page;
mod recording;
mod relay;

use axum::{
    Json,
    body::to_bytes,
    extract::Request,
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use chromiumoxide::cdp::browser_protocol::page::{EnableParams, HandleJavaScriptDialogParams};
use engine::{BUDGET, Cdp, Operation, Result, obscura_client};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use unicode_segmentation::UnicodeSegmentation;
use uuid::Uuid;

pub(crate) const TOKEN_PREFIX: &str = "native-preview-";
pub(crate) const TOKEN_ENV: &str = "T3CODE_PREVIEW_RUN_TOKEN";
pub(crate) const RELAY_ENV: [&str; 3] = [relay::PORT_ENV, relay::SECRET_ENV, relay::GATES_ENV];
const MAX_TABS: usize = 4;
const TOOLS: &[(&str, &str)] = &[
    (
        "preview_open",
        "Open a new agent-owned Preview. Use open:false for Obscura headless or open:true for visible WebView2.",
    ),
    (
        "preview_status",
        "Report tabs in this run, or report the URL and title of one tab.",
    ),
    (
        "preview_dialog",
        "Answer a pending browser dialog from preview_status. Use promptText for prompts. Headless tabs only (open:false).",
    ),
    (
        "preview_navigate",
        "Navigate a Preview tab to an HTTP(S) URL.",
    ),
    (
        "preview_act",
        "Act on a Preview tab: click, type, press, hover, select or scroll. Target with a css= locator, or x and y for click and hover. type inserts text at once, without key events; clear:true replaces the field. select takes values, by value or label. press takes one key and modifiers. scroll takes deltaX or deltaY.",
    ),
    (
        "preview_snapshot",
        "Read a tab's accessibility snapshot. Set save:true to save a PNG to disk.",
    ),
    (
        "preview_evaluate",
        "Run JavaScript in a headless tab (open:false). Visible tabs are refused. Returns {value}, up to 64 KB, within 8 seconds. Top-level await is not supported; wrap it in an async function.",
    ),
    (
        "preview_wait_for",
        "Wait until all given conditions match: a css= locator, page text (case counts), and a URL part.",
    ),
    (
        "preview_resize",
        "Resize a headless tab (open:false): {mode:'fill'}, {mode:'freeform',width,height}, or {mode:'preset',preset,orientation}. Visible tabs are refused. Changes CSS size only, not the user agent.",
    ),
    (
        "preview_set_appearance",
        "Set prefers-color-scheme in a headless tab (open:false): 'dark', 'light', or 'system' to clear the override. Visible tabs are refused.",
    ),
    (
        "preview_recording_start",
        "Start recording a headless Preview tab. Requires FFmpeg with VP8 support.",
    ),
    (
        "preview_recording_stop",
        "Stop recording and return a local WebM attachment (max 50 MiB).",
    ),
    (
        "t3_preview_close",
        "Close a Preview tab opened by this run.",
    ),
];

pub(crate) struct Preview {
    profiles: Arc<super::preview_sessions::Sessions>,
    url: String,
    artifacts: PathBuf,
    attachments: PathBuf,
    relay: Option<relay::Relay>,
    obscura: Option<PathBuf>,
    headless_slots: Arc<tokio::sync::Semaphore>,
    runs: Mutex<HashMap<String, Arc<Run>>>,
    runtime: tokio::runtime::Handle,
}

#[derive(Default)]
struct Run {
    closed: AtomicBool,
    tabs: tokio::sync::Mutex<HashMap<String, Tab>>,
    tab_controls: Mutex<HashMap<String, Option<HeadlessControl>>>,
}

#[derive(Clone)]
struct HeadlessControl {
    client: obscura_client::Client,
    recording: Arc<tokio::sync::Mutex<Option<recording::Recording>>>,
}

impl HeadlessControl {
    fn new(client: obscura_client::Client) -> Self {
        Self {
            client,
            recording: Arc::default(),
        }
    }
}

enum Tab {
    Visible,
    Headless {
        cdp: Box<Cdp>,
        _slot: tokio::sync::OwnedSemaphorePermit,
    },
}

pub(crate) struct Credential {
    state: Arc<Preview>,
    token: String,
}

impl Credential {
    pub(crate) fn configure_codex(&self, cmd: &mut std::process::Command) {
        cmd.env(TOKEN_ENV, &self.token);
        cmd.arg("-c").arg(format!(
            "mcp_servers.t3-preview={{url={},bearer_token_env_var=\"{TOKEN_ENV}\",tool_timeout_sec=35}}",
            json!(self.state.url),
        ));
    }

    pub(crate) fn codex_server(&self) -> Value {
        json!({
            "url": self.state.url,
            "http_headers": {"Authorization": format!("Bearer {}", self.token)},
            "tool_timeout_sec": 35,
        })
    }

    pub(crate) fn claude_server(&self, cmd: &mut std::process::Command) -> Value {
        cmd.env(TOKEN_ENV, &self.token);
        json!({
            "type":"http", "url":self.state.url,
            "headers":{"Authorization":format!("Bearer ${{{TOKEN_ENV}}}")}
        })
    }
}

impl Drop for Credential {
    fn drop(&mut self) {
        let Some(run) = self.state.runs.lock().unwrap().remove(&self.token) else {
            return;
        };
        run.closed.store(true, Ordering::Release);
        for (_, control) in run.tab_controls.lock().unwrap().drain() {
            if let Some(control) = control {
                control.client.close();
            }
        }
        let state = self.state.clone();
        self.state.runtime.spawn(async move {
            let mut tabs = run.tabs.lock().await;
            for (id, tab) in tabs.drain() {
                let _ = state.close(&id, tab).await;
            }
        });
    }
}

impl Preview {
    pub(super) async fn configured(
        dir: &Path,
        origin: &str,
        profiles: Arc<super::preview_sessions::Sessions>,
    ) -> Result<Option<Arc<Self>>> {
        let relay = relay::Relay::configured().await?;
        let obscura = obscura_client::configured_executable();
        if relay.is_none() && obscura.is_none() {
            return Ok(None);
        }
        Ok(Some(Arc::new(Self {
            profiles,
            url: format!("{origin}/mcp"),
            artifacts: dir.join("browser-artifacts"),
            attachments: dir.join("attachments"),
            relay,
            obscura,
            headless_slots: Arc::new(tokio::sync::Semaphore::new(8)),
            runs: Mutex::new(HashMap::new()),
            runtime: tokio::runtime::Handle::current(),
        })))
    }

    pub(crate) fn authorize(self: &Arc<Self>) -> Credential {
        let token = format!(
            "{TOKEN_PREFIX}{}{}",
            Uuid::new_v4().simple(),
            Uuid::new_v4().simple()
        );
        self.runs
            .lock()
            .unwrap()
            .insert(token.clone(), Arc::new(Run::default()));
        Credential {
            state: self.clone(),
            token,
        }
    }

    fn run(&self, token: &str) -> Option<Arc<Run>> {
        self.runs.lock().unwrap().get(token).cloned()
    }

    pub(super) async fn handle(self: &Arc<Self>, token: &str, request: Request) -> Response {
        let Some(run) = self.run(token) else {
            return StatusCode::UNAUTHORIZED.into_response();
        };
        if request.method() != Method::POST {
            return StatusCode::METHOD_NOT_ALLOWED.into_response();
        }
        if request
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            != Some("application/json")
        {
            return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
        }
        let Ok(body) = to_bytes(request.into_body(), 64 * 1024).await else {
            return StatusCode::PAYLOAD_TOO_LARGE.into_response();
        };
        let message: Value = match serde_json::from_slice(&body) {
            Ok(value) => value,
            Err(_) => return rpc_error(Value::Null, -32700, "Parse error"),
        };
        let id = message["id"].clone();
        if message["jsonrpc"] != "2.0" || !message["method"].is_string() {
            return rpc_error(id, -32600, "Invalid request");
        }
        if message.get("id").is_none() {
            return StatusCode::ACCEPTED.into_response();
        }
        let profile_status = message["method"] == "tools/call"
            && message["params"]["name"] == "preview_status";
        let mut backend = None;
        let result = match message["method"].as_str() {
            Some("initialize") => json!({
                "protocolVersion":"2025-06-18","capabilities":{"tools":{}},
                "serverInfo":{"name":"t3-preview","version":env!("CARGO_PKG_VERSION")}
            }),
            Some("ping") => json!({}),
            Some("tools/list") => json!({"tools":TOOLS.iter().map(|(name, description)| json!({
                "name":name,"description":description,"inputSchema":schema(name)
            })).collect::<Vec<_>>()}),
            Some("tools/call") => match {
                let state = self.clone();
                tokio::spawn(async move { state.call(&run, &message).await }).await
            } {
                Ok(Ok((mut value, used))) => {
                    if profile_status {
                        value.as_object_mut().unwrap().extend(
                            self.profiles.profile_status().as_object().unwrap().clone(),
                        );
                    }
                    backend = used;
                    json!({"structuredContent":value,"content":[{"type":"text","text":value.to_string()}]})
                }
                Ok(Err(error)) => {
                    let message: String = error.to_string().chars().take(1024).collect();
                    json!({"isError":true,"content":[{"type":"text","text":message}]})
                }
                Err(_) => return rpc_error(id, -32603, "Internal error"),
            },
            _ => return rpc_error(id, -32601, "Method not found"),
        };
        let mut response = Json(json!({"jsonrpc":"2.0","id":id,"result":result})).into_response();
        if let Some(backend) = backend {
            response.headers_mut().insert(
                "x-t3-preview-backend",
                header::HeaderValue::from_static(backend),
            );
        }
        response
    }

    async fn call(
        self: &Arc<Self>,
        run: &Run,
        message: &Value,
    ) -> Result<(Value, Option<&'static str>)> {
        let empty = json!({});
        let args = message["params"].get("arguments").unwrap_or(&empty);
        let tool = message["params"]["name"].as_str().unwrap_or("");
        if run.closed.load(Ordering::Acquire) {
            return Err("This provider run ended.".into());
        }
        let recording_tool = matches!(tool, "preview_recording_start" | "preview_recording_stop");
        if recording_tool || matches!(tool, "preview_status" | "preview_dialog") {
            let control = {
                let controls = run.tab_controls.lock().unwrap();
                match args.get("tabId") {
                    Some(Value::String(id)) => controls.get_key_value(id),
                    None if (recording_tool || tool == "preview_dialog") && controls.len() == 1 => {
                        controls.iter().next()
                    }
                    _ => None,
                }
                .and_then(|(id, client)| Some((id.clone(), client.clone()?)))
            };
            if recording_tool {
                let (id, control) = control.ok_or("Choose a headless Preview tab to record.")?;
                let mut recording = control.recording.lock().await;
                let result = if tool == "preview_recording_start" {
                    if recording.is_none() {
                        *recording = Some(
                            recording::Recording::start(
                                control.client,
                                &self.attachments,
                                self.profiles.recording_frame_rate(),
                            ).await?,
                        );
                    }
                    recording.as_ref().unwrap().status(&id)
                } else {
                    recording
                        .take()
                        .ok_or("No recording is active for this tab.")?
                        .finish(&id, &self.attachments)
                        .await?
                };
                return Ok((result, Some("obscura")));
            }
            if let Some((id, control)) = control {
                let mut cdp = Cdp::Obscura(control.client);
                let value = tokio::time::timeout(BUDGET, async {
                    if tool == "preview_dialog" {
                        resolve_dialog(&mut cdp, args).await?;
                    }
                    status(&id, &mut cdp, false).await
                })
                .await??;
                return Ok((value, Some("obscura")));
            }
        }
        if tool == "t3_preview_close"
            && let Some(id) = args["tabId"].as_str()
            && let Some(Some(control)) = run.tab_controls.lock().unwrap().get(id)
        {
            control.client.close();
        }
        let mut tabs = run.tabs.lock().await;
        if run.closed.load(Ordering::Acquire) {
            return Err("This provider run ended.".into());
        }
        if (tool == "preview_open" || (tool == "preview_status" && args["tabId"].is_null()))
            && let Some(relay) = &self.relay
        {
            let visible: Vec<_> = tabs
                .iter()
                .filter_map(|(id, tab)| matches!(tab, Tab::Visible).then_some(id.clone()))
                .collect();
            for id in visible {
                if matches!(relay.exists(&id).await, Ok(false)) {
                    tabs.remove(&id);
                    run.tab_controls.lock().unwrap().remove(&id);
                }
            }
        }
        if tool == "preview_open" {
            if tabs.len() >= MAX_TABS {
                return Err("Close a Preview tab before opening another.".into());
            }
            let id = Uuid::new_v4().simple().to_string();
            let (mut tab, value) = self.open(&id, args).await?;
            let control = if let Tab::Headless { cdp, .. } = &mut tab
                && let Cdp::Obscura(client) = cdp.as_mut()
            {
                let control = HeadlessControl::new(client.clone());
                client.resume_on_dialog = true;
                Some(control)
            } else {
                None
            };
            {
                let mut controls = run.tab_controls.lock().unwrap();
                if run.closed.load(Ordering::Acquire) {
                    return Err("This provider run ended.".into());
                }
                controls.insert(id.clone(), control);
            }
            let backend = tab.backend();
            tabs.insert(id, tab);
            return Ok((value, Some(backend)));
        }
        if tool == "preview_status" && args["tabId"].is_null() {
            let tabs: Vec<_> = tabs
                .iter()
                .map(|(id, tab)| {
                    json!({
                        "tabId":id,"url":null,"owner":"agent","ownedByCaller":true,
                        "visible":matches!(tab, Tab::Visible),
                    })
                })
                .collect();
            return Ok((
                json!({
                    "available":true,"visible":false,"tabId":null,"url":null,"title":null,"loading":false,"tabs":tabs
                }),
                None,
            ));
        }
        let id = match args.get("tabId") {
            None if tool == "preview_dialog" && tabs.len() == 1 => {
                tabs.keys().next().unwrap().clone()
            }
            Some(Value::String(id)) => id.clone(),
            _ => return Err("Supply a Preview tabId.".into()),
        };
        let id = id.as_str();
        let tab = tabs
            .get_mut(id)
            .ok_or("This run does not own that Preview tab.")?;
        let backend = tab.backend();
        let shown = matches!(tab, Tab::Visible);
        if tool == "t3_preview_close" {
            run.tab_controls.lock().unwrap().remove(id);
            let tab = tabs.remove(id).unwrap();
            self.close(id, tab).await?;
            return Ok((json!({"tabId":id,"closed":true}), Some(backend)));
        }
        // Scripts stay out of visible windows, and emulation there would end with this call's
        // connection.
        if shown
            && matches!(
                tool,
                "preview_evaluate" | "preview_resize" | "preview_set_appearance" | "preview_dialog"
            )
        {
            return Err(
                format!("{tool} runs in headless tabs only. Open one with open:false.").into(),
            );
        }
        let mut visible;
        let cdp = match tab {
            Tab::Headless { cdp, .. } => cdp.as_mut(),
            Tab::Visible => {
                visible = self
                    .relay
                    .as_ref()
                    .ok_or("WebView2 Preview is unavailable.")?
                    .attach(id)
                    .await?;
                &mut visible
            }
        };
        if !matches!(tool, "preview_dialog" | "preview_status") && cdp.has_dialog() {
            return Err(engine::DIALOG_PENDING.into());
        }
        // These bound their own run time.
        if tool == "preview_evaluate" {
            return Ok((page::evaluate(cdp, args).await?, Some(backend)));
        }
        if tool == "preview_wait_for" {
            return Ok((page::wait_for(cdp, id, args).await?, Some(backend)));
        }
        let value = tokio::time::timeout(BUDGET, async {
            match tool {
                "preview_act" if args["action"] != "click" => return page::act(cdp, args).await,
                "preview_dialog" => {
                    resolve_dialog(cdp, args).await?;
                    return status(id, cdp, shown).await;
                }
                "preview_status" => return status(id, cdp, shown).await,
                "preview_resize" => return page::resize(cdp, id, args).await,
                "preview_set_appearance" => return page::set_appearance(cdp, id, args).await,
                _ => {}
            }
            let operation = engine::operation(message)
                .ok_or("Unsupported native Preview operation or arguments.")?;
            let value = engine::operate(cdp, &operation, &self.artifacts).await;
            if matches!(operation, Operation::Navigate { .. }) && cdp.has_dialog() {
                return status(id, cdp, shown).await;
            }
            let value = value?.ok_or("Native Preview cannot snapshot this document.")?;
            if matches!(operation, Operation::Navigate { .. }) {
                return status(id, cdp, shown).await;
            }
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(value)
        })
        .await??;
        Ok((value, Some(backend)))
    }

    async fn open(self: &Arc<Self>, id: &str, args: &Value) -> Result<(Tab, Value)> {
        let args_map = args.as_object().ok_or("Supply Preview open arguments.")?;
        if args_map.keys().any(|key| {
            !matches!(
                key.as_str(),
                "open" | "reuseExistingTab" | "url" | "profileId"
            )
        }) || args
            .get("reuseExistingTab")
            .is_some_and(|value| value != false)
        {
            return Err("Native Preview opens new tabs only.".into());
        }
        let requested = args
            .get("profileId")
            .map(|value| value.as_str().ok_or("profileId must be a string."))
            .transpose()?;
        let profile = self.profiles.resolve_open_profile(requested)?;
        // Each native tab owns a fresh browser; persistent context storage is not available yet.
        if profile.as_deref().is_some_and(|id| id != "incognito") {
            return Err("Persistent browser profiles are not supported by native Preview yet. Use profileId: incognito.".into());
        }
        let url = match args.get("url") {
            None => None,
            Some(value) if engine::safe_url(value) => Some(
                value
                    .as_str()
                    .filter(|s| s.len() <= 2048 && s.trim() == *s)
                    .ok_or("Invalid Preview URL.")?,
            ),
            _ => return Err("Use an HTTP(S) Preview URL.".into()),
        };
        let shown = match args.get("open") {
            Some(Value::Bool(shown)) => *shown,
            None => self.relay.is_some(),
            _ => return Err("open must be a boolean.".into()),
        };
        if shown && profile.is_some() {
            return Err("Profile selection is not supported by visible native Preview yet. Use open:false with profileId: incognito.".into());
        }
        match shown {
            true => {
                let relay = self
                    .relay
                    .as_ref()
                    .ok_or("Visible Preview requires the Tauri WebView2 relay.")?;
                relay.command(json!({"type":"open","tabId":id})).await?;
                let setup = async {
                    let mut cdp = relay.attach(id).await?;
                    self.initial_status(id, &mut cdp, url, shown).await
                };
                let value = tokio::time::timeout(Duration::from_secs(20), setup)
                    .await
                    .map_err(Into::into)
                    .and_then(|value| value);
                if value.is_err() {
                    let _ = self.close(id, Tab::Visible).await;
                }
                Ok((Tab::Visible, value?))
            }
            false => {
                let executable = self
                    .obscura
                    .as_ref()
                    .ok_or("Install the native Obscura executable to use headless Preview.")?;
                let slot = self
                    .headless_slots
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| "Headless Preview is full.")?;
                if crate::auto_router::SystemResources::sample(
                    crate::provider_jobs::active_turn_count(),
                )
                .pressure
                    == crate::auto_router::SystemPressure::Critical
                {
                    return Err("System memory or CPU load is critical; Headless Preview is temporarily paused.".into());
                }
                let (cdp, value) = tokio::time::timeout(Duration::from_secs(20), async {
                    let mut cdp = Cdp::Obscura(
                        obscura_client::Client::start(executable, |mut command| {
                            let mut child = crate::provider_run::Tree::new(&mut command)?;
                            Ok(move || child.try_wait())
                        })
                        .await?,
                    );
                    let value = self.initial_status(id, &mut cdp, url, shown).await?;
                    Ok::<_, Box<dyn std::error::Error + Send + Sync>>((cdp, value))
                })
                .await??;
                Ok((
                    Tab::Headless {
                        cdp: Box::new(cdp),
                        _slot: slot,
                    },
                    value,
                ))
            }
        }
    }

    async fn initial_status(
        &self,
        id: &str,
        cdp: &mut Cdp,
        url: Option<&str>,
        shown: bool,
    ) -> Result<Value> {
        if !shown {
            engine::execute(cdp, EnableParams::default()).await?;
            if let Cdp::Obscura(client) = cdp {
                client
                    .command("Fetch.enable", json!({"handleAuthRequests":true}))
                    .await?;
            }
        }
        if let Some(url) = url {
            let navigation = engine::operate(
                cdp,
                &Operation::Navigate {
                    url,
                    dom_ready: false,
                },
                &self.artifacts,
            )
            .await;
            if !cdp.has_dialog() {
                navigation?;
            }
        }
        status(id, cdp, shown).await
    }

    async fn close(&self, id: &str, tab: Tab) -> Result<()> {
        if let Tab::Visible = tab {
            self.relay
                .as_ref()
                .ok_or("WebView2 Preview is unavailable.")?
                .command(json!({"type":"close","tabId":id}))
                .await?;
        }
        Ok(())
    }
}

impl Tab {
    fn backend(&self) -> &'static str {
        match self {
            Self::Visible => "chromiumoxide",
            Self::Headless { .. } => "obscura",
        }
    }
}

async fn resolve_dialog(cdp: &mut Cdp, args: &Value) -> Result<()> {
    let accept = args["accept"]
        .as_bool()
        .ok_or("accept must be a boolean.")?;
    let prompt_text = args
        .get("promptText")
        .map(|value| value.as_str().ok_or("promptText must be a string."))
        .transpose()?;
    let Cdp::Obscura(client) = cdp else {
        return Err("No dialog is pending.".into());
    };
    let (generation, dialog) = client.dialog();
    if dialog.is_null() {
        return Err("No dialog is pending.".into());
    }
    if args.get("authChallengeId") != dialog.get("authChallengeId") {
        return Err(
            "The browser dialog has changed. Read its current status before responding.".into(),
        );
    }
    if dialog["type"] == "auth" {
        let mut response = json!({"response":"CancelAuth"});
        if accept {
            let credential = |key: &str| -> Result<&str> {
                args.get(key)
                    .map(|value| {
                        value
                            .as_str()
                            .ok_or_else(|| format!("{key} must be a string.").into())
                    })
                    .unwrap_or(Ok(""))
            };
            response = json!({"response":"ProvideCredentials",
                "username":credential("username")?,"password":credential("password")?});
        }
        client
            .command(
                "Fetch.continueWithAuth",
                json!({"requestId":dialog["requestId"],"authChallengeId":dialog["authChallengeId"],
            "authChallengeResponse":response}),
            )
            .await?;
        return Ok(());
    }
    let mut params = serde_json::to_value(HandleJavaScriptDialogParams {
        accept,
        prompt_text: prompt_text.filter(|_| accept).map(str::to_owned),
    })?;
    params["dialogGeneration"] = json!(generation);
    client
        .command("Page.handleJavaScriptDialog", params)
        .await?;
    client.clear_dialog(generation);
    Ok(())
}

fn dialog_text(value: &Value) -> &str {
    let text = value.as_str().unwrap_or_default();
    let mut remaining = 4000usize;
    for (offset, grapheme) in text.grapheme_indices(true) {
        match remaining.checked_sub(grapheme.encode_utf16().count()) {
            Some(count) => remaining = count,
            None => return &text[..offset],
        }
    }
    text
}

async fn status(id: &str, cdp: &mut Cdp, shown: bool) -> Result<Value> {
    let page = if !cdp.has_dialog() {
        engine::evaluate(
            cdp,
            "({url:location.href,title:document.title,loading:document.readyState!=='complete'})",
        )
        .await
    } else {
        Ok(Value::Null)
    };
    let pending = cdp.dialog().filter(|dialog| !dialog.is_null());
    let (page, mut dialog) = if let Some(pending) = pending {
        (
            json!({"url":pending["url"],"loading":false}),
            json!({"type":pending["type"],"message":dialog_text(&pending["message"]),
                "defaultValue":dialog_text(&pending["defaultPrompt"]),
                "authChallengeId":pending["authChallengeId"]}),
        )
    } else {
        (page?, Value::Null)
    };
    if dialog["authChallengeId"].is_null() {
        if let Some(dialog) = dialog.as_object_mut() {
            dialog.remove("authChallengeId");
        }
    }
    Ok(
        json!({"available":true,"visible":shown,"tabId":id,"url":page["url"],"title":page["title"],
        "loading":page["loading"],"dialog":dialog,"control":{"owner":"agent","ownedByCaller":true,"generation":1}}),
    )
}

fn rpc_error(id: Value, code: i32, message: &str) -> Response {
    Json(json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})).into_response()
}

fn schema(tool: &str) -> Value {
    let tab = json!({"type":"string"});
    let string = json!({"type":"string"});
    let boolean = json!({"type":"boolean"});
    let (properties, required) = match tool {
        "preview_open" => (
            json!({"url":string,"open":boolean,"profileId":string,"reuseExistingTab":{"const":false}}),
            vec![],
        ),
        "preview_status" | "preview_recording_start" | "preview_recording_stop" => {
            (json!({"tabId":tab}), vec![])
        }
        "preview_dialog" => (
            json!({"tabId":tab,"accept":boolean,"promptText":string,"authChallengeId":string,"username":string,"password":string}),
            vec!["accept"],
        ),
        "preview_navigate" => (
            json!({"tabId":tab,"url":string,
            "readiness":{"enum":["load","domContentLoaded"]}}),
            vec!["tabId", "url"],
        ),
        "preview_act" => (
            json!({"tabId":tab,"action":{"enum":["click","type","press","hover","select","scroll"]},
            "x":{"type":"number"},"y":{"type":"number"},"locator":string,"selector":string,
            "button":{"enum":["left","middle","right"]},"clickCount":{"type":"integer","minimum":1,"maximum":3},
            "text":string,"clear":boolean,"key":string,
            "modifiers":{"type":"array","items":{"enum":["Alt","Control","Meta","Shift"]}},
            "values":{"type":"array","items":{"type":"string"},"maxItems":100},
            "deltaX":{"type":"number"},"deltaY":{"type":"number"},"timeoutMs":{"type":"integer"}}),
            vec!["tabId", "action"],
        ),
        "preview_snapshot" => (
            json!({"tabId":tab,"save":boolean,"includeImage":{"const":false}}),
            vec!["tabId"],
        ),
        "preview_evaluate" => (
            json!({"tabId":tab,"expression":string,"awaitPromise":boolean}),
            vec!["tabId", "expression"],
        ),
        "preview_resize" => (
            json!({"tabId":tab,"mode":{"enum":["fill","freeform","preset"]},"preset":string,
            "width":{"type":"integer"},"height":{"type":"integer"},
            "orientation":{"enum":["portrait","landscape"]},"timeoutMs":{"type":"integer"}}),
            vec!["tabId", "mode"],
        ),
        "preview_set_appearance" => (
            json!({"tabId":tab,"colorScheme":{"enum":["system","light","dark"]}}),
            vec!["tabId", "colorScheme"],
        ),
        "preview_wait_for" => (
            json!({"tabId":tab,"locator":string,"selector":string,"text":string,"urlIncludes":string,
            "timeoutMs":{"type":"integer","minimum":1,"maximum":page::MAX_WAIT_MS}}),
            vec!["tabId"],
        ),
        _ => (json!({"tabId":tab}), vec!["tabId"]),
    };
    json!({"type":"object","properties":properties,"required":required,"additionalProperties":false})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headless_state() -> Arc<Preview> {
        Arc::new(Preview {
            profiles: Arc::default(),
            url: "http://127.0.0.1/mcp".into(),
            // Only `save:true` writes here.
            artifacts: PathBuf::new(),
            attachments: PathBuf::new(),
            relay: None,
            obscura: obscura_client::configured_executable(),
            headless_slots: Arc::new(tokio::sync::Semaphore::new(1)),
            runs: Mutex::default(),
            runtime: tokio::runtime::Handle::current(),
        })
    }

    #[tokio::test]
    async fn open_validates_profiles_before_launching_a_browser() {
        let state = headless_state();
        for (args, expected) in [
            (
                json!({"open":true,"profileId":"incognito"}),
                "Profile selection is not supported by visible native Preview",
            ),
            (
                json!({"open":false,"profileId":"Personal"}),
                "No browser profile is named",
            ),
            (
                json!({"open":false,"profileId":42}),
                "profileId must be a string",
            ),
            (
                json!({"open":false,"profileId":"DEFAULT"}),
                "Persistent browser profiles are not supported",
            ),
        ] {
            let error = state.open("test", &args).await.err().unwrap().to_string();
            assert!(error.contains(expected), "{error}");
        }
        let dir = tempfile::tempdir().unwrap();
        let reporter = state.profiles.reporter();
        reporter.report(dir.path(), &json!({
            "profiles":[{"id":"work","name":"Work","kind":"persistent"}],
            "defaultProfileId":"work"
        })).unwrap();
        let error = state.open("test", &json!({"open":false})).await.err().unwrap().to_string();
        assert!(error.contains("Persistent browser profiles are not supported"), "{error}");
    }

    #[tokio::test]
    async fn status_exposes_the_connected_clients_profile_catalog() {
        let state = headless_state();
        let credential = state.authorize();
        let dir = tempfile::tempdir().unwrap();
        let reporter = state.profiles.reporter();
        reporter.report(dir.path(), &json!({
            "profiles":[{"id":"work","name":"Work","kind":"persistent"}],
            "defaultProfileId":"work","recordingFrameRate":60
        })).unwrap();
        let response = state.handle(&credential.token, Request::builder()
            .method("POST").header(header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(request("preview_status", json!({})).to_string())).unwrap()
        ).await;
        let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        let response: Value = serde_json::from_slice(&body).unwrap();
        let status = &response["result"]["structuredContent"];
        assert_eq!(status["defaultProfileId"], "work");
        assert_eq!(status["profiles"][2], json!({"id":"work","name":"Work"}));
        assert_eq!(response["result"]["content"][0]["text"], status.to_string());
    }

    fn request(name: &str, arguments: Value) -> Value {
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":name,"arguments":arguments}})
    }

    #[tokio::test]
    async fn http_auth_challenges_validate_replies_and_allow_rechallenge() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("ws://{}", listener.local_addr().unwrap());
        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let navigation = socket.next().await.unwrap().unwrap();
            let navigation: Value = serde_json::from_str(navigation.to_text().unwrap()).unwrap();
            assert_eq!(navigation["method"], "Page.navigate");
            socket
                .send(Message::Text(
                    json!({"method":"Fetch.requestPaused","params":{"requestId":"paused"}})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            let continued = socket.next().await.unwrap().unwrap();
            let continued: Value = serde_json::from_str(continued.to_text().unwrap()).unwrap();
            assert_eq!(continued["method"], "Fetch.continueRequest");
            assert_eq!(continued["params"], json!({"requestId":"paused"}));
            for (request_id, expected) in [
                (
                    "first",
                    json!({"response":"ProvideCredentials","username":"user","password":"secret"}),
                ),
                ("first", json!({"response":"CancelAuth"})),
            ] {
                socket.send(Message::Text(json!({"method":"Fetch.authRequired","params":{
                    "requestId":request_id,"authChallenge":{"origin":"https://example.test","realm":"Restricted","source":"Server"}
                }}).to_string().into())).await.unwrap();
                let reply = socket.next().await.unwrap().unwrap();
                let reply: Value = serde_json::from_str(reply.to_text().unwrap()).unwrap();
                assert_eq!(reply["method"], "Fetch.continueWithAuth");
                assert_eq!(
                    reply["params"],
                    json!({"requestId":request_id,"authChallengeResponse":expected})
                );
                socket
                    .send(Message::Text(
                        json!({"id":reply["id"],"result":{}}).to_string().into(),
                    ))
                    .await
                    .unwrap();
            }
        });
        let client = obscura_client::Client::test_connection(endpoint)
            .await
            .unwrap();
        let mut navigator = client.clone();
        navigator.resume_on_dialog = true;
        let navigation = tokio::spawn(async move {
            navigator
                .command("Page.navigate", json!({"url":"https://example.test"}))
                .await
        });
        tokio::time::timeout(BUDGET, client.wait_for_dialog())
            .await
            .unwrap();
        let mut cdp = Cdp::Obscura(client.clone());
        let pending = status("tab", &mut cdp, false).await.unwrap();
        assert_eq!(pending["dialog"]["type"], "auth");
        assert_eq!(
            pending["dialog"]["message"],
            "https://example.test asks you to sign in. It says: Restricted"
        );
        assert!(!pending.to_string().contains("requestId"));
        let challenge = pending["dialog"]["authChallengeId"].clone();
        assert!(
            resolve_dialog(&mut cdp, &json!({"accept":false,"authChallengeId":"stale"}))
                .await
                .is_err()
        );
        assert!(
            resolve_dialog(
                &mut cdp,
                &json!({"accept":true,"authChallengeId":challenge,"password":7})
            )
            .await
            .is_err()
        );
        resolve_dialog(&mut cdp, &json!({"accept":true,"authChallengeId":challenge,"username":"user","password":"secret"})).await.unwrap();
        tokio::time::timeout(BUDGET, client.wait_for_dialog())
            .await
            .unwrap();
        let repeated = status("tab", &mut cdp, false).await.unwrap();
        assert_ne!(repeated["dialog"]["authChallengeId"], challenge);
        assert!(!repeated.to_string().contains("secret"));
        resolve_dialog(
            &mut cdp,
            &json!({"accept":false,"authChallengeId":repeated["dialog"]["authChallengeId"]}),
        )
        .await
        .unwrap();
        assert!(client.dialog().1.is_null());
        assert!(navigation.await.unwrap().is_err());
        peer.await.unwrap();
    }

    #[tokio::test]
    async fn reports_a_pending_dialog_and_resumes_the_original_evaluation() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("ws://{}", listener.local_addr().unwrap());
        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let evaluation = socket.next().await.unwrap().unwrap();
            let evaluation: Value = serde_json::from_str(evaluation.to_text().unwrap()).unwrap();
            assert_eq!(evaluation["method"], "Runtime.evaluate");
            socket
                .send(Message::Text(
                    json!({
                        "method":"Page.javascriptDialogOpening",
                        "params":{"url":"http://localhost:5173/","type":"prompt",
                            "message":format!("Delete row?{}😀", " ".repeat(3988)),
                    "defaultPrompt":format!("Delete row?{}🇺🇸", " ".repeat(3987)),
                    "hasBrowserHandler":true}
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
            let response = socket.next().await.unwrap().unwrap();
            let response: Value = serde_json::from_str(response.to_text().unwrap()).unwrap();
            assert_eq!(response["method"], "Page.handleJavaScriptDialog");
            assert_eq!(
                response["params"],
                json!({"accept":true,"promptText":"yes"})
            );
            for data in [
                json!({"method":"Page.javascriptDialogClosed","params":{"result":true,"userInput":"yes"}}),
                json!({"id":evaluation["id"],"result":{"result":{"type":"string","value":"yes"}}}),
                json!({"id":response["id"],"result":{}}),
            ] {
                socket
                    .send(Message::Text(data.to_string().into()))
                    .await
                    .unwrap();
            }
            let status = socket.next().await.unwrap().unwrap();
            let status: Value = serde_json::from_str(status.to_text().unwrap()).unwrap();
            socket
                .send(Message::Text(
                    json!({"id":status["id"],"result":{"result":{
                        "type":"object","value":{"url":"http://localhost:5173/","title":"","loading":false}
                    }}})
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
        });

        let client = obscura_client::Client::test_connection(endpoint)
            .await
            .unwrap();
        let run = Arc::new(Run::default());
        run.tab_controls
            .lock()
            .unwrap()
            .insert("tab".into(), Some(HeadlessControl::new(client.clone())));
        let mut action_client = client.clone();
        action_client.resume_on_dialog = true;
        let state = headless_state();
        run.tabs.lock().await.insert(
            "tab".into(),
            Tab::Headless {
                cdp: Box::new(Cdp::Obscura(action_client)),
                _slot: state.headless_slots.clone().try_acquire_owned().unwrap(),
            },
        );
        let action = tokio::spawn({
            let run = run.clone();
            let state = state.clone();
            async move {
                state
                    .call(
                        &run,
                        &request(
                            "preview_evaluate",
                            json!({
                                "tabId":"tab", "expression":"prompt('Delete row?', 'no')"
                            }),
                        ),
                    )
                    .await
                    .unwrap()
                    .0
            }
        });
        tokio::time::timeout(BUDGET, client.wait_for_dialog())
            .await
            .unwrap();
        let mut cdp = Cdp::Obscura(client);
        let pending = state
            .call(&run, &request("preview_status", json!({"tabId":"tab"})))
            .await
            .unwrap()
            .0;
        assert_eq!(pending["title"], Value::Null);
        assert_eq!(
            pending["dialog"],
            json!({
                "type":"prompt",
                "message":format!("Delete row?{}", " ".repeat(3988)),
                "defaultValue":format!("Delete row?{}", " ".repeat(3987))
            })
        );
        assert_eq!(
            resolve_dialog(&mut cdp, &json!({"accept":false,"authChallengeId":"stale"}))
                .await
                .unwrap_err()
                .to_string(),
            "The browser dialog has changed. Read its current status before responding."
        );
        let answer = request(
            "preview_dialog",
            json!({"tabId":"tab","accept":true,"promptText":"yes"}),
        );
        let reply = state.call(&run, &answer);
        let (reply, action) = tokio::join!(reply, action);
        assert!(reply.unwrap().0["dialog"].is_null());
        assert_eq!(action.unwrap(), json!({"value":"yes"}));
        assert!(!cdp.has_dialog());
        assert_eq!(
            resolve_dialog(&mut cdp, &json!({"accept":false}))
                .await
                .unwrap_err()
                .to_string(),
            "No dialog is pending."
        );
        peer.await.unwrap();
    }

    #[tokio::test]
    async fn headless_recording_saves_a_claimable_video() {
        use base64::{Engine, engine::general_purpose::STANDARD};
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let Some(encoder_path) = recording::encoder_path() else {
            return;
        };
        let jpeg = tokio::process::Command::new(encoder_path)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=red:size=32x32",
                "-frames:v",
                "1",
                "-c:v",
                "mjpeg",
                "-f",
                "mjpeg",
                "pipe:1",
            ])
            .output()
            .await
            .unwrap();
        assert!(jpeg.status.success());
        let jpeg = STANDARD.encode(jpeg.stdout);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("ws://{}", listener.local_addr().unwrap());
        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(Message::Text(message))) = socket.next().await {
                let request: Value = serde_json::from_str(&message).unwrap();
                assert_eq!(request["method"], "Page.captureScreenshot");
                let reply = json!({"id":request["id"],"result":{"data":jpeg}});
                socket
                    .send(Message::Text(reply.to_string().into()))
                    .await
                    .unwrap();
            }
        });

        let temporary = tempfile::tempdir().unwrap();
        let mut preview = headless_state();
        Arc::get_mut(&mut preview).unwrap().attachments = temporary.path().join("attachments");
        let run = Run::default();
        let client = obscura_client::Client::test_connection(endpoint)
            .await
            .unwrap();
        run.tab_controls
            .lock()
            .unwrap()
            .insert("tab".into(), Some(HeadlessControl::new(client)));
        let start = request("preview_recording_start", json!({"tabId":"tab"}));
        let first = preview.call(&run, &start).await.unwrap().0;
        assert_eq!(first["recording"], true);
        assert_eq!(first["maxSizeBytes"], 50 * 1024 * 1024);
        assert_eq!(preview.call(&run, &start).await.unwrap().0, first);
        let stop = request("preview_recording_stop", json!({"tabId":"tab"}));
        let artifact = preview.call(&run, &stop).await.unwrap().0;
        assert_eq!(artifact["mimeType"], "video/webm");
        let data = tokio::fs::read(artifact["path"].as_str().unwrap())
            .await
            .unwrap();
        assert_eq!(artifact["sizeBytes"], data.len());
        assert!(data.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]));
        assert_eq!(
            super::super::attachments::pending_upload_problem(
                temporary.path(),
                &json!({
                    "id":artifact["id"],"type":"file","name":"recording.webm",
                    "mimeType":artifact["mimeType"],"sizeBytes":artifact["sizeBytes"],
                })
            ),
            None,
        );
        assert_eq!(
            preview.call(&run, &stop).await.unwrap_err().to_string(),
            "No recording is active for this tab."
        );
        drop(run);
        peer.await.unwrap();
    }

    #[tokio::test]
    #[ignore = "needs T3_OBSCURA_EXE and T3_OBSCURA_ALLOW_PRIVATE_NETWORK=1"]
    async fn headless_tabs_run_page_tools() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let page = "<title>Fixture</title><p>Ready</p><script>setTimeout(() => \
            document.body.insertAdjacentHTML('beforeend','<b id=late>Arrived</b>'), 700)</script>";
        tokio::spawn(
            axum::serve(
                listener,
                axum::Router::new().fallback(move || async move { axum::response::Html(page) }),
            )
            .into_future(),
        );
        let state = headless_state();
        let credential = state.authorize();
        let run = state.run(&credential.token).unwrap();
        let tool = async |name: &str, arguments: Value| {
            state
                .call(&run, &request(name, arguments))
                .await
                .map(|(value, _)| value)
                .map_err(|error| error.to_string())
        };
        let opened = tool("preview_open", json!({"url":url,"open":false}))
            .await
            .unwrap();
        let id = opened["tabId"].as_str().unwrap().to_owned();
        let eval = async |expression: &str| {
            tool(
                "preview_evaluate",
                json!({"tabId":id,"expression":expression}),
            )
            .await
        };

        let waited =
            json!({"tabId":id,"locator":"css=#late","text":"Arrived","urlIncludes":"127.0.0.1"});
        assert_eq!(
            tool("preview_wait_for", waited).await.unwrap(),
            json!({"tabId":id})
        );
        assert_eq!(
            eval("({title:document.title,n:[1,null]})").await.unwrap(),
            json!({"value":{"title":"Fixture","n":[1,null]}})
        );
        assert_eq!(eval("undefined").await.unwrap(), json!({"value":null}));
        assert_eq!(
            eval("new Promise(done => setTimeout(() => done(7), 100))")
                .await
                .unwrap(),
            json!({"value":7})
        );
        assert!(
            eval("throw new Error('boom')")
                .await
                .unwrap_err()
                .contains("boom")
        );
        assert!(
            eval("'x'.repeat(64000)")
                .await
                .unwrap_err()
                .contains("limit is 64000")
        );
        assert_eq!(
            eval("new Promise(() => {})").await.unwrap_err(),
            "Evaluation did not finish within 8 seconds."
        );
        assert!(eval("while (true) {}").await.is_err());
        assert_eq!(eval("1 + 1").await.unwrap(), json!({"value":2}));
        assert_eq!(
            tool(
                "preview_wait_for",
                json!({"tabId":id,"text":"never","timeoutMs":300})
            )
            .await
            .unwrap_err(),
            "Waited 300ms without every condition holding."
        );

        let resize = async |mut arguments: Value| {
            arguments["tabId"] = json!(id);
            tool("preview_resize", arguments).await.unwrap()
        };
        let phone = resize(json!({"mode":"preset","preset":"iphone-12-pro"})).await;
        assert_eq!(
            phone["setting"],
            json!({"_tag":"preset","width":390,"height":844,"presetId":"iphone-12-pro"})
        );
        assert_eq!(phone["viewport"], json!({"width":390,"height":844}));
        let turned =
            resize(json!({"mode":"preset","preset":"iphone-12-pro","orientation":"landscape"}))
                .await;
        assert_eq!(turned["viewport"], json!({"width":844,"height":390}));
        let free = resize(json!({"mode":"freeform","width":500,"height":600})).await;
        assert_eq!(free["viewport"], json!({"width":500,"height":600}));
        let filled = resize(json!({"mode":"fill"})).await;
        assert_eq!(filled["viewport"], json!({"width":1280,"height":720}));

        let dark = "matchMedia('(prefers-color-scheme: dark)').matches";
        for (scheme, matches) in [("dark", true), ("system", false), ("dark", true)] {
            tool(
                "preview_set_appearance",
                json!({"tabId":id,"colorScheme":scheme}),
            )
            .await
            .unwrap();
            assert_eq!(
                eval(dark).await.unwrap(),
                json!({"value":matches}),
                "{scheme}"
            );
        }
        // Both settings belong to the tab, so a new page keeps them.
        resize(json!({"mode":"freeform","width":500,"height":600})).await;
        tool("preview_navigate", json!({"tabId":id,"url":url}))
            .await
            .unwrap();
        assert_eq!(eval(dark).await.unwrap(), json!({"value":true}));
        assert_eq!(eval("innerWidth").await.unwrap(), json!({"value":500}));
    }

    #[tokio::test]
    #[ignore = "needs T3_OBSCURA_EXE and T3_OBSCURA_ALLOW_PRIVATE_NETWORK=1"]
    async fn headless_tabs_type_press_hover_select_and_scroll() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let page = r#"<title>Form</title><form action="/sent"><input id=who value=old>
            <label id=day>Day<input type=date></label><input id=off disabled></form>
            <textarea id=note></textarea><div contenteditable id=rich>old</div>
            <select id=pick><option value=a>Apple</option><option value=b>Banana</option></select>
            <div id=over style="width:80px;height:30px" onmouseover="this.textContent='over'">no</div>
            <div id=box style="height:40px;overflow:auto"><div style="height:400px"></div></div>
            <div style="height:3000px"></div>
            <script>window.log=[];for(const t of ['keydown','input','change'])
            document.addEventListener(t,e=>log.push(t+':'+(e.key??'')+(e.ctrlKey?'+ctrl':'')),true)</script>"#;
        tokio::spawn(
            axum::serve(
                listener,
                axum::Router::new()
                    .route(
                        "/sent",
                        axum::routing::get(async || axum::response::Html("<title>Sent</title>")),
                    )
                    .fallback(move || async move { axum::response::Html(page) }),
            )
            .into_future(),
        );
        let state = headless_state();
        let credential = state.authorize();
        let run = state.run(&credential.token).unwrap();
        let tool = async |name: &str, arguments: Value| {
            state
                .call(&run, &request(name, arguments))
                .await
                .map(|(value, _)| value)
                .map_err(|error| error.to_string())
        };
        let opened = tool("preview_open", json!({"url":url,"open":false}))
            .await
            .unwrap();
        let id = opened["tabId"].as_str().unwrap().to_owned();
        let act = async |mut arguments: Value| {
            arguments["tabId"] = json!(id);
            tool("preview_act", arguments).await
        };
        let read = async |expression: &str| {
            tool(
                "preview_evaluate",
                json!({"tabId":id,"expression":expression}),
            )
            .await
            .unwrap()["value"]
                .clone()
        };

        act(json!({"action":"type","locator":"css=#who","text":" more"}))
            .await
            .unwrap();
        assert!(read("who.value").await.as_str().unwrap().contains("more"));
        assert!(read("who.value").await.as_str().unwrap().contains("old"));
        act(json!({"action":"type","locator":"css=#who","text":"Ada","clear":true}))
            .await
            .unwrap();
        assert_eq!(read("document.querySelector('#who').value").await, "Ada");
        act(json!({"action":"type","locator":"css=#note","text":"one\ntwo"}))
            .await
            .unwrap();
        // No locator types into the focused field.
        act(json!({"action":"type","text":"!"})).await.unwrap();
        assert_eq!(read("note.value").await, "one\ntwo!");
        act(json!({"action":"type","locator":"css=#day","text":"2026-01-31","clear":true}))
            .await
            .unwrap();
        assert_eq!(read("day.querySelector('input').value").await, "2026-01-31");
        // Obscura drops text sent to `contenteditable`, so refusing it loses nothing.
        for target in ["css=#off", "css=#rich"] {
            assert_eq!(
                act(json!({"action":"type","locator":target,"text":"x"}))
                    .await
                    .unwrap_err(),
                "The target is not an enabled text field, so no text was typed."
            );
        }

        assert_eq!(
            act(json!({"action":"select","locator":"css=#pick","values":["Banana"]}))
                .await
                .unwrap(),
            json!({"selected":["b"]})
        );
        assert_eq!(read("pick.value").await, "b");
        assert_eq!(
            act(json!({"action":"select","locator":"css=#pick","values":["Cherry"]}))
                .await
                .unwrap_err(),
            "No option has that value or label."
        );

        act(json!({"action":"hover","locator":"css=#over"}))
            .await
            .unwrap();
        assert_eq!(read("over.textContent").await, "over");
        act(json!({"action":"scroll","deltaY":200})).await.unwrap();
        assert_eq!(read("scrollY").await, 200);
        act(json!({"action":"scroll","locator":"css=#box","deltaY":30}))
            .await
            .unwrap();
        assert_eq!(read("box.scrollTop").await, 30);

        read("log.length = 0").await;
        act(json!({"action":"press","key":"a","modifiers":["Control"]}))
            .await
            .unwrap();
        assert_eq!(read("log.join(' ')").await, "keydown:a+ctrl");
        read("document.querySelector('#who').focus()").await;
        act(json!({"action":"press","key":"Enter"})).await.unwrap();
        tool(
            "preview_wait_for",
            json!({"tabId":id,"urlIncludes":"/sent"}),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn run_credentials_isolate_tabs_and_expire_on_drop() {
        let state = Arc::new(Preview {
            profiles: Arc::default(),
            url: "http://127.0.0.1/mcp".into(),
            artifacts: PathBuf::new(),
            attachments: PathBuf::new(),
            relay: None,
            obscura: None,
            headless_slots: Arc::new(tokio::sync::Semaphore::new(0)),
            runs: Mutex::default(),
            runtime: tokio::runtime::Handle::current(),
        });
        let first = state.authorize();
        let second = state.authorize();
        let first_run = state.run(&first.token).unwrap();
        first_run
            .tabs
            .lock()
            .await
            .insert("mine".into(), Tab::Visible);
        let call = json!({"params":{"name":"t3_preview_close","arguments":{"tabId":"mine"}}});
        let second_run = state.run(&second.token).unwrap();
        let denied = state.call(&second_run, &call).await.unwrap_err();
        assert_eq!(
            denied.to_string(),
            "This run does not own that Preview tab."
        );
        assert!(first_run.tabs.lock().await.contains_key("mine"));
        let script = json!({"params":{"name":"preview_evaluate",
            "arguments":{"tabId":"mine","expression":"1"}}});
        assert_eq!(
            state
                .call(&first_run, &script)
                .await
                .unwrap_err()
                .to_string(),
            "preview_evaluate runs in headless tabs only. Open one with open:false."
        );
        for name in ["preview_resize", "preview_set_appearance"] {
            let refused = json!({"params":{"name":name,"arguments":{"tabId":"mine"}}});
            assert_eq!(
                state
                    .call(&first_run, &refused)
                    .await
                    .unwrap_err()
                    .to_string(),
                format!("{name} runs in headless tabs only. Open one with open:false.")
            );
        }
        let token = first.token.clone();
        drop(first);
        assert!(state.run(&token).is_none());
        assert_eq!(
            state.call(&first_run, &call).await.unwrap_err().to_string(),
            "This provider run ended."
        );
    }
}
