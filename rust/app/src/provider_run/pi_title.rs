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
    mut command: Command,
    args: &[String],
    cwd: &Path,
    model: &str,
    thinking: Option<&str>,
    prompt: &str,
    stop: &AtomicBool,
) -> Result<Value, String> {
    command
        .current_dir(cwd)
        .args(["--mode", "rpc"])
        .args(args)
        .args(["--no-session", "--offline", "--no-extensions", "--no-tools"]);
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

pub(crate) fn launch_args(config: &Value) -> Result<Vec<String>, String> {
    if config.is_null() || config.as_array().is_some_and(Vec::is_empty) {
        return Ok(Vec::new());
    }
    let input = config
        .as_str()
        .filter(|input| !input.contains('\0'))
        .ok_or("Invalid Pi title launch arguments")?;
    let mut args = Vec::new();
    let mut tokens = tokenize_args(input).into_iter();
    while let Some(token) = tokens.next() {
        let (flag, inline) = token
            .split_once('=')
            .map_or((token.as_str(), None), |(flag, value)| (flag, Some(value)));
        match flag {
            "--theme" | "--use-theme" | "--thinking" | "--model" | "--provider" | "--models"
            | "--tools" | "-t" | "--exclude-tools" | "-xt" | "--extension" | "-e" | "--skill"
            | "--prompt-template" | "--session-dir" => {
                let value = inline
                    .map(str::to_owned)
                    .or_else(|| tokens.next())
                    .filter(|value| !value.is_empty() && !value.starts_with(['-', '@']))
                    .ok_or("Pi title launch option requires a value")?;
                if matches!(
                    flag,
                    "--theme"
                        | "--use-theme"
                        | "--thinking"
                        | "--model"
                        | "--provider"
                        | "--models"
                ) {
                    args.extend([flag.to_owned(), value]);
                }
            }
            "--offline"
            | "--no-tools"
            | "-nt"
            | "--no-extensions"
            | "-ne"
            | "--no-builtin-tools"
            | "-nbt"
            | "--no-skills"
            | "-ns"
            | "--no-context-files"
            | "-nc"
            | "--no-prompt-templates"
            | "-np"
            | "--no-themes"
            | "--verbose"
                if inline.is_none() =>
            {
                args.push(token)
            }
            _ => return Err("Unsupported Pi title launch option".into()),
        }
    }
    if args.iter().any(|arg| arg == "--provider") && !args.iter().any(|arg| arg == "--model") {
        return Err("Pi launch --provider requires --model".into());
    }
    Ok(args)
}

fn tokenize_args(input: &str) -> Vec<String> {
    let input = input.trim_start();
    let trimmed = input.trim_end();
    let input = if trimmed.ends_with('\\') {
        &input[..trimmed.len()
            + input[trimmed.len()..]
                .chars()
                .next()
                .map_or(0, char::len_utf8)]
    } else {
        trimmed
    };
    let mut words = Vec::new();
    let mut token = String::new();
    let mut quote = None;
    let mut quoted = false;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match quote {
            Some(active) if ch == active => quote = None,
            Some('"') if ch == '\\' && chars.peek().is_some_and(|ch| "\"\\$\x60".contains(*ch)) => {
                token.push(chars.next().unwrap());
            }
            Some(_) => token.push(ch),
            None if matches!(ch, '\'' | '"') => {
                quote = Some(ch);
                quoted = true;
            }
            None if " \t\n\r\u{000b}\u{000c}".contains(ch) => {
                if quoted || !token.is_empty() {
                    words.push(std::mem::take(&mut token));
                    quoted = false;
                }
            }
            None if ch == '\\'
                && chars
                    .peek()
                    .is_some_and(|ch| ch.is_whitespace() || "'\"".contains(*ch)) =>
            {
                token.push(chars.next().unwrap());
            }
            None => token.push(ch),
        }
    }
    if quoted || !token.is_empty() {
        words.push(token);
    }
    words
}
