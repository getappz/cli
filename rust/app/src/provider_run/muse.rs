//! Muse Code's MSP session and turn protocol over stdio.
use super::{
    Completed, Event, Turn,
    acp::{Connection, Failure, Incoming, turn::prompt},
};
use serde_json::json;
use std::{
    cell::RefCell,
    collections::HashMap,
    process::Command,
    time::{Duration, Instant},
};
use uuid::Uuid;

pub(super) fn run(
    turn: &Turn,
    active: impl FnMut() -> bool,
    mut emit: impl FnMut(&Event) -> Result<(), String>,
) -> Result<Completed, String> {
    let (approval, profile) = match turn.runtime_mode.as_str() {
        "approval-required" => ("denyUnmatched", ":ask-me"),
        "full-access" => ("allowAll", ":unrestricted"),
        _ => return Err("Unsupported Muse runtime mode".into()),
    };
    if turn.prompt.len() > super::MAX_PROMPT_BYTES
        || (turn.prompt.trim().is_empty() && turn.images.is_empty())
    {
        return Err("Invalid provider prompt".into());
    }
    let cwd = std::fs::canonicalize(&turn.cwd).map_err(|_| "Invalid Muse workspace")?;
    let mut command = Command::new(super::binary(&turn.executable)?);
    command
        .current_dir(&turn.cwd)
        .args(["serve", "--trust-workspace"]);
    if turn.runtime_mode == "full-access" {
        command.arg("--disable-sandbox");
    }
    command
        .env_remove("META_API_KEY")
        .env("MUSE_NO_AUTO_UPDATE", "1");
    turn.apply_environment(&mut command);
    let mut rpc = Connection::start(&mut command).map_err(|_| "Could not start Muse Code")?;
    let active = RefCell::new(active);
    let active = || (active.borrow_mut())();
    let ignore = |rpc: &mut Connection, event| match event {
        Incoming::Request { id, .. } => rpc.decline(id),
        Incoming::Notification { .. } => Ok(()),
    };
    let init = rpc
        .request_while(
            "initialize",
            json!({
                "clientInfo":{"name":"t3_code","title":"Appz Studio","version":"1"},
                "capabilities":{"requestedCapabilities":[]},
            }),
            Instant::now() + Duration::from_secs(20),
            active,
            ignore,
        )
        .map_err(|error| failure("initialize", error))?;
    if init["schema"]["version"] != 1 {
        return Err("Muse returned an unsupported MSP version".into());
    }
    rpc.write(&json!({"jsonrpc":"2.0","method":"initialized"}))
        .map_err(|error| failure("initialized", error))?;

    let session = turn.resume.clone().unwrap_or_else(mint);
    let model = turn.model.as_deref().filter(|model| *model != "default");
    let mut session_params =
        json!({"sessionId":session,"commandId":mint(),"permissionProfile":profile});
    let method = if turn.resume.is_some() {
        session_params["excludeItems"] = true.into();
        "session/resume"
    } else {
        session_params["workspaceRoot"] = json!(cwd);
        session_params["providerId"] = "meta".into();
        session_params["approvalMode"] = approval.into();
        if let Some(model) = model {
            session_params["modelId"] = model.into();
        }
        "session/start"
    };
    let mut request = |method, params| {
        rpc.request_while(
            method,
            params,
            Instant::now() + Duration::from_secs(30),
            active,
            ignore,
        )
        .map_err(|error| failure(method, error))
    };
    let opened = request(method, session_params)?;
    if opened["session"]["sessionId"] != session
        || opened["history"]["noneReason"] == "projectionUnavailable"
    {
        return Err("Muse could not open the requested session".into());
    }
    if turn.resume.is_some() {
        request(
            "session/setApprovalMode",
            json!({"sessionId":session,"commandId":mint(),"mode":approval}),
        )?;
        if let Some(model) = model.filter(|model| opened["session"]["modelId"] != *model) {
            request(
                "session/setModel",
                json!({"sessionId":session,"commandId":mint(),"model":{"modelId":model,"providerId":"meta"}}),
            )?;
        }
    }
    emit(&Event::Started(session.clone()))?;

    let native_turn = mint();
    let mut input = prompt(turn, "Muse")?;
    for part in input.as_array_mut().into_iter().flatten() {
        if part["type"] == "image" {
            *part = json!({"type":"image","base64Data":part["data"],"mediaType":part["mimeType"]});
        }
    }
    let mut params = json!({"sessionId":session,"commandId":native_turn,"input":input,
        "displayText":turn.prompt,"workspaceRoots":[cwd],"ifBusy":"queue",
    });
    if let Some(effort) = &turn.effort {
        params["reasoningEffort"] = json!(effort);
    }
    let start = rpc
        .send("turn/start", params)
        .map_err(|error| failure("turn/start", error))?;
    let mut admitted = false;
    let mut terminal = None;
    let mut output = HashMap::<String, (u64, String, bool)>::new();
    let mut last_item = None;
    let mut context_tokens = None;
    let mut approval_replies = std::collections::HashSet::new();
    let deadline = Instant::now() + Duration::from_secs(24 * 60 * 60);
    let start_deadline = Instant::now() + Duration::from_secs(30);
    while !admitted || terminal.is_none() {
        let incoming = match rpc.receive(if admitted { deadline } else { start_deadline }, active) {
            Ok(message) => message,
            Err(error @ Failure::Stopped(_)) => {
                let _ = rpc.request_while(
                    "turn/interrupt",
                    json!({
                        "sessionId":session,"turnId":native_turn,"commandId":mint(),
                    }),
                    Instant::now() + Duration::from_secs(2),
                    || true,
                    ignore,
                );
                return Err(failure("turn/start", error));
            }
            Err(error) => return Err(failure("turn/start", error)),
        };
        if incoming["jsonrpc"] != "2.0" {
            return Err("Muse sent an invalid protocol frame".into());
        }
        if incoming["id"] == start && incoming["method"].is_null() {
            if incoming["result"]["turnId"] != native_turn {
                return Err("Muse did not admit the requested turn".into());
            }
            admitted = true;
            continue;
        }
        if let Some(id) = incoming.get("id") {
            if id.as_u64().is_some_and(|id| approval_replies.remove(&id)) {
                if !incoming["error"].is_null() {
                    return Err("Muse rejected the approval response".into());
                }
                continue;
            }
            if incoming["method"].is_string() {
                rpc.decline(id.clone())
                    .map_err(|error| failure("server request", error))?;
            }
            continue;
        }
        let params = &incoming["params"];
        if params["sessionId"] != session
            || params["turnId"]
                .as_str()
                .is_some_and(|id| id != native_turn)
        {
            continue;
        }
        match incoming["method"].as_str() {
            Some("approval/requested") if params["turnId"] == native_turn => {
                let choice = approval_choice(turn, params, &active)?;
                let Some(choice) = choice else {
                    return Err("Muse offered no safe approval response".into());
                };
                let id = rpc.send("approval/decide", json!({
                    "approvalId":params["approvalId"],"requirementId":params["currentRequirementId"],
                    "choiceId":choice,
                })).map_err(|error| failure("approval/decide", error))?;
                approval_replies.insert(id);
            }
            Some("turn/completed") if params["turnId"] == native_turn => {
                terminal = params["terminal"].as_str().map(str::to_owned);
                if terminal.is_none() {
                    return Err("Muse returned no terminal status".into());
                }
            }
            Some("session/contextUsage") => context_tokens = params["usedTokens"].as_u64(),
            Some("view/gap") => return Err("Muse reported a delivery gap".into()),
            Some("item/started" | "item/updated" | "item/completed") => {
                let item = &params["item"];
                let item_turn = item["turnId"].as_str().or(params["turnId"].as_str());
                if item["kind"] != "agentMessage" || item_turn != Some(native_turn.as_str()) {
                    continue;
                }
                let (Some(id), Some(revision)) =
                    (item["itemId"].as_str(), item["revision"].as_u64())
                else {
                    return Err("Muse returned an invalid assistant item".into());
                };
                let entry = output.entry(id.into()).or_default();
                if revision <= entry.0 {
                    continue;
                }
                entry.0 = revision;
                if let Some(text) = item["text"].as_str() {
                    entry.1 = text.into();
                }
                entry.2 = item["status"] == "inProgress";
                last_item = Some(id.to_owned());
                emit(&Event::AssistantOutput {
                    id: id.into(),
                    text: entry.1.clone(),
                    streaming: entry.2,
                })?;
            }
            Some("item/delta") if params["field"] == "text" => {
                if let (Some(id), Some(delta)) =
                    (params["itemId"].as_str(), params["delta"].as_str())
                    && let Some((_, text, true)) = output.get_mut(id)
                {
                    text.push_str(delta);
                    emit(&Event::AssistantOutput {
                        id: id.into(),
                        text: text.clone(),
                        streaming: true,
                    })?;
                }
            }
            _ => {}
        }
    }
    for (id, (_, text, streaming)) in &output {
        if *streaming {
            emit(&Event::AssistantOutput {
                id: id.clone(),
                text: text.clone(),
                streaming: false,
            })?;
        }
    }
    match terminal.as_deref() {
        Some("completed") => Ok(Completed {
            session_id: session,
            cursor: None,
            text: last_item
                .and_then(|id| output.remove(&id))
                .map(|(_, text, _)| text)
                .unwrap_or_default(),
            completed_at: None,
            context_tokens,
            prompt_cache_expires_at: None,
        }),
        Some("cancelled") => Err(super::CANCELED.into()),
        _ => Err("Muse turn failed".into()),
    }
}

