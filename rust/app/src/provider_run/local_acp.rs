use super::{
    Completed, Event, Turn,
    acp::{
        Connection, Failure, Incoming,
        turn::{State, display_text, prompt, select_values, unfinished_stop_message},
    },
};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

pub(crate) mod registry;
pub(crate) use registry::extract_release_archive;

pub(crate) struct Options {
    registry: Option<(std::path::PathBuf, Value)>,
    remote: Option<super::opencode_remote::Remote>,
    server_password: Option<String>,
    auth_method_id: Option<String>,
    /// Who answers the agent's requests to sign in at a URL.
    url_auth: Option<UrlConsent>,
    /// Advertises `auth.terminal`, as Node's sign-in runtime does when it has a PTY.
    terminal_auth: bool,
    args: Vec<String>,
    options: Vec<Value>,
    /// The agent reads the tool list once, so T3 lists a few tools and reaches the rest through
    /// `tool_search` and `tool_call`.
    proxy_tools: bool,
}

/// Node's `isAntigravityCli`: a local Antigravity CLI added as an ACP agent.
fn is_antigravity_cli(config: &Value) -> bool {
    let name = config["commandPath"].as_str().unwrap_or_default();
    let name = name.rsplit(['/', '\\']).next().unwrap_or_default().to_ascii_lowercase();
    let name = [".exe", ".cmd", ".bat"]
        .iter()
        .find_map(|extension| name.strip_suffix(extension))
        .unwrap_or(&name);
    config["source"] == "local" && matches!(name, "agy" | "antigravity")
}

/// T3's own MCP servers as ACP stdio entries.
fn acp_mcp_servers(servers: serde_json::Map<String, Value>, proxy_tools: bool) -> Vec<Value> {
    servers.into_iter().map(|(name, server)| {
        // `__agent-mcp` sends this on as `t3-tool-exposure`, as Node's stdio bridge does.
        let env = if proxy_tools && name == "t3-code" {
            json!([{"name":"T3_ACP_MCP_TOOL_EXPOSURE","value":"deferred-proxy"}])
        } else {
            json!([])
        };
        json!({"name":name,"command":server["command"],"args":server["args"],"env":env})
    }).collect()
}

impl Options {
    pub(crate) fn new(config: &Value, selection: &Value) -> Result<Self, String> {
        Ok(Self {
            registry: None,
            url_auth: None,
            terminal_auth: false,
            remote: super::opencode_remote::Remote::from_config(config, selection)?,
            server_password: config["serverPassword"]
                .as_str()
                .filter(|password| !password.is_empty())
                .map(str::to_owned),
            auth_method_id: config["authMethodId"]
                .as_str()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_owned),
            args: command_args(config.get("commandArgs"))?,
            options: selection["options"].as_array().cloned().unwrap_or_default(),
            proxy_tools: is_antigravity_cli(config),
        })
    }

    pub(crate) fn with_registry(mut self, dir: &std::path::Path, config: &Value) -> Self {
        if config["source"] != "local"
            && config["agentId"]
                .as_str()
                .is_some_and(|id| !id.trim().is_empty())
        {
            let base = dir.parent().unwrap_or(dir);
            self.registry = Some((base.to_owned(), config.clone()));
        }
        self
    }

    /// Lets the agent ask the user to sign in at a URL, as Node's ACP Registry adapter does.
    pub(crate) fn with_url_auth(self, dir: &std::path::Path, instance: &str) -> Self {
        let (dir, instance) = (dir.to_owned(), instance.to_owned());
        self.with_url_consent("t3-code-provider-test", move |params, active| {
            crate::provider_status::url_auth_action(params).is_some_and(|action| {
                crate::provider_status::request_url_auth(&dir, &instance, action, active)
            })
        })
    }

    /// Lets the agent ask to sign in at a URL; `ask` gets the elicitation's params and says
    /// whether the user accepted it. `client` is the `clientInfo` name a management agent sends.
    pub(crate) fn with_url_consent(
        mut self,
        client: &'static str,
        ask: impl Fn(&Value, &dyn Fn() -> bool) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.url_auth = Some(UrlConsent { client, ask: std::sync::Arc::new(ask) });
        self
    }

    pub(crate) fn with_terminal_auth(mut self) -> Self {
        self.terminal_auth = true;
        self
    }

    /// The command `Agent::start` runs, without its working directory.
    pub(crate) fn command(
        &self,
        executable: &Path,
        environment: &[(String, String)],
        active: &impl Fn() -> bool,
    ) -> Result<Command, String> {
        let mut command = launch(self, executable, environment, active)?;
        super::apply_environment(&mut command, environment);
        Ok(command)
    }
}

