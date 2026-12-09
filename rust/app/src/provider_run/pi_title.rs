use super::codex_fork::AppServer;
use serde_json::{Value, json};
use std::{
    path::Path,
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

/// A single Pi RPC conversation with tools, extensions and session persistence disabled.
pub(crate) fn generate(
    binary: &Path,
    cwd: &Path,
    model: &str,
    thinking: Option<&str>,
    prompt: &str,
    stop: &AtomicBool,
) -> Result<Value, String> {
    let mut command = Command::new(binary);
    command.current_dir(cwd).args([
        "--mode",
        "rpc",
        "--no-session",
        "--offline",
        "--no-extensions",
        "--no-tools",
    ]);
    for key in crate::serve::preview::RELAY_ENV {
        command.env_remove(key);
    }
    for key in [
        crate::serve::preview::TOKEN_ENV,
        "T3_MCP_URL",
        "T3_MCP_BEARER_TOKEN",
        "T3_PI_MCP_EXTENSION_PATH",
    ] {
        command.env_remove(key);
    }
    let mut rpc = AppServer::spawn(command)?;
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut ended = false;
    let mut failed = false;
    let mut request = |mut args: Value| -> Result<Value, String> {
        let id = rpc.next_id().to_string();
        args["id"] = json!(id);
        rpc.send(args)?;
        while !stop.load(Ordering::Acquire) && Instant::now() < deadline {
            let Some(mut event) = rpc.receive()? else {
                continue;
            };
            match event["type"].as_str() {
                Some("response") if event["id"] == id => {
                    return if event["success"] == true {
                        Ok(event["data"].take())
                    } else {
                        Err("Pi rejected a title RPC command".into())
                    };
                }
                Some("message_end") if event["message"]["role"] == "assistant" => {
                    failed = event["message"]["stopReason"] == "error";
                }
                Some("agent_settled") => ended = true,
                _ => {}
            }
        }
        Err("Pi title generation was stopped or timed out".into())
    };
    if model != "default" {
        let (provider, model_id) = model
            .split_once('/')
            .ok_or("Pi title models must use provider/model format")?;
        request(json!({"type":"set_model","provider":provider,"modelId":model_id}))?;
    }
    if let Some(thinking) = thinking.filter(|value| {
        matches!(
            *value,
            "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
        )
    }) {
        let _ = request(json!({"type":"set_thinking_level","level":thinking}));
    }
    request(json!({"type":"prompt","message":format!(
        "Return only a JSON object with a title string. Do not use tools or ask questions.\n\n{prompt}"
    )}))?;

    while !ended && !stop.load(Ordering::Acquire) && Instant::now() < deadline {
        let Some(event) = rpc.receive()? else {
            continue;
        };
        match event["type"].as_str() {
            Some("agent_settled") => ended = true,
            Some("message_end") if event["message"]["role"] == "assistant" => {
                failed = event["message"]["stopReason"] == "error";
            }
            _ => {}
        }
    }
    if failed || !ended {
        return Err("Pi title generation did not complete successfully".into());
    }
    let id = rpc.next_id().to_string();
    rpc.send(json!({"id":id,"type":"get_last_assistant_text"}))?;
    while !stop.load(Ordering::Acquire) && Instant::now() < deadline {
        if let Some(event) = rpc.receive()?
            && event["type"] == "response"
            && event["id"] == id
        {
            let text = event["data"]["text"]
                .as_str()
                .filter(|_| event["success"] == true)
                .ok_or("Pi returned no title")?
                .trim();
            let text = text
                .strip_prefix("```json")
                .and_then(|text| text.strip_suffix("```"))
                .unwrap_or(text);
            return serde_json::from_str(text)
                .map_err(|_| "Pi returned an invalid JSON title".into());
        }
    }
    Err("Pi title generation was stopped or timed out".into())
}
