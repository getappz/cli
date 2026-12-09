use super::{codex_fork::AppServer, title_command, title_json};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

pub(crate) fn generate(
    binary: &Path,
    model: &str,
    effort: &str,
    prompt: &str,
    stop: &AtomicBool,
) -> Result<Value, String> {
    let workspace = tempfile::Builder::new()
        .prefix("t3code-muse-text-")
        .tempdir()
        .map_err(|_| "Could not create the Muse title workspace")?;
    let cwd = workspace.path();
    let mut command = title_command(binary);
    command
        .current_dir(cwd)
        .args(["serve", "--disable-shell", "--disable-write"])
        .env_remove("META_API_KEY")
        .env("MUSE_NO_AUTO_UPDATE", "1");
    let mut rpc = AppServer::spawn(command).map_err(|_| "Could not start Muse title generation")?;
    let mut active = || !stop.load(Ordering::Acquire);
    let deadline = Instant::now() + Duration::from_secs(180);
    let id = rpc.next_id();
    let initialized = rpc
        .request(
            json!({"jsonrpc":"2.0","method":"initialize","id":id,"params":{
                "clientInfo":{"name":"t3_code","title":"T3 Code","version":"1"},
                "capabilities":{"requestedCapabilities":[]}
            }}),
            id,
            Instant::now() + Duration::from_secs(20),
            &mut active,
        )
        .map_err(|_| "Muse title initialization failed")?;
    if initialized["schema"]["version"] != 1 || !initialized["schema"]["fingerprint"].is_string() {
        return Err("Muse returned an unsupported MSP version".into());
    }
    rpc.send(json!({"jsonrpc":"2.0","method":"initialized"}))?;
    let id = rpc.next_id();
    let catalog = rpc
        .request(
            json!({"jsonrpc":"2.0","method":"model/list","id":id,"params":{}}),
            id,
            Instant::now() + Duration::from_secs(5),
            &mut active,
        )
        .ok();
    if !active() {
        return Err("Muse title generation was stopped".into());
    }
    let catalog_model = catalog
        .as_ref()
        .filter(|entry| entry["providerId"] == "meta")
        .and_then(|entry| entry["models"].as_array())
        .and_then(|models| {
            models.iter().find(|entry| {
                entry["providerId"] == "meta"
                    && (entry["modelId"] == model
                        || (model == "default" && entry["isDefault"] == true))
            })
        });
    let id = rpc.next_id();
    let mut params = json!({
        "commandId":uuid::Uuid::now_v7().to_string(),"workspaceRoot":cwd,
        "providerId":"meta","approvalMode":"denyUnmatched"
    });
    let model_id = if model == "default" {
        catalog_model.and_then(|entry| entry["modelId"].as_str())
    } else {
        Some(model)
    };
    if let Some(model_id) = model_id {
        params["modelId"] = model_id.into();
    }
    let opened = rpc
        .request(
            json!({"jsonrpc":"2.0","method":"session/start","id":id,"params":params}),
            id,
            deadline,
            &mut active,
        )
        .map_err(|_| "Could not open the Muse title session")?;
    let session = opened["session"]["sessionId"]
        .as_str()
        .ok_or("Muse returned no title session")?;
    let turn = uuid::Uuid::now_v7().to_string();
    let id = rpc.next_id();
    let mut params = json!({
        "sessionId":session,"commandId":turn,"input":[{"type":"text","text":prompt}],
    });
    if let Some(effort) = reasoning_effort(catalog_model, effort) {
        params["reasoningEffort"] = effort.into();
    }
    rpc.send(json!({"jsonrpc":"2.0","method":"turn/start","id":id,"params":params}))?;
    let mut items: Vec<(String, i64, Value)> = Vec::new();
    while active() && Instant::now() < deadline {
        let Some(frame) = rpc
            .receive()
            .map_err(|_| "Muse title connection closed or failed")?
        else {
            continue;
        };
        let method = frame["method"].as_str().unwrap_or_default();
        if method.is_empty() && frame["id"] == id {
            if !frame["error"].is_null()
                || (!frame["result"]["commandId"].is_null() && frame["result"]["commandId"] != turn)
            {
                return Err("Muse refused the title turn".into());
            }
        } else if !method.is_empty() && !frame["id"].is_null() {
            let _ = rpc.send(json!({"jsonrpc":"2.0","id":frame["id"],"error":{
                "code":-32601,"message":"Interactive requests are unavailable for title generation"
            }}));
            return Err("Muse requested an interactive action during title generation".into());
        }
        if method == "view/gap" {
            return Err("Muse lost part of the title response".into());
        }
        let params = &frame["params"];
        if params["sessionId"] != session {
            continue;
        }
        match method {
            "item/completed" | "item/updated" => {
                let item = &params["item"];
                if item["turnId"] != turn || item["kind"] != "agentMessage" {
                    continue;
                }
                let key = item["itemId"]
                    .as_str()
                    .ok_or("Muse returned an invalid item ID")?;
                let revision = item["revision"]
                    .as_i64()
                    .ok_or("Muse returned an invalid revision")?;
                if let Some((_, previous, value)) = items.iter_mut().find(|(id, _, _)| id == key) {
                    if revision > *previous {
                        *previous = revision;
                        *value = item.clone();
                    }
                } else {
                    items.push((key.to_owned(), revision, item.clone()));
                }
            }
            "turn/completed" if params["turnId"] == turn => {
                if params["terminal"] != "completed" {
                    return Err("Muse title generation failed".into());
                }
                let answer = items
                    .iter()
                    .rev()
                    .map(|(_, _, value)| value)
                    .find(|item| item["retracted"] != true)
                    .filter(|item| item["truncated"] != true)
                    .and_then(|item| item["text"].as_str())
                    .ok_or("Muse returned no complete title")?;
                return title_json(answer);
            }
            "approval/requested" | "userInput/requested" => {
                let command_id = uuid::Uuid::now_v7().to_string();
                let reply = if method == "userInput/requested" {
                    Some((
                        "userInput/cancel",
                        json!({
                            "sessionId":session,"commandId":command_id,"userInputId":params["userInputId"],
                            "reason":"T3 Code text generation cannot request user input."
                        }),
                    ))
                } else {
                    params["availableChoices"].as_array().into_iter().flatten()
                        .find(|choice| choice["decision"] == "denied")
                        .map(|choice| ("approval/decide", json!({
                            "sessionId":session,"commandId":command_id,"approvalId":params["approvalId"],
                            "requirementId":params["currentRequirementId"],"choiceId":choice["choiceId"]
                        })))
                };
                if let Some((method, params)) = reply {
                    let id = rpc.next_id();
                    let _ = rpc.request(
                        json!({"jsonrpc":"2.0","method":method,"id":id,"params":params}),
                        id,
                        Instant::now() + Duration::from_secs(2),
                        &mut active,
                    );
                }
                return Err("Muse requested an interactive action during title generation".into());
            }
            _ => {}
        }
    }
    Err("Muse title generation was stopped or timed out".into())
}

fn reasoning_effort<'a>(model: Option<&'a Value>, effort: &'a str) -> Option<&'a str> {
    let Some((model, variants)) =
        model.and_then(|model| model["variants"].as_array().map(|v| (model, v)))
    else {
        return Some(match effort {
            "low" | "medium" | "high" | "xhigh" | "max" => effort,
            _ => "high",
        });
    };
    let available = variants.iter().filter_map(Value::as_str).filter(|value| {
        matches!(
            *value,
            "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max" | "ultra"
        )
    });
    available
        .clone()
        .find(|value| *value == effort)
        .or_else(|| {
            available
                .clone()
                .find(|value| model["defaultReasoningEffort"] == *value)
        })
        .or_else(|| available.into_iter().next())
}