#[derive(Clone)]
pub(crate) struct UrlConsent {
    client: &'static str,
    ask: std::sync::Arc<dyn Fn(&Value, &dyn Fn() -> bool) -> bool + Send + Sync>,
}

/// Answers a request the client does not serve: an ACP Registry agent's `url` elicitation waits
/// for the user while `active`; anything else is declined.
fn answer(
    connection: &mut Connection,
    incoming: Incoming,
    url_auth: Option<&UrlConsent>,
    active: &dyn Fn() -> bool,
) -> Result<(), Failure> {
    match incoming {
        Incoming::Request { id, method, params } if crate::provider_status::is_elicitation(&method) => {
            let accepted = url_auth.is_some_and(|consent| (consent.ask)(&params, active));
            let action = if accepted { "accept" } else { "decline" };
            connection.respond(id, Ok(json!({"action":action})))
        }
        Incoming::Request { id, .. } => connection.decline(id),
        Incoming::Notification { .. } => Ok(()),
    }
}

/// The agent's command: the registry distribution the instance names, or its local command.
fn launch(
    options: &Options,
    executable: &Path,
    environment: &[(String, String)],
    active: &impl Fn() -> bool,
) -> Result<Command, String> {
    if let Some((base, config)) = &options.registry {
        return registry::command(base, config, executable, environment, active);
    }
    let mut command = Command::new(super::binary(executable)?);
    command.args(&options.args);
    Ok(command)
}

/// Node's ACP management runtime: a fresh agent process, initialized without signing in, that
/// answers management requests until it is dropped. Requests the agent makes are declined, so
/// it gets no file or terminal access, and URL sign-in only for options `with_url_auth` (the
/// status probe) or `with_url_consent` (sign-in).
pub(crate) struct Agent {
    connection: Connection,
    /// The agent's `initialize` result.
    pub(crate) initialized: Value,
    deadline: Instant,
    url_auth: Option<UrlConsent>,
}

impl Agent {
    pub(crate) fn start(
        options: &Options,
        executable: &Path,
        environment: &[(String, String)],
        cwd: &Path,
        active: &impl Fn() -> bool,
    ) -> Result<Self, Failure> {
        let mut command = options
            .command(executable, environment, active)
            .map_err(Failure::Stopped)?;
        command.current_dir(cwd);
        let connection = Connection::start(&mut command)
            .map_err(|_| Failure::Stopped("Could not start local ACP command".into()))?;
        let mut agent = Self {
            connection,
            initialized: Value::Null,
            deadline: Instant::now() + MANAGEMENT_TIMEOUT,
            url_auth: options.url_auth.clone(),
        };
        let mut capabilities = json!({
            "auth":{"terminal":options.terminal_auth},
            "fs":{"readTextFile":false,"writeTextFile":false},
            "terminal":false,
        });
        let mut client = "t3-code-session-manager";
        if let Some(consent) = &agent.url_auth {
            capabilities["elicitation"] = json!({"url":{}});
            client = consent.client;
        }
        agent.initialized = agent.call(
            "initialize",
            json!({
                "protocolVersion":1,
                "clientCapabilities":capabilities,
                "clientInfo":{"name":client,"version":"0.0.0"},
            }),
            active,
        )?;
        if agent.initialized["protocolVersion"] != 1 {
            return Err(Failure::Stopped(
                "Local ACP agent does not support protocol version 1".into(),
            ));
        }
        Ok(agent)
    }

    /// Gives later calls until `deadline` instead of the management timeout.
    pub(crate) fn extend(&mut self, deadline: Instant) {
        self.deadline = deadline;
    }

    /// Whether the agent advertises `capability`, a pointer into its `agentCapabilities`.
    pub(crate) fn supports(&self, capability: &str) -> bool {
        self.initialized["agentCapabilities"]
            .pointer(capability)
            .is_some_and(|value| !value.is_null())
    }

