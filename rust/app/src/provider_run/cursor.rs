//! Grok Build uses the Node Cursor SDK worker's private NDJSON protocol.
use super::{
    CANCELED, Completed, Event, MAX_PROMPT_BYTES, Turn,
    acp::{Connection, Failure, turn::prompt},
};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

#[path = "cursor_signin.rs"]
pub(crate) mod signin;

/// Node's `loginFailureDetail` texts; any other worker error stays generic.
const LOGIN_FAILURES: [&str; 3] = [
    "Grok Build signed you in but could not create an API key. Your team's settings may restrict API keys: ask a team admin, or add CURSOR_API_KEY in provider settings.",
    "Grok Build sign-in failed or timed out. Check that this machine can reach Grok Build, then start sign-in again.",
    "Grok Build sign-in failed. Start sign-in again.",
];

/// Runs the SDK browser sign-in in its own worker; stopping drops the worker and its unsaved result.
pub(crate) fn login(
    api_key_name: &str,
    deadline: Instant,
    active: impl Fn() -> bool,
    mut on_url: impl FnMut(&str),
) -> Result<Value, &'static str> {
    let mut command = worker_command().map_err(|_| {
        "Grok Build SDK worker is missing. Use the CLI archive or set T3CODE_CURSOR_SDK_WORKER."
    })?;
    let mut worker =
        Connection::start(&mut command).map_err(|_| "Could not start the Grok Build SDK worker")?;
    let lost = |error| match error {
        Failure::TimedOut => "Grok Build sign-in expired. Start sign-in again.",
        Failure::Stopped(_) => "Grok Build sign-in was cancelled.",
        _ => "Grok Build SDK worker disconnected",
    };
    worker
        .write(&json!({"id":1,"type":"login","apiKeyName":api_key_name}))
        .map_err(lost)?;
    loop {
        let frame = worker.receive(deadline, &active).map_err(lost)?;
        match frame["type"].as_str() {
            Some("loginUrl") if frame["loginId"] == 1 => {
                if let Some(url) = frame["url"].as_str().filter(|url| !url.is_empty()) {
                    on_url(url);
                }
            }
            Some("response") if frame["id"] == 1 => {
                if frame["ok"] == true {
                    return Ok(frame["result"].clone());
                }
                let message = frame["error"]["cause"]["message"].as_str();
                return Err(LOGIN_FAILURES
                    .into_iter()
                    .find(|detail| Some(*detail) == message)
                    .unwrap_or(LOGIN_FAILURES[2]));
            }
            _ => {}
        }
    }
}

pub(crate) struct Launch {
    key: String,
    thread: String,
    model: Value,
}

impl Launch {
    pub(crate) fn new(
        dir: &Path,
        instance: &str,
        thread: &str,
        selection: &Value,
        environment: &[(String, String)],
    ) -> Result<Self, String> {
        let key = environment
            .iter()
            .rev()
            .find(|(name, _)| {
                name == "CURSOR_API_KEY"
                    || (cfg!(windows) && name.eq_ignore_ascii_case("CURSOR_API_KEY"))
            })
            .map(|(_, value)| value.trim())
            .filter(|key| !key.is_empty())
            .map(str::to_owned)
            .or_else(|| crate::serve::usage::stored_cursor_key(dir, instance))
            .ok_or("Sign in with Grok Build or add CURSOR_API_KEY in provider settings.")?;
        let model = selection["model"]
            .as_str()
            .filter(|model| super::valid_model(model))
            .ok_or("Invalid Grok Build model")?;
        let mut model = json!({"id":if model == "auto" {"default"} else {model}});
        if let Some(options) = selection["options"]
            .as_array()
            .filter(|options| !options.is_empty())
        {
            let params = options
                .iter()
                .map(|option| {
                    let id = match option["id"].as_str() {
                        Some("contextWindow") => "context",
                        Some("fastMode") => "fast",
                        Some(id) if super::valid_model(id) => id,
                        _ => return Err("Invalid Grok Build model option"),
                    };
                    let value = match &option["value"] {
                        Value::String(value) => value.clone(),
                        value @ (Value::Bool(_) | Value::Number(_)) => value.to_string(),
                        _ => return Err("Invalid Grok Build model option value"),
                    };
                    Ok(json!({"id":id,"value":value}))
                })
                .collect::<Result<Vec<_>, _>>()?;
            model["params"] = json!(params);
        }
        Ok(Self {
            key,
            thread: thread.to_owned(),
            model,
        })
    }
}

