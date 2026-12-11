//! What the ACP turns of Kiro and fx (`kiro.rs`, `fx.rs`) share: the prompt, the session
//! updates a prompt streams, and how the agent's own permission requests are answered.
use super::super::{Event, Turn};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

/// The prompt's content blocks: its text, then its images (`promptCapabilities.image`). `agent`
/// names the provider in an error.
pub(in super::super) fn prompt(turn: &Turn, agent: &str) -> Result<Value, String> {
    let mut blocks = vec![json!({"type":"text","text":turn.prompt})];
    for path in &turn.images {
        let bytes = std::fs::read(path).map_err(|error| format!("{agent} image read: {error}"))?;
        let mime = super::super::claude_input::detected_mime(&bytes)
            .ok_or_else(|| format!("Unsupported {agent} image type"))?;
        blocks.push(json!({"type":"image","mimeType":mime,"data":STANDARD.encode(&bytes)}));
    }
    Ok(blocks.into())
}

/// A select option's values, its groups' included.
pub(in super::super) fn select_values(option: &Value) -> Vec<&str> {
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

/// The answer to `session/request_permission`: the agent's "allow once" (a policy may only allow
/// once) when `allow`; otherwise a refusal, as no one can answer the request yet.
pub(in super::super) fn permission_outcome(params: &Value, allow: bool) -> Value {
    let options = params["options"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let kind = if allow { "allow_once" } else { "reject_once" };
    match options.iter().find(|option| option["kind"] == kind) {
        Some(option) => json!({"outcome":{"outcome":"selected","optionId":option["optionId"]}}),
        None => json!({"outcome":{"outcome":"cancelled"}}),
    }
}

/// `acpUnfinishedStopMessage`: why a prompt that stopped without finishing is a failed turn.
pub(in super::super) fn unfinished_stop_message(stop_reason: &str) -> Option<&'static str> {
    match stop_reason {
        "refusal" => Some(
            "The agent refused this request. The agent's next turn won't include this message or its reply.",
        ),
        "max_tokens" => Some("The agent stopped because its reply reached the output token limit."),
        "max_turn_requests" => {
            Some("The agent stopped because it reached its request limit for this turn.")
        }
        _ => None,
    }
}

/// An interactive permission on the current ACP session, with the headless policy preserved.
pub(in super::super) fn approval_outcome(
    turn: &Turn,
    params: &Value,
    allow: bool,
    active: &dyn Fn() -> bool,
) -> Result<Value, super::Failure> {
    if allow || turn.delivery_scope.is_none() {
        return Ok(permission_outcome(params, allow));
    }
    let (mut choices, warning) = if turn.provider == super::super::Provider::Antigravity {
        antigravity_choices(&params["options"])
    } else {
        (super::super::local_acp::permission_choices(&params["options"]), None)
    };
    choices.push(("cancel", "Cancel", ""));
    let title = params["toolCall"]["title"].as_str().unwrap_or("ACP requests permission");
    let input = &params["toolCall"]["rawInput"];
    let detail = input["command"]
        .as_str()
        .or_else(|| input["CommandLine"].as_str())
        .or_else(|| input["path"].as_str());
    let message = detail.map(|detail| format!("{title}\n{detail}"));
    let prompt = message.as_deref().unwrap_or(title);
    let choice = super::super::approve_with_warning(turn, prompt, &choices, warning.as_deref(), &|| active());
    let selected = match choice {
        Err(error) if error != super::super::CANCELED => return Err(super::Failure::Stopped(error)),
        choice => choice.ok().flatten().filter(|id| !id.is_empty()),
    };
    Ok(selected.map_or_else(|| permission_outcome(&Value::Null, false),
        |option| json!({"outcome":{"outcome":"selected","optionId":option}})))
}

/// Node's `antigravityApprovalOptions`: "Allow for this thread" answers with the agent's
/// `allow_always`, which Antigravity itself remembers, and carries its shell/web security warning.
fn antigravity_choices(options: &Value) -> (Vec<(&'static str, &'static str, &str)>, Option<String>) {
    let options = options.as_array().map(Vec::as_slice).unwrap_or_default();
    let of_kind = |kind: &str| {
        options.iter().find(|option| {
            option["kind"] == kind && option["optionId"].as_str().is_some_and(|id| !id.trim().is_empty())
        })
    };
    let mut choices = Vec::new();
    let mut warning = None;
    for (kind, decision, label) in [
        ("allow_once", "accept", "Allow once"),
        ("allow_always", "acceptForSession", "Allow for this thread"),
        ("reject_once", "decline", "Deny"),
    ] {
        let Some(option) = of_kind(kind) else { continue };
        if kind == "allow_always" {
            let meta = &option["_meta"]["agy.security.warning"];
            warning = [&meta["message"], &meta["title"]]
                .into_iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .find(|text| !text.is_empty())
                .map(|text| if text.chars().count() > 512 {
                    format!("{}...", text.chars().take(509).collect::<String>())
                } else {
                    text.to_owned()
                });
        }
        choices.push((decision, label, option["optionId"].as_str().unwrap_or_default()));
    }
    (choices, warning)
}

/// What the turn has said so far.
#[derive(Default)]
pub(in super::super) struct State {
    /// The reply being streamed.
    text: String,
    /// The reasoning being streamed, with its item's number.
    thought: String,
    thoughts: usize,
    pub(in super::super) messages: Vec<String>,
    /// Each tool call so far, merged from its updates.
    tools: Vec<(String, Value)>,
}

impl State {
    pub(in super::super) fn update(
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

    /// The kind of a tool call the agent has reported, for a permission request that names it
    /// only by id.
    pub(in super::super) fn tool_kind(&self, id: &str) -> Option<&str> {
        self.tools
            .iter()
            .find(|(known, _)| known == id)
            .and_then(|(_, tool)| tool["kind"].as_str())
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
    pub(in super::super) fn flush(
        &mut self,
        emit: &mut impl FnMut(&Event) -> Result<(), String>,
    ) -> Result<(), String> {
        self.close_thought(emit)?;
        self.close_text(emit)
    }
}

/// The text of a tool's output: its content blocks, else the agent's `rawOutput`.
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
    fn streams_become_messages_reasoning_and_items() {
        let mut events = Vec::new();
        let mut emit = |event: &Event| {
            events.push(match event {
                Event::Request { .. } | Event::SteerFinished { .. } => unreachable!("Only Codex app-server emits runtime requests"),
                Event::Started(_) => json!("started"),
                Event::AssistantText(text) | Event::AssistantOutput { text, .. } => json!({"text":text}),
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
        assert_eq!(state.tool_kind("t"), Some("execute"));
        assert_eq!(state.tool_kind("other"), None);
    }

    #[test]
    fn a_permission_is_allowed_once_or_refused() {
        let params = json!({"options":[{"optionId":"a","kind":"allow_once"},
            {"optionId":"aa","kind":"allow_always"},{"optionId":"r","kind":"reject_once"}]});
        assert_eq!(permission_outcome(&params, true)["outcome"]["optionId"], "a");
        assert_eq!(permission_outcome(&params, false)["outcome"]["optionId"], "r");
        assert_eq!(
            permission_outcome(&json!({}), true),
            json!({"outcome":{"outcome":"cancelled"}})
        );
    }
    #[test]
    fn antigravity_offers_a_thread_grant_with_its_security_warning() {
        let long = "w".repeat(600);
        let options = json!([
            {"optionId":"once","kind":"allow_once","name":"Allow"},
            {"optionId":"remember-this-command","kind":"allow_always","name":"Allow always",
             "_meta":{"agy.security.warning":{"title":"Shell access","message":"  Runs any command.  "}}},
            {"optionId":"no","kind":"reject_once","name":"Reject"}
        ]);
        let (choices, warning) = antigravity_choices(&options);
        assert_eq!(choices, vec![
            ("accept", "Allow once", "once"),
            ("acceptForSession", "Allow for this thread", "remember-this-command"),
            ("decline", "Deny", "no"),
        ]);
        assert_eq!(warning.as_deref(), Some("Runs any command."));

        let titled = json!([{"optionId":"always","kind":"allow_always",
            "_meta":{"agy.security.warning":{"title":"Web access","message":" "}}}]);
        assert_eq!(antigravity_choices(&titled).1.as_deref(), Some("Web access"));
        let bounded = json!([{"optionId":"always","kind":"allow_always",
            "_meta":{"agy.security.warning":{"message":long}}}]);
        let warning = antigravity_choices(&bounded).1.unwrap();
        assert_eq!((warning.chars().count(), warning.ends_with("...")), (512, true));
        let blank = json!([{"optionId":" ","kind":"allow_always"},{"optionId":"no","kind":"reject_once"}]);
        assert_eq!(antigravity_choices(&blank), (vec![("decline", "Deny", "no")], None));
    }
}
