//! One Kiro turn over ACP (`kiro-cli acp`): a port of the turn path of Node's Kiro adapter
//! (packages/provider-kiro/src/server/adapter.ts over provider-acp), adapted from Ferrum's
//! `local_services/provider_turns/acp.rs` (MIT, Portions Copyright T3 Tools Inc.).
//!
//! Each turn starts the agent, opens or loads the thread's session, sets the model and autopilot,
//! prompts, and stops the agent when the prompt ends. Tool calls become the Codex-shaped work
//! items `provider_jobs::provider_turn::item` projects.
//!
//! Not ported yet: interactive approvals (with Approval required, a permission request is
//! refused, as no one can answer it), the agent and effort pickers, native forks, MCP servers.
use super::{
    Completed, Event, Turn,
    acp::{
        Connection, Failure, Incoming, initialize_params,
        turn::{State, permission_outcome, prompt, select_values},
    },
};
use crate::provider_status::kiro_acp_command;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// How long setup (initialize, the session, its options) may take.
const SETUP_TIMEOUT: Duration = Duration::from_secs(60);
/// A turn has no deadline of its own: it ends when Kiro ends it or T3 stops it.
const TURN_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

pub(super) fn run(
    turn: &Turn,
    active: impl FnMut() -> bool,
    mut emit: impl FnMut(&Event) -> Result<(), String>,
) -> Result<Completed, String> {
    let active = std::cell::RefCell::new(active);
    let active = &|| (active.borrow_mut())();
    let mut command = kiro_acp_command(&turn.executable);
    command.current_dir(&turn.cwd);
    turn.mark_preview_owner(&mut command);
    let mut agent = Connection::start(&mut command)
        .map_err(|error| format!("Kiro could not start: {error}"))?;
    let setup = Instant::now() + SETUP_TIMEOUT;
    let refuse = |connection: &mut Connection, incoming| match incoming {
        Incoming::Request { id, .. } => connection.decline(id),
        Incoming::Notification { .. } => Ok(()),
    };
    agent
        .request_while("initialize", initialize(), setup, active, refuse)
        .map_err(|error| failure("initialize", error))?;
    let cwd = turn.cwd.display().to_string();
    let (session, opened) = match &turn.resume {
        Some(session) => {
            let params = json!({"sessionId":session,"cwd":cwd,"mcpServers":[]});
            let loaded = agent
                .request_while("session/load", params, setup, active, refuse)
                .map_err(|error| failure("session/load", error))?;
            (session.clone(), loaded)
        }
        None => {
            let created = agent
                .request_while(
                    "session/new",
                    json!({"cwd":cwd,"mcpServers":[]}),
                    setup,
                    active,
                    refuse,
                )
                .map_err(|error| failure("session/new", error))?;
            let session = created["sessionId"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or("ACP session/new returned no sessionId")?
                .to_owned();
            (session, created)
        }
    };
    emit(&Event::Started(session.clone()))?;
    let mut options = opened["configOptions"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    configure(&mut agent, &session, &mut options, turn, setup, active)?;
    let mut state = State::default();
    let prompt = json!({"sessionId":session,"prompt":prompt(turn, "Kiro")?});
    let result = agent.request_while(
        "session/prompt",
        prompt,
        Instant::now() + TURN_TIMEOUT,
        active,
        |connection, incoming| match incoming {
            Incoming::Notification { method, params } if method == "session/update" => state
                .update(&params["update"], &mut emit)
                .map_err(Failure::Stopped),
            Incoming::Notification { .. } => Ok(()),
            Incoming::Request { id, method, params } if method == "session/request_permission" => {
                connection.respond(id, Ok(permission(&params, &turn.runtime_mode)))
            }
            Incoming::Request { id, .. } => connection.decline(id),
        },
    );
    state.flush(&mut emit)?;
    let result = result.map_err(|error| match error {
        Failure::Stopped(reason) if reason == "canceled" => "Provider turn canceled".to_owned(),
        Failure::Stopped(reason) => reason,
        // `kiroPromptFailure`: Kiro's own message, meant for the user.
        Failure::Error(error) => error["message"]
            .as_str()
            .map(str::trim)
            .filter(|message| !message.is_empty())
            .unwrap_or("Kiro reported a failed turn")
            .to_owned(),
        other => failure("session/prompt", other),
    })?;
    match result["stopReason"].as_str() {
        Some("cancelled") => return Err("Provider turn canceled".into()),
        Some("refusal") => return Err("Kiro refused the turn".into()),
        _ => {}
    }
    Ok(Completed {
        session_id: session,
        cursor: None,
        text: state.messages.last().cloned().unwrap_or_default(),
        completed_at: None,
        context_tokens: None,
    })
}

/// `initialize` as Node's Kiro adapter sends it: forms for elicitation, and Kiro's hooks, which
/// V3 loads only when the client opts in (`v2` makes Kiro run them itself).
fn initialize() -> Value {
    let mut params = initialize_params("t3-code");
    let hooks = json!({"kiro":{"hooks":{"enabled":true,"v2":true}}});
    params["capabilities"] = json!({"elicitation":{"form":{}},"_meta":hooks});
    params["clientCapabilities"]["elicitation"] = json!({"form":{}});
    params["clientCapabilities"]["_meta"] = hooks;
    params
}

fn failure(method: &str, error: Failure) -> String {
    match error {
        Failure::Error(error) => format!(
            "Kiro {method} failed: {}",
            error["message"].as_str().unwrap_or("unknown error")
        ),
        Failure::TimedOut => format!("Kiro {method} timed out"),
        Failure::Closed => "Kiro exited before completing the turn".into(),
        Failure::Stopped(_) => "Provider turn canceled".into(),
    }
}

/// `configureSession`: the model, then autopilot (on only for Full access).
fn configure(
    agent: &mut Connection,
    session: &str,
    options: &mut Vec<Value>,
    turn: &Turn,
    deadline: Instant,
    active: &dyn Fn() -> bool,
) -> Result<(), String> {
    let set = |agent: &mut Connection, options: &mut Vec<Value>, id: &str, value: &str| {
        let params = json!({"sessionId":session,"configId":id,"value":value});
        let result = agent.request_while(
            "session/set_config_option",
            params,
            deadline,
            active,
            |connection, incoming| match incoming {
                Incoming::Request { id, .. } => connection.decline(id),
                Incoming::Notification { .. } => Ok(()),
            },
        )?;
        if let Some(updated) = result["configOptions"].as_array() {
            *options = updated.clone();
        }
        Ok::<(), Failure>(())
    };
    let current = |options: &[Value], id: &str| {
        options
            .iter()
            .find(|option| option["id"] == id && option["type"] == "select")
            .cloned()
    };
    // "default" is Kiro's own model, already running in a new session.
    let model = turn
        .model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty() && *m != "default");
    if let Some(model) = model {
        let option = current(options, "model");
        if option
            .as_ref()
            .is_none_or(|option| option["currentValue"] != model)
        {
            set(agent, options, "model", model).map_err(|error| match error {
                Failure::Error(error) if error["code"] == -32602 => format!(
                    "The agent did not accept the model \"{model}\". Choose another model for this provider, then retry."
                ),
                other => failure("session/set_config_option", other),
            })?;
        }
    }
    let autopilot = if turn.runtime_mode == "full-access" {
        "on"
    } else {
        "off"
    };
    if let Some(option) = current(options, "autopilot")
        && option["currentValue"] != autopilot
        && select_values(&option).contains(&autopilot)
    {
        set(agent, options, "autopilot", autopilot)
            .map_err(|error| failure("session/set_config_option", error))?;
    }
    Ok(())
}

/// The answer to `session/request_permission`: with Full access, Kiro's "allow once" (a policy
/// may only allow once); otherwise a refusal, as no one can answer the request yet.
fn permission(params: &Value, runtime_mode: &str) -> Value {
    permission_outcome(params, runtime_mode == "full-access")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_access_allows_once_and_otherwise_refuses() {
        let params = json!({"options":[{"optionId":"a","kind":"allow_once"},
            {"optionId":"aa","kind":"allow_always"},{"optionId":"r","kind":"reject_once"}]});
        assert_eq!(
            permission(&params, "full-access")["outcome"]["optionId"],
            "a"
        );
        assert_eq!(
            permission(&params, "approval-required")["outcome"]["optionId"],
            "r"
        );
        assert_eq!(
            permission(&json!({}), "full-access"),
            json!({"outcome":{"outcome":"cancelled"}})
        );
    }
}