    pub(crate) fn call(
        &mut self,
        method: &str,
        params: Value,
        active: &impl Fn() -> bool,
    ) -> Result<Value, Failure> {
        let Self { connection, deadline, url_auth, .. } = self;
        let deadline = *deadline;
        // Node's probe deadline also ends a sign-in still waiting for the user.
        let waiting = || active() && Instant::now() < deadline;
        let requests = |connection: &mut Connection, incoming| {
            answer(connection, incoming, url_auth.as_ref(), &waiting)
        };
        connection.request_while(method, params, deadline, active, requests)
    }
}

impl Agent {
    /// Opens `session` as Node's `setupSession` does, with `session/load` when the agent
    /// advertises it and `session/resume` otherwise, and returns what the agent replays
    /// meanwhile, as Node's `readThreadSnapshot` after `openSession`: `(role, text)` with
    /// `user`, `assistant` or `reasoning`. A resume replays nothing.
    pub(crate) fn load_history(
        &mut self,
        session: &str,
        cwd: &Path,
        active: &impl Fn() -> bool,
    ) -> Result<Vec<(&'static str, String)>, Failure> {
        let method = if self.initialized["agentCapabilities"]["loadSession"] == true {
            "session/load"
        } else {
            "session/resume"
        };
        let Self { connection, deadline, url_auth, .. } = self;
        let deadline = *deadline;
        let waiting = || active() && Instant::now() < deadline;
        let mut history = Replay::default();
        let params = json!({"sessionId":session,"cwd":cwd,"mcpServers":[]});
        connection.request_while(method, params, deadline, active, |connection, incoming| {
            if let Incoming::Notification { method, params } = &incoming
                && method == "session/update"
                && params["sessionId"] == session
            {
                history.replayed(&params["update"]);
            }
            answer(connection, incoming, url_auth.as_ref(), &waiting)
        })?;
        Ok(history.messages.into_iter().map(|(role, _, text)| (role, text)).collect())
    }
}

/// The messages an agent replays while loading a session: `(role, key, text)`.
#[derive(Default)]
struct Replay {
    messages: Vec<(&'static str, String, String)>,
    role: Option<&'static str>,
    message: Option<String>,
    index: usize,
}

/// Node's `acpIsMonitorChatter`.
static MONITOR_CHATTER: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r#"(?i)^\s*(?:<monitor-event\s|Monitor\s+["']?[0-9a-f-]{8,}["']?\s+ended)"#)
        .unwrap()
});

impl Replay {
    /// Node's loaded-history handling: chunks as display text, whole messages replacing theirs.
    fn replayed(&mut self, update: &Value) {
        let kind = update["sessionUpdate"].as_str().unwrap_or_default();
        let role = match kind {
            "user_message_chunk" | "user_message" => "user",
            "agent_message_chunk" | "agent_message" => "assistant",
            "agent_thought_chunk" | "agent_thought" => "reasoning",
            _ => return,
        };
        let id = update["messageId"].as_str().filter(|id| !id.is_empty()).map(str::to_owned);
        if kind.ends_with("_chunk") {
            let text = display_text(&update["content"]);
            if !MONITOR_CHATTER.is_match(&text) {
                self.append(role, id, text, false);
            }
        } else if let Some(content) = update.get("content") {
            let text: Vec<String> = content.as_array().into_iter().flatten().map(display_text).collect();
            self.append(role, id, text.join("\n"), true);
        }
    }

    /// Node's `appendLoadedHistory`: a chunk joins its message, keyed by `messageId` or else by
    /// position, and a new role or `messageId` starts the next one.
    fn append(&mut self, role: &'static str, id: Option<String>, text: String, replace: bool) {
        if text.is_empty() && !replace {
            return;
        }
        let starts_new = self.role != Some(role) || (id.is_some() && self.message != id);
        if starts_new {
            self.index += 1;
        }
        let key = match &id {
            Some(id) => format!("{role}:message:{id}"),
            None => format!("{role}:{}", self.index),
        };
        match self.messages.iter_mut().find(|(_, existing, _)| *existing == key) {
            Some((_, _, buffer)) if replace => *buffer = text,
            Some((_, _, buffer)) => buffer.push_str(&text),
            None => self.messages.push((role, key, text)),
        }
        self.role = Some(role);
        if id.is_some() || starts_new {
            self.message = id;
        }
    }
}