fn packaged_worker() -> Option<PathBuf> {
    let executable = std::env::current_exe().ok()?.canonicalize().ok()?;
    if executable.file_stem()? != "t3-native" {
        return None;
    }
    // CLI archives put the Node executable beside the native runtime.
    let worker = executable.with_file_name(format!("t3{}", std::env::consts::EXE_SUFFIX));
    (worker.canonicalize().ok()? == worker && worker.is_file()).then_some(worker)
}

fn worker_command() -> Result<Command, String> {
    let path = match std::env::var_os("T3CODE_CURSOR_SDK_WORKER") {
        Some(path) => {
            let path = PathBuf::from(path);
            if !path.is_absolute() || !path.is_file() {
                return Err("T3CODE_CURSOR_SDK_WORKER must be an absolute path to a file.".into());
            }
            path
        }
        None => packaged_worker().ok_or(
            "Grok Build SDK worker is missing. Use the CLI archive or set T3CODE_CURSOR_SDK_WORKER.",
        )?,
    };
    let mut command = if matches!(
        path.extension().and_then(|ext| ext.to_str()),
        Some("ts" | "mjs" | "cjs" | "js")
    ) {
        let mut command = Command::new(
            super::binary(Path::new("node"))
                .map_err(|error| format!("Grok Build SDK worker requires Node: {error}"))?,
        );
        command.arg(&path);
        command
    } else {
        Command::new(super::binary(&path)?)
    };
    command
        .current_dir(path.parent().ok_or("Invalid Grok Build SDK worker path")?)
        .arg("__cursor-sdk-worker")
        .env_remove("CURSOR_API_KEY");
    super::apply_environment(&mut command, &[]);
    Ok(command)
}

pub(super) fn worker_servers(turn: &Turn) -> Result<serde_json::Map<String, Value>, String> {
    let mut servers: serde_json::Map<_, _> = turn.user_mcp_servers.iter()
        .map(|server| (server["name"].as_str().unwrap_or_default().to_owned(), super::user_mcp::claude(server, false)))
        .collect();
    for (name, mut server) in turn.mcp_servers()? {
        server["type"] = json!("stdio");
        servers.insert(name, server);
    }
    Ok(servers)
}

pub(crate) fn worker_available() -> bool {
    worker_unavailability().is_none()
}

pub(crate) fn worker_unavailability() -> Option<String> {
    worker_command().err()
}

fn runtime_policy(mode: &str) -> Result<(bool, bool), String> {
    match mode {
        "approval-required" | "auto" => Ok((true, !cfg!(windows))),
        "auto-accept-edits" if !cfg!(windows) => Ok((false, true)),
        "full-access" => Ok((false, false)),
        _ => Err("Unsupported Grok Build runtime mode on this platform".into()),
    }
}

fn transport_error(error: Failure) -> String {
    match error {
        Failure::Stopped(_) => CANCELED,
        Failure::TimedOut => "Grok Build SDK worker timed out",
        _ => "Grok Build SDK worker disconnected",
    }
    .into()
}

fn checked_result(frame: &Value) -> Result<&Value, String> {
    if frame["ok"] != true {
        // The SDK can include request credentials in its error and stack.
        return Err("Grok Build SDK worker rejected the request".into());
    }
    Ok(&frame["result"])
}

fn receive_response(
    worker: &Connection,
    id: u64,
    deadline: Instant,
    active: impl Fn() -> bool,
) -> Result<Value, String> {
    loop {
        let frame = worker.receive(deadline, &active).map_err(transport_error)?;
        if frame["type"] == "response" && frame["id"] == id {
            return checked_result(&frame).cloned();
        }
    }
}

