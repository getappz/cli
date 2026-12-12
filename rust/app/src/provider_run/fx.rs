//! One fx turn over ACP (`fx acp`): a port of the turn path of Node's fx adapter
//! (packages/provider-fx/src/server/acpSupport.ts and adapter.ts over provider-acp), adapted
//! from Ferrum's `local_services/provider_turns/acp.rs` (MIT, Portions Copyright T3 Tools Inc.).
//!
//! Each turn starts the agent, opens or loads the thread's session, sets its backend, model,
//! effort and mode, prompts, and stops the agent when the prompt ends. fx signs in on its own
//! (`fx login`) and lists no authentication method, so a sign-in request fails the turn.
//!
//! Not ported yet: interactive approvals (what fx would ask the user is refused, as no one can
//! answer it), sub-agent threads, steering and native forks, MCP servers for the agent, the
//! session title and context usage fx reports.
use super::{
    Completed, Event, Turn,
    acp::{
        Connection, Failure, Incoming, initialize_params,
        turn::{State, approval_outcome, prompt, select_values, unfinished_stop_message},
    },
};
use crate::provider_status::fx_default_choice;
use serde_json::{Value, json};
use std::{
    process::Command,
    time::{Duration, Instant},
};

/// `fx acp`, with none of the instance's arguments.
const ARGS: [&str; 1] = ["acp"];
/// How long setup (initialize, the session, its options) may take.
const SETUP_TIMEOUT: Duration = Duration::from_secs(60);
/// A turn has no deadline of its own: it ends when fx ends it or T3 stops it.
const TURN_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);
/// How long a Stop waits for fx to answer its cancelled prompt (`wait-for-prompt`).
const STOP_CONFIRM_TIMEOUT: Duration = Duration::from_secs(15);
/// fx's effort when the thread chose none (`FX_DEFAULT_EFFORT`).
const DEFAULT_EFFORT: &str = "medium";
const AUTH_REQUIRED: i64 = -32000;
const INVALID_PARAMS: i64 = -32602;
const CANCELED: &str = "Provider turn canceled";
const SIGN_IN: &str = "The provider needs you to sign in. Sign in from its provider settings or with its own CLI or app, then retry the turn.";
/// fx has no `promptFailure`: an agent's refusal says the generic text.
const FAILED: &str = "Provider turn failed.";
const CLOSED: &str = "The provider event stream closed unexpectedly. Retry the turn; if it keeps failing, check the provider and server logs.";

pub(super) fn run(
    turn: &Turn,
    active: impl FnMut() -> bool,
    mut emit: impl FnMut(&Event) -> Result<(), String>,
) -> Result<Completed, String> {
    let active = std::cell::RefCell::new(active);
    let active = &|| (active.borrow_mut())();
    let emit: &mut dyn FnMut(&Event) -> Result<(), String> = &mut emit;
    let mut command = Command::new(&turn.executable);
    command.args(ARGS).current_dir(&turn.cwd);
    turn.apply_environment(&mut command);
    turn.mark_preview_owner(&mut command);
    let agent =
        Connection::start(&mut command).map_err(|error| format!("fx could not start: {error}"))?;
    let mut session = Session {
        agent,
        setup: Setup::default(),
        active,
        deadline: Instant::now() + SETUP_TIMEOUT,
    };
    session.open(turn)?;
    emit(&Event::Started(session.setup.session.clone()))?;
    session.configure(turn)?;
    let id = session
        .agent
        .send(
            "session/prompt",
            json!({"sessionId":session.setup.session,"prompt":prompt(turn, "fx")?}),
        )
        .map_err(|error| failure_text("session/prompt", &error))?;
    let session_id = session.setup.session.clone();
    let mut turn_state = Prompt {
        state: State::default(),
        emit,
        turn,
        session: &session_id,
        active,
        stopping: false,
    };
    let result = session.agent.wait_for(
        id,
        Instant::now() + TURN_TIMEOUT,
        active,
        |connection, incoming| turn_state.handle(connection, incoming),
    );
    if matches!(&result, Err(Failure::Stopped(reason)) if reason == "canceled") {
        // fx saves what the turn did once it answers its cancelled prompt.
        let _ = session
            .agent
            .notify("session/cancel", json!({"sessionId":session.setup.session}));
        turn_state.stopping = true;
        let _ = session.agent.wait_for(
            id,
            Instant::now() + STOP_CONFIRM_TIMEOUT,
            || true,
            |connection, incoming| turn_state.handle(connection, incoming),
        );
    }
    turn_state.state.flush(&mut turn_state.emit)?;
    let result = result.map_err(|error| match error {
        Failure::Stopped(reason) if reason == "canceled" => CANCELED.to_owned(),
        Failure::Stopped(reason) => reason,
        other => failure_text("session/prompt", &other),
    })?;
    let stop_reason = result["stopReason"].as_str().unwrap_or("end_turn");
    if stop_reason == "cancelled" {
        return Err(CANCELED.into());
    }
    if let Some(message) = unfinished_stop_message(stop_reason) {
        return Err(message.into());
    }
    Ok(Completed {
        session_id: session_id.clone(),
        cursor: None,
        text: turn_state
            .state
            .messages
            .last()
            .cloned()
            .unwrap_or_default(),
        completed_at: None,
        context_tokens: None,
        prompt_cache_expires_at: None,
    })
}

