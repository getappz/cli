//! One Kiro turn over ACP (`kiro-cli acp`): a port of the turn path of Node's Kiro adapter
//! (packages/provider-kiro/src/server/adapter.ts over provider-acp), adapted from Ferrum's
//! `local_services/provider_turns/acp.rs` (MIT, Portions Copyright T3 Tools Inc.).
//!
//! Each turn starts the agent, opens or loads the thread's session, sets the model and autopilot,
//! prompts, and stops the agent when the prompt ends. Tool calls become the Codex-shaped work
//! items `provider_jobs::provider_turn::item` projects.
//!
//! Agent and effort pickers, native forks and MCP server injection remain separate.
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
    turn.apply_environment(&mut command);
    turn.mark_preview_owner(&mut command);
    let mut agent = Connection::start(&mut command)
        .map_err(|error| format!("Kiro could not start: {error}"))?;
    let setup = Instant::now() + SETUP_TIMEOUT;
    let refuse = |connection: &mut Connection, incoming| match incoming {
        Incoming::Request { id, .. } => connection.decline(id),
        Incoming::Notification { .. } => Ok(()),
    };
    let initialized = agent
        .request_while("initialize", initialize(), setup, active, refuse)
        .map_err(|error| failure("initialize", error))?;
    let cwd = turn.cwd.display().to_string();
    let mcp_servers = super::user_mcp::acp_session(&turn.user_mcp_servers, Vec::new(), &initialized, false);
    let (session, opened) = match &turn.resume {
        Some(session) => {
            let params = json!({"sessionId":session,"cwd":cwd,"mcpServers":mcp_servers});
            let loaded = agent
                .request_while("session/load", params, setup, active, refuse)
                .map_err(|error| failure("session/load", error))?;
            (session.clone(), loaded)
        }
        None => {
            let created = agent
                .request_while(
                    "session/new",
                    json!({"cwd":cwd,"mcpServers":mcp_servers}),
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
                let option = if params["sessionId"] != session {
                    None
                } else {
                    let options = permission_choices(&params["options"]);
                    if let Some(once) = options
                        .iter()
                        .find(|choice| choice.0 == "accept")
                        .filter(|_| turn.runtime_mode == "full-access")
                    {
                        Some(once.2.to_owned())
                    } else if turn.delivery_scope.is_none() {
                        return connection.respond(id, Ok(permission_outcome(&params, false)));
                    } else {
                        let prompt = params["toolCall"]["title"]
                            .as_str()
                            .unwrap_or("Kiro requests permission");
                        match super::approve(turn, prompt, &options, active) {
                            Err(error) if error != super::CANCELED => {
                                return Err(Failure::Stopped(error));
                            }
                            result => result.ok().flatten().filter(|option| !option.is_empty()),
                        }
                    }
                };
                let answer = option.map_or_else(
                    || permission_outcome(&Value::Null, false),
                    |option| json!({"outcome":{"outcome":"selected","optionId":option}}),
                );
                connection.respond(id, Ok(answer))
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
        prompt_cache_expires_at: None,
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

/// Kiro's persistent consent is offered only when it cannot grant a one-time approval.
fn permission_choices(options: &Value) -> Vec<(&str, &str, &str)> {
    let choice = |kind| {
        options.as_array().into_iter().flatten().find_map(|option| {
            (option["kind"] == kind)
                .then(|| option["optionId"].as_str())
                .flatten()
                .filter(|id| !id.trim().is_empty() && id.len() <= 1024)
        })
    };
    let allow = choice("allow_once")
        .map(|id| ("accept", "Allow once", id))
        .or_else(|| choice("allow_always").map(|id| ("acceptForSession", "Always allow", id)));
    allow
        .into_iter()
        .chain(choice("reject_once").map(|id| ("decline", "Deny", id)))
        .chain([("cancel", "Cancel", "")])
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offers_kiros_persistent_grant_only_without_a_one_time_choice() {
        let once = json!({"optionId":"a","kind":"allow_once"});
        let always = json!({"optionId":"aa","kind":"allow_always"});
        let deny = json!({"optionId":"r","kind":"reject_once"});
        let all = json!([always, once, deny]);
        assert_eq!(
            permission_choices(&all),
            [
                ("accept", "Allow once", "a"),
                ("decline", "Deny", "r"),
                ("cancel", "Cancel", "")
            ]
        );
        let persistent = json!([always]);
        assert_eq!(
            permission_choices(&persistent),
            [
                ("acceptForSession", "Always allow", "aa"),
                ("cancel", "Cancel", "")
            ]
        );
    }
}