fn approval_choice(
    turn: &Turn,
    params: &serde_json::Value,
    active: &impl Fn() -> bool,
) -> Result<Option<String>, String> {
    if !["approvalId", "currentRequirementId"]
        .into_iter()
        .all(|key| {
            params[key]
                .as_str()
                .is_some_and(|value| !value.is_empty() && value.len() <= 1024)
        })
    {
        return Err("Muse returned an invalid approval request".into());
    }
    let mut choices: Vec<(&str, &str, &str)> = Vec::new();
    for choice in params["availableChoices"]
        .as_array()
        .into_iter()
        .flatten()
        .take(64)
    {
        let decision = match (choice["decision"].as_str(), choice["scope"].as_str()) {
            (Some("approved"), _) => "accept",
            (Some("approvedForSession"), _)
            | (Some("approvedPolicyAmendment"), Some("session")) => "acceptForSession",
            (Some("approvedPolicyAmendment"), Some("localPersistent")) => "acceptAlways",
            (Some("denied"), _) => "decline",
            (Some("abort"), _) => "cancel",
            _ => continue,
        };
        if let Some(id) = choice["choiceId"]
            .as_str()
            .filter(|id| !id.is_empty() && id.len() <= 1024)
            && !choices.iter().any(|choice| choice.0 == decision)
        {
            choices.push((decision, choice["label"].as_str().unwrap_or(decision), id));
        }
    }
    let subject = &params["subject"];
    let prompt = ["command", "path", "host", "target"]
        .into_iter()
        .find_map(|key| subject[key].as_str())
        .unwrap_or("Muse requests permission");
    let selected = super::approve(turn, prompt, &choices, active)?;
    Ok(selected.or_else(|| {
        choices
            .iter()
            .find(|choice| matches!(choice.0, "decline" | "cancel"))
            .map(|choice| choice.2.to_owned())
    }))
}

fn mint() -> String {
    Uuid::now_v7().to_string()
}

fn failure(method: &str, error: Failure) -> String {
    match error {
        Failure::Stopped(_) => super::CANCELED.into(),
        _ => format!("Muse {method} failed"),
    }
}