/// `initialize` as Node's ACP client sends it: forms for elicitation, which T3 declines.
fn initialize() -> Value {
    let mut params = initialize_params("t3-code");
    params["capabilities"] = json!({"elicitation":{"form":{}}});
    params["clientCapabilities"]["elicitation"] = json!({"form":{}});
    params
}

/// What a failed request says of the turn. A sign-in request has its own text; fx otherwise
/// says the generic one.
fn failure_text(method: &str, error: &Failure) -> String {
    match error {
        Failure::Error(error) if error["code"] == AUTH_REQUIRED => SIGN_IN.into(),
        Failure::Error(_) => FAILED.into(),
        Failure::TimedOut => format!("{method} timed out waiting for RPC response"),
        Failure::Closed => CLOSED.into(),
        Failure::Stopped(_) => CANCELED.into(),
    }
}

/// Why the session could not be configured.
enum Error {
    Agent(Failure),
    Message(String),
}

impl From<Failure> for Error {
    fn from(error: Failure) -> Self {
        Self::Agent(error)
    }
}

/// What fx said of its session.
#[derive(Default)]
struct Setup {
    session: String,
    options: Vec<Value>,
    /// The modes the session advertises, and the one it reports.
    modes: Vec<String>,
    current_mode: Option<String>,
}

impl Setup {
    /// A session setup's result: its options and modes.
    fn note(&mut self, setup: &Value) {
        if let Some(options) = setup["configOptions"].as_array() {
            self.options = options.clone();
        }
        if let Some(mode) = setup["modes"]["currentModeId"].as_str() {
            self.current_mode = Some(mode.to_owned());
        }
        if let Some(modes) = setup["modes"]["availableModes"].as_array() {
            self.modes = modes
                .iter()
                .filter_map(|mode| mode["id"].as_str().map(str::to_owned))
                .collect();
        }
    }

    /// What fx pushes while a request is open: the session's options and mode as they change.
    fn pushed(&mut self, params: &Value) {
        let update = &params["update"];
        if update["_meta"]["isReplay"] == true
            || params["sessionId"]
                .as_str()
                .is_some_and(|id| !self.session.is_empty() && id != self.session)
        {
            return;
        }
        match update["sessionUpdate"].as_str() {
            Some("config_option_update") => {
                if let Some(options) = update["configOptions"].as_array() {
                    self.options = options.clone();
                }
            }
            Some("current_mode_update") => {
                if let Some(mode) = update["currentModeId"].as_str() {
                    self.current_mode = Some(mode.to_owned());
                }
            }
            _ => {}
        }
    }

    fn select(&self, id: &str) -> Option<Value> {
        self.options
            .iter()
            .find(|option| option["id"] == id && option["type"] == "select")
            .cloned()
    }
}

/// The agent and what its session looks like.
struct Session<'a> {
    agent: Connection,
    setup: Setup,
    active: &'a dyn Fn() -> bool,
    /// When the setup requests give up.
    deadline: Instant,
}