/// Node's `MANAGEMENT_TIMEOUT`.
const MANAGEMENT_TIMEOUT: Duration = Duration::from_secs(60);

fn command_args(value: Option<&Value>) -> Result<Vec<String>, String> {
    match value {
        None => Ok(Vec::new()),
        Some(value) => value
            .as_array()
            .filter(|args| args.len() <= 64)
            .and_then(|args| {
                args.iter()
                    .map(|arg| {
                        arg.as_str()
                            .filter(|arg| !arg.contains('\0'))
                            .map(str::to_owned)
                    })
                    .collect::<Option<Vec<_>>>()
            })
            .ok_or_else(|| "Invalid ACP command arguments".into()),
    }
}

/// The session's `mcpServers` for every ACP driver. `http` keeps unadvertised http entries.
pub(super) fn session_servers(turn: &Turn, initialized: &Value, http: bool) -> Result<Vec<Value>, String> {
    let proxy_tools = turn.local_acp.as_ref().is_some_and(|options| options.proxy_tools);
    let own = acp_mcp_servers(turn.mcp_servers()?, proxy_tools);
    Ok(super::user_mcp::acp_session(&turn.user_mcp_servers, own, initialized, http))
}

pub(super) fn run(
    turn: &Turn,
    active: impl FnMut() -> bool,
    mut emit: impl FnMut(&Event) -> Result<(), String>,
) -> Result<Completed, String> {
    if turn.provider == super::Provider::OpenCode {
        // As in Node, OpenCode always runs over its server API: an external server when one is
        // configured, otherwise a server T3 starts for the turn.
        let options = turn
            .local_acp
            .as_ref()
            .ok_or("Missing local ACP configuration")?;
        return match &options.remote {
            Some(remote) => super::opencode_remote::run(turn, remote, active, emit),
            None => super::opencode_remote::managed::run(
                turn,
                options.server_password.as_deref(),
                &options.options,
                active,
                emit,
            ),
        };
    }
    if turn.runtime_mode != "approval-required" {
        return Err("Local ACP supports only supervised turns".into());
    }
    if (turn.prompt.trim().is_empty() && turn.images.is_empty())
        || turn.prompt.len() > super::MAX_PROMPT_BYTES
    {
        return Err("Invalid provider prompt".into());
    }
    let options = turn
        .local_acp
        .as_ref()
        .ok_or("Missing local ACP configuration")?;
    let cwd = std::fs::canonicalize(&turn.cwd).map_err(|_| "Invalid local ACP workspace")?;
    let cwd = cwd.to_str().ok_or("Invalid local ACP workspace")?;
    let active = RefCell::new(active);
    let active = || (active.borrow_mut())();
    let mut command = launch(options, &turn.executable, &turn.environment, &active)?;
    if !active() {
        return Err(super::CANCELED.into());
    }
    command.current_dir(&turn.cwd);
    turn.apply_environment(&mut command);
    let mut connection =
        Connection::start(&mut command).map_err(|_| "Could not start local ACP command")?;
    let setup = Instant::now() + Duration::from_secs(60);
    let url_auth = options.url_auth.as_ref();
    let during_setup = || active() && Instant::now() < setup;
    let ignore = |connection: &mut Connection, incoming| {
        answer(connection, incoming, url_auth, &during_setup)
    };
    let initialization = json!({
        "protocolVersion":1,
        "clientCapabilities":if url_auth.is_some() { json!({"elicitation":{"url":{}}}) } else { json!({}) },
        "clientInfo":{"name":"t3-code","version":"0.0.0"},
    });
    let initialized = connection
        .request_while("initialize", initialization, setup, active, ignore)
        .map_err(|error| failure("initialize", error))?;
    if initialized["protocolVersion"] != 1 {
        return Err("Local ACP agent does not support protocol version 1".into());
    }
    if !turn.images.is_empty()
        && initialized["agentCapabilities"]["promptCapabilities"]["image"] != true
    {
        return Err("Local ACP agent does not support images".into());
    }
    let mcp_servers = session_servers(turn, &initialized, false)?;
    let capabilities = &initialized["agentCapabilities"];
    let (method, params) = if let Some(id) = &turn.resume {
        // Node's `setupSession`: load when advertised, else resume.
        let method = if capabilities["loadSession"] == true {
            "session/load"
        } else if !capabilities["sessionCapabilities"]["resume"].is_null() {
            "session/resume"
        } else {
            return Err("Local ACP agent cannot resume this conversation".into());
        };
        (method, json!({"sessionId":id,"cwd":cwd,"mcpServers":mcp_servers}))
    } else {
        ("session/new", json!({"cwd":cwd,"mcpServers":mcp_servers}))
    };
    let open = |connection: &mut Connection| {
        connection.request_while(method, params.clone(), setup, active, ignore)
    };
    let opened = match open(&mut connection) {
        Err(Failure::Error(error)) if error["code"] == -32000 => {
            let auth_method = auth_method(&initialized, options.auth_method_id.as_deref())?
                .ok_or_else(|| failure(method, Failure::Error(error)))?;
            connection
                .request_while(
                    "authenticate",
                    json!({"methodId":auth_method}),
                    setup,
                    active,
                    ignore,
                )
                .map_err(|error| failure("authenticate", error))?;
            open(&mut connection)
        }
        result => result,
    }
    .map_err(|error| failure(method, error))?;
    let session = turn
        .resume
        .as_deref()
        .or_else(|| opened["sessionId"].as_str().filter(|id| !id.is_empty()))
        .ok_or("Local ACP agent returned no session ID")?
        .to_owned();

    emit(&Event::Started(session.clone()))?;
    let mut config = opened["configOptions"].clone();
    let mut desired = options.options.clone();
    if let Some(model) = turn
        .model
        .as_deref()
        .filter(|model| !model.eq_ignore_ascii_case("default"))
    {
        if let Some(id) = config
            .as_array()
            .into_iter()
            .flatten()
            .find(|option| option["category"] == "model")
        {
            if !option_offered(id, &json!(model)) && turn.provider != super::Provider::LocalAcp {
                return Err("ACP agent does not offer the requested model".into());
            }
            desired.insert(0, json!({"id":id["id"],"value":model}));
        } else if opened["models"]["availableModels"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|candidate| candidate["modelId"] == model)
        {
            if opened["models"]["currentModelId"] != model {
                connection
                    .request_while(
                        "session/set_model",
                        json!({"sessionId":session,"modelId":model}),
                        setup,
                        active,
                        ignore,
                    )
                    .map_err(|error| failure("session/set_model", error))?;
            }
        } else if turn.provider != super::Provider::LocalAcp {
            return Err("ACP agent does not offer the requested model".into());
        }
    }
    for selection in desired {
        let Some(offered) = config
            .as_array()
            .into_iter()
            .flatten()
            .find(|option| option["id"] == selection["id"])
        else {
            continue;
        };
        if matches!(
            offered["category"].as_str(),
            Some("mode" | "collaboration_mode")
        ) || !option_offered(offered, &selection["value"])
            || offered["currentValue"] == selection["value"]
        {
            continue;
        }
        let response = connection
            .request_while(
                "session/set_config_option",
                json!({
                    "sessionId":session,"configId":selection["id"],"value":selection["value"],
                }),
                setup,
                active,
                ignore,
            )
            .map_err(|error| failure("session/set_config_option", error))?;
        config = response["configOptions"].clone();
    }

    if !active() {
        return Err(super::CANCELED.into());
    }
    let mut state = State::default();
    let prompt = prompt(turn, "local ACP")?;
    let id = connection
        .send(
            "session/prompt",
            json!({"sessionId":session,"prompt":prompt}),
        )
        .map_err(|error| failure("session/prompt", error))?;
    let outcome = connection.wait_for(
        id,
        Instant::now() + Duration::from_secs(24 * 60 * 60),
        active,
        |connection, incoming| match incoming {
            Incoming::Notification { method, params }
                if method == "session/update" && params["sessionId"] == session =>
            {
                state
                    .update(&params["update"], &mut emit)
                    .map_err(Failure::Stopped)
            }
            Incoming::Request { id, method, params } if method == "session/request_permission" => {
                let selected = if params["sessionId"] == session {
                    let choices = permission_choices(&params["options"]);
                    let title = params["toolCall"]["title"]
                        .as_str()
                        .unwrap_or("ACP requests permission");
                    let detail = params["toolCall"]["rawInput"]["command"]
                        .as_str()
                        .or(params["toolCall"]["rawInput"]["path"].as_str());
                    let prompt = detail.map(|detail| format!("{title}\n{detail}"));
                    match super::approve(
                        turn,
                        prompt.as_deref().unwrap_or(title),
                        &choices,
                        &active,
                    ) {
                        Err(error) if error != super::CANCELED => {
                            return Err(Failure::Stopped(error));
                        }
                        result => result.ok().flatten(),
                    }
                } else {
                    None
                };
                let outcome = selected.map_or_else(
                    || json!({"outcome":"cancelled"}),
                    |option| json!({"outcome":"selected","optionId":option}),
                );
                connection.respond(id, Ok(json!({"outcome":outcome})))
            }
            other => answer(connection, other, url_auth, &active),
        },
    );
    if matches!(&outcome, Err(Failure::Stopped(reason)) if reason == "canceled") {
        let _ = connection.notify("session/cancel", json!({"sessionId":session}));
        let _ = connection.wait_for(id, Instant::now() + Duration::from_secs(2), || true, ignore);
    }
    state.flush(&mut emit)?;
    let result = outcome.map_err(|error| failure("session/prompt", error))?;
    match result["stopReason"].as_str() {
        Some("cancelled") => return Err(super::CANCELED.into()),
        Some("end_turn") => {}
        Some(reason) => {
            return Err(unfinished_stop_message(reason)
                .unwrap_or("Local ACP agent ended before completing the turn")
                .into());
        }
        None => return Err("Local ACP agent returned no stop reason".into()),
    }
    Ok(Completed {
        session_id: session,
        cursor: None,
        text: state.messages.last().cloned().unwrap_or_default(),
        completed_at: None,
        context_tokens: None,
        prompt_cache_expires_at: None,
    })
}