/// The `open` request, as Node's `makeCursorAgentOptions`.
fn open_frame(
    launch: &Launch,
    cwd: &Path,
    runtime_mode: &str,
    mode: &str,
    resume: Option<&str>,
) -> Result<Value, String> {
    let (auto_review, sandboxed) = runtime_policy(runtime_mode)?;
    let mut sources = vec!["user", "team", "mdm", "plugins"];
    if runtime_mode == "full-access" {
        sources.insert(0, "project");
    }
    let mut open = json!({
        "id":1,"type":"open","operation":if resume.is_some() {"resume"} else {"create"},
        "threadId":launch.thread,"providerSessionId":uuid::Uuid::new_v4().to_string(),
        "storeCwd":cwd,
        "options":{"apiKey":launch.key,"model":launch.model,"mode":mode,
            "name":format!("Appz Studio {}",launch.thread),
            "local":{"cwd":cwd,"autoReview":auto_review,"settingSources":sources,
                "sandboxOptions":{"enabled":sandboxed},"enableAgentRetries":true}},
    });
    if let Some(id) = resume {
        open["agentId"] = json!(id);
    }
    Ok(open)
}

/// Drops everything the agent's conversation gained after `run`, as Node's `rewindAfterRun` does.
pub(crate) fn rewind(
    launch: &Launch,
    cwd: &Path,
    runtime_mode: &str,
    agent: &str,
    run: &str,
) -> Result<(), String> {
    let open = open_frame(launch, cwd, runtime_mode, "agent", Some(agent))?;
    let mut command = worker_command()?;
    let mut worker =
        Connection::start(&mut command).map_err(|_| "Could not start the Grok Build SDK worker")?;
    let deadline = || Instant::now() + Duration::from_secs(60);
    worker.write(&open).map_err(transport_error)?;
    receive_response(&worker, 1, deadline(), || true)?;
    worker
        .write(&json!({"id":2,"type":"rewindAfterRun","sessionId":1,"runId":run}))
        .map_err(transport_error)?;
    receive_response(&worker, 2, deadline(), || true)?;
    if worker.write(&json!({"id":3,"type":"close"})).is_ok() {
        let _ = receive_response(&worker, 3, Instant::now() + Duration::from_secs(2), || true);
    }
    Ok(())
}

pub(super) fn run(
    turn: &Turn,
    active: impl FnMut() -> bool,
    mut emit: impl FnMut(&Event) -> Result<(), String>,
) -> Result<Completed, String> {
    let launch = turn
        .cursor
        .as_ref()
        .ok_or("Missing Grok Build SDK configuration")?;
    let mode = if turn.plan { "plan" } else { "agent" };
    let open = open_frame(launch, &turn.cwd, &turn.runtime_mode, mode, turn.resume.as_deref())?;
    if turn.prompt.len() > MAX_PROMPT_BYTES
        || (turn.prompt.trim().is_empty() && turn.images.is_empty())
    {
        return Err("Invalid provider prompt".into());
    }
    let message = if turn.images.is_empty() {
        json!(turn.prompt)
    } else {
        let blocks = prompt(turn, "Grok Build")?;
        let images: Vec<_> = blocks
            .as_array()
            .into_iter()
            .flatten()
            .skip(1)
            .map(|block| json!({"mimeType":block["mimeType"],"data":block["data"]}))
            .collect();
        json!({"text":turn.prompt,"images":images})
    };
    let servers = worker_servers(turn)?;
    let active = RefCell::new(active);
    let active = || (active.borrow_mut())();
    if !active() {
        return Err(CANCELED.into());
    }
    let mut command = worker_command()?;
    let mut worker =
        Connection::start(&mut command).map_err(|_| "Could not start the Grok Build SDK worker")?;
    worker.write(&open).map_err(transport_error)?;
    let opened = receive_response(&worker, 1, Instant::now() + Duration::from_secs(60), active)?;
    let agent = opened["agentId"]
        .as_str()
        .filter(|id| !id.is_empty() && id.len() <= 256)
        .ok_or("Grok Build SDK worker did not return an agent ID")?;
    if turn.resume.as_deref().is_some_and(|id| id != agent) {
        return Err("Grok Build SDK worker returned a different agent".into());
    }
    emit(&Event::Started(agent.to_owned()))?;
    if !active() {
        return Err(CANCELED.into());
    }
    let mut options = json!({"mode":mode,"model":launch.model});
    if !servers.is_empty() {
        options["mcpServers"] = json!(servers);
    }
    worker
        .write(&json!({"id":2,"type":"send","sessionId":1,"message":message,"options":options}))
        .map_err(transport_error)?;
    let completed = run_updates(&worker, agent, active, &mut emit);
    if completed.as_ref().is_err_and(|reason| reason == CANCELED)
        && worker
            .write(&json!({"id":3,"type":"cancel","sendId":2}))
            .is_ok()
    {
        let deadline = Instant::now() + Duration::from_secs(2);
        while let Ok(frame) = worker.receive(deadline, || true) {
            if frame["type"] == "runDone" && frame["sendId"] == 2 {
                break;
            }
        }
    }
    if worker.write(&json!({"id":4,"type":"close"})).is_ok() {
        let _ = receive_response(&worker, 4, Instant::now() + Duration::from_secs(2), || true);
    }
    completed
}

