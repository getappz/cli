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
    acp::{Connection, Failure, Incoming, initialize_params},
};
use crate::provider_status::kiro_acp_command;
use base64::{Engine, engine::general_purpose::STANDARD};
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
    let prompt = json!({"sessionId":session,"prompt":prompt(turn)?});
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

/// The prompt's content blocks: its text, then its images (`promptCapabilities.image`).
fn prompt(turn: &Turn) -> Result<Value, String> {
    let mut blocks = vec![json!({"type":"text","text":turn.prompt})];
    for path in &turn.images {
        let bytes = std::fs::read(path).map_err(|error| format!("Kiro image read: {error}"))?;
        let mime =
            super::claude_input::detected_mime(&bytes).ok_or("Unsupported Kiro image type")?;
        blocks.push(json!({"type":"image","mimeType":mime,"data":STANDARD.encode(&bytes)}));
    }
    Ok(blocks.into())
}

/// A select option's values, its groups' included.
fn select_values(option: &Value) -> Vec<&str> {
    option["options"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|entry| match entry["options"].as_array() {
            Some(group) if entry.get("value").is_none() => group
                .iter()
                .filter_map(|choice| choice["value"].as_str())
                .collect(),
            _ => entry["value"].as_str().into_iter().collect::<Vec<_>>(),
        })
        .collect()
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
    let options = params["options"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let kind = if runtime_mode == "full-access" {
        "allow_once"
    } else {
        "reject_once"
    };
    match options.iter().find(|option| option["kind"] == kind) {
        Some(option) => json!({"outcome":{"outcome":"selected","optionId":option["optionId"]}}),
        None => json!({"outcome":{"outcome":"cancelled"}}),
    }
}

/// What the turn has said so far.
#[derive(Default)]
struct State {
    /// The reply being streamed.
    text: String,
    /// The reasoning being streamed, with its item's number.
    thought: String,
    thoughts: usize,
    messages: Vec<String>,
    /// Each tool call so far, merged from its updates.
    tools: Vec<(String, Value)>,
}

impl State {
    fn update(
        &mut self,
        update: &Value,
        emit: &mut impl FnMut(&Event) -> Result<(), String>,
    ) -> Result<(), String> {
        let chunk = || update["content"]["text"].as_str().unwrap_or("");
        match update["sessionUpdate"].as_str().unwrap_or("") {
            "agent_message_chunk" => {
                self.close_thought(emit)?;
                self.text.push_str(chunk());
            }
            "agent_thought_chunk" => {
                self.close_text(emit)?;
                self.thought.push_str(chunk());
            }
            "tool_call" | "tool_call_update" => {
                self.close_text(emit)?;
                self.close_thought(emit)?;
                let Some(id) = update["toolCallId"].as_str() else {
                    return Ok(());
                };
                let index = match self.tools.iter().position(|(known, _)| known == id) {
                    Some(index) => index,
                    None => {
                        self.tools.push((id.to_owned(), json!({})));
                        self.tools.len() - 1
                    }
                };
                let tool = &mut self.tools[index].1;
                for (key, value) in update.as_object().into_iter().flatten() {
                    if !value.is_null() {
                        tool[key] = value.clone();
                    }
                }
                if let Some(item) = tool_item(id, tool) {
                    emit(&Event::Item(item))?;
                }
            }
            "plan" => {
                self.close_text(emit)?;
                self.close_thought(emit)?;
                let items: Vec<Value> = update["entries"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|entry| entry["status"] != "cancelled")
                    .map(|entry| json!({"text":entry["content"],"completed":entry["status"] == "completed"}))
                    .collect();
                emit(&Event::Item(
                    json!({"id":"plan","type":"todo_list","status":"in_progress","items":items}),
                ))?;
            }
            _ => {}
        }
        Ok(())
    }

    fn close_text(
        &mut self,
        emit: &mut impl FnMut(&Event) -> Result<(), String>,
    ) -> Result<(), String> {
        let text = std::mem::take(&mut self.text);
        if !text.trim().is_empty() {
            emit(&Event::AssistantText(text.clone()))?;
            self.messages.push(text);
        }
        Ok(())
    }

    fn close_thought(
        &mut self,
        emit: &mut impl FnMut(&Event) -> Result<(), String>,
    ) -> Result<(), String> {
        let thought = std::mem::take(&mut self.thought);
        if !thought.trim().is_empty() {
            self.thoughts += 1;
            emit(&Event::Item(
                json!({"id":format!("reasoning-{}", self.thoughts),
                "type":"reasoning","status":"completed","text":thought}),
            ))?;
        }
        Ok(())
    }

    /// Ends the turn's streams.
    fn flush(&mut self, emit: &mut impl FnMut(&Event) -> Result<(), String>) -> Result<(), String> {
        self.close_thought(emit)?;
        self.close_text(emit)
    }
}

/// The text of a tool's output: its content blocks, else Kiro's `rawOutput`.
fn output_text(tool: &Value) -> Option<String> {
    let text: String = tool["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|block| block["content"]["text"].as_str())
        .collect();
    if !text.is_empty() {
        return Some(text);
    }
    let raw = &tool["rawOutput"];
    raw.as_str()
        .or_else(|| raw["message"].as_str().filter(|m| !m.is_empty()))
        .or_else(|| raw["output"].as_str())
        .or_else(|| raw["stdout"].as_str())
        .map(str::to_owned)
}

/// A tool call as the Codex item `provider_turn::item` projects: a command or a file change.
/// Other kinds are not shown yet.
fn tool_item(id: &str, tool: &Value) -> Option<Value> {
    let status = match tool["status"].as_str() {
        Some("completed") => "completed",
        Some("failed") => "failed",
        _ => "in_progress",
    };
    match tool["kind"].as_str()? {
        "execute" => {
            let command = tool["rawInput"]["command"]
                .as_str()
                .or_else(|| tool["title"].as_str())
                .unwrap_or("");
            let mut item =
                json!({"id":id,"type":"command_execution","status":status,"command":command});
            if let Some(output) = output_text(tool) {
                item["aggregated_output"] = output.into();
            }
            if status != "in_progress"
                && let Some(code) = tool["rawOutput"]["exitCode"]
                    .as_i64()
                    .or_else(|| tool["rawOutput"]["exit_code"].as_i64())
            {
                item["exit_code"] = code.into();
            }
            Some(item)
        }
        kind @ ("edit" | "delete" | "move") => {
            let operation = if kind == "delete" { "delete" } else { "update" };
            let changes: Vec<Value> = tool["locations"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|location| location["path"].as_str())
                .map(|path| json!({"path":path,"kind":operation}))
                .collect();
            Some(json!({"id":id,"type":"file_change","status":status,"changes":changes}))
        }
        _ => None,
    }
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

    #[test]
    fn streams_become_messages_reasoning_and_items() {
        let mut events = Vec::new();
        let mut emit = |event: &Event| {
            events.push(match event {
                Event::Started(_) => json!("started"),
                Event::AssistantText(text) => json!({"text":text}),
                Event::Item(item) => item.clone(),
            });
            Ok(())
        };
        let mut state = State::default();
        for update in [
            json!({"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"hm"}}),
            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Hel"}}),
            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"lo"}}),
            json!({"sessionUpdate":"tool_call","toolCallId":"t","kind":"execute","status":"in_progress",
                "title":"ls","rawInput":{"command":"ls -la"}}),
            json!({"sessionUpdate":"tool_call_update","toolCallId":"t","status":"completed",
                "rawOutput":{"exitCode":0,"stdout":"x"}}),
            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Done"}}),
        ] {
            state.update(&update, &mut emit).unwrap();
        }
        state.flush(&mut emit).unwrap();
        assert_eq!(
            events,
            [
                json!({"id":"reasoning-1","type":"reasoning","status":"completed","text":"hm"}),
                json!({"text":"Hello"}),
                json!({"id":"t","type":"command_execution","status":"in_progress","command":"ls -la"}),
                json!({"id":"t","type":"command_execution","status":"completed","command":"ls -la",
                    "aggregated_output":"x","exit_code":0}),
                json!({"text":"Done"}),
            ]
        );
        assert_eq!(state.messages, ["Hello", "Done"]);
    }
}