pub(super) fn permission_choices(options: &Value) -> Vec<(&str, &str, &str)> {
    let mut choices: Vec<(&str, &str, &str)> = Vec::new();
    for option in options.as_array().into_iter().flatten().take(64) {
        let decision = match option["kind"].as_str() {
            Some("allow_once") => "accept",
            Some("allow_always") => "acceptAlways",
            Some("reject_once" | "reject_always") => "decline",
            _ => continue,
        };
        let Some(id) = option["optionId"]
            .as_str()
            .filter(|id| !id.is_empty() && id.len() <= 1024)
        else {
            continue;
        };
        let label = option["name"].as_str().unwrap_or(decision);
        if let Some(existing) = choices.iter_mut().find(|entry| entry.0 == decision) {
            if option["kind"] == "reject_once" {
                *existing = (decision, label, id);
            }
        } else {
            choices.push((decision, label, id));
        }
    }
    choices
}

fn auth_method<'a>(
    initialized: &'a Value,
    preferred: Option<&'a str>,
) -> Result<Option<&'a str>, String> {
    let Some(methods) = initialized.get("authMethods") else {
        return Ok(preferred);
    };
    let is_agent = |method: &Value| method.get("type").is_none() || method["type"] == "agent";
    let method = methods
        .as_array()
        .into_iter()
        .flatten()
        .find(|method| preferred.map_or_else(|| is_agent(method), |id| method["id"] == id));
    match method {
        Some(method) if is_agent(method) => Ok(method["id"].as_str().filter(|id| !id.is_empty())),
        Some(_) => {
            Err("The configured ACP authentication method requires an interactive client".into())
        }
        None if preferred.is_some() => {
            Err("ACP agent did not advertise the configured authentication method".into())
        }
        None => Ok(None),
    }
}