fn run_updates(
    worker: &Connection,
    agent: &str,
    active: impl Fn() -> bool,
    emit: &mut impl FnMut(&Event) -> Result<(), String>,
) -> Result<Completed, String> {
    let startup = Instant::now() + Duration::from_secs(180);
    let deadline = Instant::now() + Duration::from_secs(24 * 60 * 60);
    let mut run = None;
    let mut done = None;
    let mut text = String::new();
    while run.is_none() || done.is_none() {
        let frame = worker
            .receive(if run.is_none() { startup } else { deadline }, &active)
            .map_err(transport_error)?;
        match frame["type"].as_str() {
            Some("response") if frame["id"] == 2 => {
                let result = checked_result(&frame)?;
                if result["agentId"] != agent {
                    return Err("Grok Build SDK worker returned a different agent".into());
                }
                let id = result["runId"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .ok_or("Grok Build SDK worker did not return a run ID")?;
                // Where a rollback to this turn rewinds to, recorded now so a stopped turn has it too.
                emit(&Event::Item(
                    json!({"id":id,"type":"run_boundary","session":agent}),
                ))?;
                run = Some(id.to_owned());
            }
            Some("delta") if frame["sendId"] == 2 && frame["update"]["type"] == "text-delta" => {
                if let Some(delta) = frame["update"]["text"].as_str() {
                    text.push_str(delta);
                    emit(&Event::AssistantOutput {
                        id: "cursor-reply".into(),
                        text: text.clone(),
                        streaming: true,
                    })?;
                }
            }
            Some("delta")
                if frame["sendId"] == 2 && frame["update"]["toolCall"]["type"] == "createPlan" =>
            {
                if let Some(item) = plan_item(&frame["update"]) {
                    emit(&Event::Item(item))?;
                }
            }
            Some("runDone") if frame["sendId"] == 2 => done = Some(checked_result(&frame)?.clone()),
            _ => {}
        }
    }
    let result = done.ok_or("Grok Build SDK worker did not finish the run")?;
    if result["id"].as_str() != run.as_deref() {
        return Err("Grok Build SDK worker finished a different run".into());
    }
    match result["status"].as_str() {
        Some("finished") => {}
        Some("cancelled") => return Err(CANCELED.into()),
        _ => return Err("Grok Build SDK run failed".into()),
    }
    if text.is_empty() {
        text = result["result"].as_str().unwrap_or_default().to_owned();
    }
    if !text.is_empty() {
        emit(&Event::AssistantOutput {
            id: "cursor-reply".into(),
            text: text.clone(),
            streaming: false,
        })?;
    }
    Ok(Completed {
        session_id: agent.to_owned(),
        cursor: run,
        text,
        completed_at: None,
        context_tokens: None,
        prompt_cache_expires_at: None,
    })
}

/// A `createPlan` tool call as the thread's proposed plan. Its arguments arrive in pieces.
fn plan_item(update: &Value) -> Option<Value> {
    let call = update["callId"].as_str().filter(|id| !id.is_empty())?;
    let plan = update["toolCall"]["args"]["plan"].as_str()?;
    let status = if update["type"] != "tool-call-completed" {
        "in_progress"
    } else if update["toolCall"]["result"]["status"] == "error" {
        "failed"
    } else {
        "completed"
    };
    Some(json!({"id":call,"type":"proposed_plan","status":status,"text":plan}))
}

#[cfg(test)]
#[path = "cursor_tests.rs"]
mod tests;