impl Session<'_> {
    /// A setup request; `options` takes the options its result lists.
    fn call(&mut self, method: &str, params: Value, options: bool) -> Result<Value, Failure> {
        let setup = &mut self.setup;
        let result = self.agent.request_while(
            method,
            params,
            self.deadline,
            self.active,
            |connection, incoming| match incoming {
                Incoming::Request { id, .. } => connection.decline(id),
                Incoming::Notification { method, params } => {
                    if method == "session/update" {
                        setup.pushed(&params);
                    }
                    Ok(())
                }
            },
        )?;
        if options && let Some(listed) = result["configOptions"].as_array() {
            self.setup.options = listed.clone();
        }
        Ok(result)
    }

    /// Initializes the agent and opens or loads the thread's session. fx loads the user's own
    /// MCP servers only when setup asks for them (`FX_SESSION_META`).
    fn open(&mut self, turn: &Turn) -> Result<(), String> {
        let setup_failure = |method: &str, error: Failure| failure_text(method, &error);
        self.call("initialize", initialize(), false)
            .map_err(|error| setup_failure("initialize", error))?;
        let cwd = turn.cwd.display().to_string();
        let meta = json!({"fx":{"profileMcpServers":true}});
        match &turn.resume {
            Some(session) => {
                let params = json!({"sessionId":session,"cwd":cwd,"mcpServers":[],"_meta":meta});
                self.setup.session = session.clone();
                let loaded = self
                    .call("session/load", params, false)
                    .map_err(|error| setup_failure("session/load", error))?;
                self.setup.note(&loaded);
            }
            None => {
                let params = json!({"cwd":cwd,"mcpServers":[],"_meta":meta});
                let created = self
                    .call("session/new", params, false)
                    .map_err(|error| setup_failure("session/new", error))?;
                self.setup.session = created["sessionId"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .ok_or("ACP session/new returned no sessionId")?
                    .to_owned();
                self.setup.note(&created);
            }
        }
        Ok(())
    }

    fn set_option(&mut self, id: &str, value: &str) -> Result<(), Failure> {
        let params = json!({"sessionId":self.setup.session,"configId":id,"value":value});
        self.call("session/set_config_option", params, true)
            .map(drop)
    }

    /// fx's session options, in the reference's order (`applyFxModelSelection`,
    /// `applyFxEffortDefault`, the option loop, then the mode locked to the policy): its backend
    /// and model, its effort, then its mode.
    fn configure(&mut self, turn: &Turn) -> Result<(), String> {
        let selected = turn.model.as_deref().map_or("", str::trim);
        let shown = if selected.is_empty() {
            "default"
        } else {
            selected
        };
        let rejected = |error: Failure| match error {
            Failure::Error(error) if error["code"] == INVALID_PARAMS => format!(
                "The agent did not accept the model \"{shown}\". Choose another model for this provider, then retry."
            ),
            other => failure_text("session/set_config_option", &other),
        };
        self.model(turn).map_err(rejected)?;
        let effort = turn
            .effort
            .as_deref()
            .map(str::trim)
            .filter(|e| !e.is_empty());
        if let Some(option) = self.setup.select("effort") {
            let listed = select_values(&option);
            match effort {
                // A thread without an effort starts at medium.
                None => {
                    if listed.contains(&DEFAULT_EFFORT) && option["currentValue"] != DEFAULT_EFFORT
                    {
                        self.set_option("effort", DEFAULT_EFFORT)
                            .map_err(rejected)?;
                    }
                }
                // The thread's, when fx lists it; a refused one keeps fx's.
                Some(effort) => {
                    if listed.contains(&effort) && option["currentValue"] != effort {
                        match self.set_option("effort", effort) {
                            Err(Failure::Error(error)) if error["code"] == INVALID_PARAMS => {}
                            other => other.map_err(|error| {
                                failure_text("session/set_config_option", &error)
                            })?,
                        }
                    }
                }
            }
        }
        self.mode(&turn.runtime_mode).map_err(|error| match error {
            Error::Agent(error) => failure_text("session/set_config_option", &error),
            Error::Message(message) => message,
        })
    }

    /// fx's backend and model (`applyFxModelSelection`): "default" is the one `fx status --json`
    /// names in the thread's folder; a slug `backend:model` names a backend fx lists, else a
    /// model on the current one. The backend is written first, then the model (even unlisted),
    /// read again from the backend's options; a failure after a backend switch switches back.
    fn model(&mut self, turn: &Turn) -> Result<(), Failure> {
        let current = |option: &Option<Value>| {
            option
                .as_ref()
                .and_then(|option| option["currentValue"].as_str())
                .map(str::to_owned)
        };
        let backend_option = self.setup.select("provider");
        let original_backend = current(&backend_option);
        let original_model = current(&self.setup.select("model"));
        let backends: Vec<String> = backend_option
            .as_ref()
            .map(|option| {
                select_values(option)
                    .into_iter()
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let selected = turn.model.as_deref().map_or("", str::trim);
        let is_default = selected.is_empty() || selected == "default";
        let target: Option<(Option<String>, String)> = if is_default {
            fx_default_choice(&turn.executable.to_string_lossy(), &turn.cwd)
                .map(|(backend, model)| (Some(backend), model))
        } else {
            match selected.find(':') {
                Some(at) if at > 0 && backends.iter().any(|b| b == &selected[..at]) => Some((
                    Some(selected[..at].to_owned()),
                    selected[at + 1..].to_owned(),
                )),
                _ => Some((None, selected.to_owned())),
            }
        };
        let target_backend = target.as_ref().and_then(|(backend, _)| backend.clone());
        let can_select = match &target_backend {
            None => true,
            Some(backend) => {
                backend_option.is_some()
                    && (original_backend.as_ref() == Some(backend) || backends.contains(backend))
            }
        };
        let changing = can_select
            && backend_option.is_some()
            && target_backend.is_some()
            && target_backend != original_backend;
        let applied = self.write_model(
            target.as_ref().map(|(_, model)| model.as_str()),
            target_backend.as_deref().filter(|_| changing),
            is_default,
            can_select,
        );
        if applied.is_err()
            && changing
            && let Some(backend) = &original_backend
        {
            // Errors switching back are not the turn's.
            if self.set_option("provider", backend).is_ok() {
                let restored = current(&self.setup.select("model"));
                if let Some(model) = &original_model
                    && restored.as_ref() != Some(model)
                {
                    let _ = self.set_option("model", model);
                }
            }
        }
        applied
    }

    /// The backend (when changing) and then the model of [`Self::model`].
    fn write_model(
        &mut self,
        model: Option<&str>,
        backend: Option<&str>,
        is_default: bool,
        can_select: bool,
    ) -> Result<(), Failure> {
        if let Some(backend) = backend {
            self.set_option("provider", backend)?;
        }
        let model_option = self.setup.select("model");
        let Some(model) = model else {
            return Ok(());
        };
        let current = model_option
            .as_ref()
            .and_then(|option| option["currentValue"].as_str());
        if current == Some(model) || (is_default && !can_select) {
            return Ok(());
        }
        if is_default
            && !model_option
                .as_ref()
                .is_some_and(|option| select_values(option).contains(&model))
        {
            return Err(Failure::Error(json!({
                "code":INVALID_PARAMS,
                "message":"The default fx model is unavailable on its configured backend.",
                "data":{"configId":"model"},
            })));
        }
        self.set_option("model", model)
    }

    /// fx's mode for the runtime mode (`fxSessionModeForPolicy`, `withFxSessionMode`): Supervised
    /// `ask`, Auto `auto` (fx 0.0.13's `code`), Full access `full-access`; any other mode runs
    /// `ask`. A mode fx does not advertise fails the session. fx 0.0.13 reports `ask` on a new
    /// session but enforces its saved default until the mode is written, so a mode fx already
    /// reports is written anyway.
    fn mode(&mut self, runtime_mode: &str) -> Result<(), Error> {
        let requested = match runtime_mode {
            "auto" => "auto",
            "full-access" => "full-access",
            _ => "ask",
        };
        let mode_option = self
            .setup
            .options
            .iter()
            .find(|option| option["category"] == "mode" && option["type"] == "select")
            .cloned();
        let advertised: Vec<String> = if self.setup.modes.is_empty() {
            mode_option
                .as_ref()
                .map(|option| {
                    select_values(option)
                        .into_iter()
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default()
        } else {
            self.setup.modes.clone()
        };
        let candidates: &[&str] = if requested == "auto" {
            &["auto", "code"]
        } else {
            &[requested][..]
        };
        let Some(target) = candidates
            .iter()
            .find(|id| advertised.iter().any(|mode| mode == *id))
            .map(|id| (*id).to_owned())
        else {
            let listed = if advertised.is_empty() {
                "no modes".to_owned()
            } else {
                advertised.join(", ")
            };
            return Err(Error::Message(format!(
                "fx cannot run in mode \"{requested}\"; it advertises {listed}."
            )));
        };
        let current = self.setup.current_mode.clone().or_else(|| {
            mode_option
                .as_ref()
                .and_then(|option| option["currentValue"].as_str())
                .map(str::to_owned)
        });
        if current.as_deref() == Some(target.as_str()) {
            // A plain request: its result does not replace the options.
            let params = json!({"sessionId":self.setup.session,"configId":"mode","value":target});
            self.call("session/set_config_option", params, false)?;
            return Ok(());
        }
        match &mode_option {
            Some(option) => {
                let id = option["id"].as_str().unwrap_or("mode").to_owned();
                self.set_option(&id, &target)?;
                let reported = self
                    .setup
                    .options
                    .iter()
                    .find(|option| option["category"] == "mode" && option["type"] == "select")
                    .and_then(|option| option["currentValue"].as_str().map(str::to_owned));
                self.setup.current_mode = Some(reported.unwrap_or(target));
            }
            None => {
                let params = json!({"sessionId":self.setup.session,"modeId":target});
                self.call("session/set_mode", params, false)?;
                self.setup.current_mode = Some(target);
            }
        }
        Ok(())
    }
}

/// One prompt in flight: what it has streamed and how its requests are answered.
struct Prompt<'a> {
    state: State,
    emit: &'a mut dyn FnMut(&Event) -> Result<(), String>,
    turn: &'a Turn,
    session: &'a str,
    active: &'a dyn Fn() -> bool,
    /// The turn was stopped, so what fx still asks for is cancelled.
    stopping: bool,
}

impl Prompt<'_> {
    fn handle(&mut self, connection: &mut Connection, incoming: Incoming) -> Result<(), Failure> {
        match incoming {
            Incoming::Notification { method, params } if method == "session/update" => {
                if params["sessionId"]
                    .as_str()
                    .is_some_and(|id| id != self.session)
                    || params["update"]["_meta"]["isReplay"] == true
                {
                    return Ok(());
                }
                self.state
                    .update(&params["update"], &mut self.emit)
                    .map_err(Failure::Stopped)
            }
            Incoming::Notification { .. } => Ok(()),
            Incoming::Request { id, method, params } if method == "session/request_permission" => {
                let kind = params["toolCall"]["kind"].as_str().or_else(|| {
                    params["toolCall"]["toolCallId"]
                        .as_str()
                        .and_then(|call| self.state.tool_kind(call))
                });
                let answer = if self.stopping || params["sessionId"] != self.session {
                    json!({"outcome":{"outcome":"cancelled"}})
                } else {
                    approval_outcome(
                        self.turn,
                        &params,
                        allows(&self.turn.runtime_mode, kind),
                        self.active,
                    )?
                };
                connection.respond(id, Ok(answer))
            }
            Incoming::Request { id, .. } => connection.decline(id),
        }
    }
}

/// `fxPermissionDisposition`: in automatic review fx asks only about what it refused itself, so
/// every prompt reaches the user, and Full access allows everything. Any other mode runs fx's
/// `ask`, under which reads never ask.
fn allows(runtime_mode: &str, kind: Option<&str>) -> bool {
    match runtime_mode {
        "full-access" => true,
        "auto" => false,
        _ => matches!(kind, Some("read" | "search" | "think")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fx_asks_in_auto_and_about_anything_but_reads_outside_full_access() {
        assert!(allows("full-access", Some("execute")));
        assert!(allows("full-access", None));
        assert!(!allows("auto", Some("read")));
        for mode in ["approval-required", "auto-accept-edits"] {
            assert!(allows(mode, Some("read")) && allows(mode, Some("think")));
            assert!(!allows(mode, Some("edit")) && !allows(mode, Some("execute")));
            assert!(!allows(mode, None));
        }
    }

    #[test]
    fn a_failed_request_says_the_generic_text_or_asks_for_a_sign_in() {
        let error = |code: i64| Failure::Error(json!({"code":code,"message":"secret"}));
        assert_eq!(failure_text("x", &error(AUTH_REQUIRED)), SIGN_IN);
        assert_eq!(failure_text("x", &error(-32603)), FAILED);
        assert_eq!(
            failure_text("session/new", &Failure::TimedOut),
            "session/new timed out waiting for RPC response"
        );
    }

    #[test]
    fn setup_tracks_pushed_options_and_modes() {
        let mut setup = Setup::default();
        setup.note(&json!({"configOptions":[{"id":"mode","type":"select"}],
            "modes":{"currentModeId":"ask","availableModes":[{"id":"ask"},{"id":"code"}]}}));
        assert_eq!(
            (setup.current_mode.as_deref(), setup.modes.len()),
            (Some("ask"), 2)
        );
        setup.session = "s".into();
        // A replayed or other session's update is not the session's.
        setup.pushed(
            &json!({"sessionId":"s","update":{"sessionUpdate":"current_mode_update",
            "currentModeId":"code","_meta":{"isReplay":true}}}),
        );
        setup.pushed(&json!({"sessionId":"other","update":{"sessionUpdate":"current_mode_update","currentModeId":"code"}}));
        assert_eq!(setup.current_mode.as_deref(), Some("ask"));
        setup.pushed(
            &json!({"sessionId":"s","update":{"sessionUpdate":"config_option_update",
            "configOptions":[{"id":"effort","type":"select"}]}}),
        );
        assert!(setup.select("effort").is_some() && setup.select("mode").is_none());
    }
}