fn option_offered(option: &Value, value: &Value) -> bool {
    match option["type"].as_str() {
        Some("select") => value
            .as_str()
            .is_some_and(|value| select_values(option).contains(&value)),
        Some("boolean") => value.is_boolean(),
        _ => false,
    }
}

fn failure(method: &str, error: Failure) -> String {
    match error {
        Failure::Stopped(reason) if reason == "canceled" => super::CANCELED.into(),
        Failure::Stopped(reason) => reason,
        _ => format!("Local ACP {method} failed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_local_antigravity_cli_takes_the_fixed_tool_list() {
        for (source, command, proxy) in [
            ("local", "agy", true),
            ("local", r"C:\Tools\Antigravity.CMD", true),
            ("local", "/usr/bin/agy-acp", false),
            ("registry", "agy", false),
        ] {
            let config = json!({"source":source,"commandPath":command});
            assert_eq!(is_antigravity_cli(&config), proxy, "{source} {command}");
        }
        let servers = json!({"t3-code":{"command":"t3","args":[]},"t3_skills":{"command":"t3","args":[]}});
        let entries = acp_mcp_servers(servers.as_object().unwrap().clone(), true);
        assert_eq!(
            entries[0]["env"],
            json!([{"name":"T3_ACP_MCP_TOOL_EXPOSURE","value":"deferred-proxy"}])
        );
        assert_eq!(entries[1]["env"], json!([]));
    }

    #[test]
    fn replayed_history_keeps_non_text_content_and_whole_messages_as_node() {
        let mut replay = Replay::default();
        let chunk = |kind: &str, content: Value, id: Option<&str>| {
            json!({"sessionUpdate":kind,"content":content,"messageId":id})
        };
        for update in [
            chunk("user_message_chunk", json!({"type":"text","text":"See "}), None),
            chunk("user_message_chunk", json!({"type":"image","mimeType":"image/png","data":"x"}), None),
            chunk("agent_message_chunk", json!({"type":"text","text":"<monitor-event task_id=1>"}), None),
            chunk("agent_message_chunk", json!({"type":"text","text":"Draft"}), Some("a1")),
            chunk("agent_message", json!([{"type":"text","text":"Final"},
                {"type":"resource_link","name":"spec","uri":"file:///s"}]), Some("a1")),
            chunk("agent_thought", Value::Null, None),
        ] {
            replay.replayed(&update);
        }
        let messages: Vec<_> = replay.messages.iter().map(|(role, _, text)| (*role, text.as_str())).collect();
        assert_eq!(
            messages,
            [("user", "See [ACP image (image/png)]"), ("assistant", "Final\nspec\nfile:///s"), ("reasoning", "")]
        );
    }

    #[test]
    #[ignore = "requires Node for the fake ACP subprocess"]
    fn local_acp_fake_process() {
        let workspace = tempfile::tempdir().unwrap();
        let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/local_acp_fixture.cjs");
        let mut turn = Turn {
            provider: super::super::Provider::LocalAcp,
            executable: std::env::var_os("T3_TEST_NODE")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| "node".into()),
            environment: vec![("PARITY_TOKEN".into(), "fixture-token".into())],
            launch_args: Vec::new(),
            local_acp: Some(
                Options::new(
                    &json!({"commandArgs":[fixture,"literal argument"],"authMethodId":" preferred "}),
                    &json!({"options":[{"id":"mode","value":"unoffered"}]}),
                )
                .unwrap(),
            ),
            cwd: workspace.path().to_owned(),
            model: Some("new".into()),
            effort: None,
            service_tier: None,
            runtime_mode: "approval-required".into(),
            plan: false,
            prompt: "question".into(),
            resume: None,
            fork_session: false,
            resume_cursor: None,
            images: Vec::new(),
            preview_thread_id: None,
            delivery_scope: None,
            preview: None,
            skill_state_dir: None, user_mcp_servers: Vec::new(),
            antigravity: None,
            instance: None,
            cursor: None,
        };
        let result = run(&turn, || true, |_| Ok(())).unwrap();
        assert_eq!(result.session_id, "fixture");
        assert_eq!(result.text, "answer");

        turn.resume = Some("fixture".into());
        turn.local_acp.as_mut().unwrap().args.push("resume".into());
        let result = run(&turn, || true, |_| Ok(())).unwrap();
        assert_eq!(result.session_id, "fixture");
        assert_eq!(result.text, "answer");
    }

    #[test]
    fn local_acp_uses_only_headless_authentication_methods() {
        let initialized = json!({"authMethods":[
            {"id":"browser","type":"terminal"},
            {"id":"agent","type":"agent"}
        ]});
        assert_eq!(auth_method(&initialized, None).unwrap(), Some("agent"));
        assert!(auth_method(&initialized, Some("browser")).is_err());
        assert!(auth_method(&initialized, Some("unknown")).is_err());
        assert_eq!(
            auth_method(&json!({}), Some("agent")).unwrap(),
            Some("agent")
        );
    }
}
