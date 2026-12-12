//! Pi's newline-delimited RPC transport. Session files survive process exit.
use super::{
    Completed, Event, Turn,
    acp::{Connection, Failure, turn::prompt},
};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

pub(super) fn command(
    executable: &Path,
    environment: &[(String, String)],
) -> Result<Command, String> {
    let executable =
        super::binary_on_instance_path(super::Provider::Pi, executable.into(), environment)?;
    let executable = executable.as_path();
    let resolved = super::binary(executable).map(Command::new);
    #[cfg(windows)]
    if resolved.is_err() {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let shim = if executable == Path::new("pi") || executable == Path::new("pi.cmd") {
            std::env::split_paths(&path)
                .filter(|dir| dir.is_absolute())
                .map(|dir| dir.join("pi.cmd"))
                .find(|file| file.is_file())
        } else if executable.is_absolute()
            && executable
                .file_name()
                .is_some_and(|name| name.eq_ignore_ascii_case("pi.cmd"))
            && executable.is_file()
        {
            Some(executable.to_owned())
        } else {
            None
        };
        if let Some(shim) = shim {
            let modules = shim.with_file_name("node_modules");
            let entry = ["@earendil-works", "@mariozechner"]
                .into_iter()
                .map(|scope| modules.join(scope).join("pi-coding-agent/dist/cli.js"))
                .find(|file| file.is_file())
                .ok_or("Could not find the Pi npm launcher")?;
            let node =
                super::binary_on_instance_path(super::Provider::Pi, "node".into(), environment)?;
            let mut command = Command::new(super::binary(&node)?);
            command.arg(entry);
            return Ok(command);
        }
    }
    resolved
}

pub(super) fn run(
    turn: &Turn,
    active: impl FnMut() -> bool,
    mut emit: impl FnMut(&Event) -> Result<(), String>,
) -> Result<Completed, String> {
    let supervised = match turn.runtime_mode.as_str() {
        "full-access" => false,
        "approval-required" | "auto-accept-edits" => true,
        _ => return Err("Unsupported Pi runtime mode".into()),
    };
    if turn.prompt.len() > super::MAX_PROMPT_BYTES
        || (turn.prompt.trim().is_empty() && turn.images.is_empty())
    {
        return Err("Invalid provider prompt".into());
    }
    let mut command = command(&turn.executable, &turn.environment)?;
    command
        .current_dir(&turn.cwd)
        .args(["--mode", "rpc"])
        .args(&turn.launch_args);
    let extension = supervised
        .then(tempfile::tempdir)
        .transpose()
        .map_err(|_| "Could not stage the Pi approval extension")?;
    let probe = format!("t3-approval-{}", uuid::Uuid::new_v4());
    if let Some(extension) = &extension {
        let path = extension.path().join("approval.ts");
        let source = include_str!("pi_approval.ts")
            .replace("__T3_APPROVAL_PROBE__", &probe)
            .replace(
                "__T3_AUTO_ACCEPT_EDITS__",
                if turn.runtime_mode == "auto-accept-edits" {
                    "true"
                } else {
                    "false"
                },
            );
        std::fs::write(&path, source).map_err(|_| "Could not write the Pi approval extension")?;
        command.args(["--no-extensions", "--extension"]).arg(path);
    }
    if let Some(session) = &turn.resume {
        let path = Path::new(session);
        if !path.is_absolute() || !path.is_file() {
            return Err("Pi session file is unavailable".into());
        }
        command.arg("--session").arg(path);
    }
    turn.apply_environment(&mut command);
    let mut rpc = Connection::start(&mut command).map_err(|_| "Could not start Pi RPC")?;
    let active = RefCell::new(active);
    let active = || (active.borrow_mut())();
    let setup = Instant::now() + Duration::from_secs(60);
    let mut setup_request = |record| request(&mut rpc, record, setup, active);
    if let Some(model) = turn.model.as_deref().filter(|model| *model != "default") {
        let (provider, model) = model
            .split_once('/')
            .filter(|(p, m)| !p.is_empty() && !m.is_empty())
            .ok_or("Pi models must use provider/model format")?;
        setup_request(json!({"type":"set_model","provider":provider,"modelId":model}))?;
    }
    if let Some(level) = &turn.effort {
        setup_request(json!({"type":"set_thinking_level","level":level}))?;
    }
    if supervised {
        let commands = setup_request(json!({"type":"get_commands"}))?;
        if !commands["commands"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|command| command["name"] == probe && command["source"] == "extension")
        {
            return Err("Pi could not load the T3 approval extension".into());
        }
    }
    let state = setup_request(json!({"type":"get_state"}))?;
    let session = state["sessionFile"]
        .as_str()
        .filter(|file| Path::new(file).is_absolute())
        .ok_or("Pi returned no persisted session file")?
        .to_owned();
    if turn
        .resume
        .as_deref()
        .is_some_and(|previous| previous != session)
    {
        return Err("Pi resumed a different session file".into());
    }
    emit(&Event::Started(session.clone()))?;
    let images: Vec<_> = prompt(turn, "Pi")?
        .as_array()
        .into_iter()
        .flatten()
        .filter(|part| part["type"] == "image")
        .cloned()
        .collect();
    rpc.write(&json!({"type":"prompt","id":"t3-prompt","message":turn.prompt,"images":images}))
        .map_err(|error| failure("prompt", error))?;

    let deadline = Instant::now() + Duration::from_secs(24 * 60 * 60);
    let mut answer = String::new();
    loop {
        let message = match rpc.receive(deadline, active) {
            Ok(message) => message,
            Err(error @ Failure::Stopped(_)) => {
                let _ = request(
                    &mut rpc,
                    json!({"type":"abort"}),
                    Instant::now() + Duration::from_secs(2),
                    || true,
                );
                return Err(failure("prompt", error));
            }
            Err(error) => return Err(failure("prompt", error)),
        };
        match message["type"].as_str() {
            Some("response") if message["id"] == "t3-prompt" && message["success"] != true => {
                return Err("Pi rejected the prompt".into());
            }
            Some("extension_ui_request") if message["id"].is_string() => {
                let title = message["title"].as_str().unwrap_or_default();
                let prefix = format!("{probe}: ");
                let mut response =
                    json!({"type":"extension_ui_response","id":message["id"],"cancelled":true});
                if supervised
                    && message["method"] == "confirm"
                    && let Some(title) = title.strip_prefix(&prefix)
                {
                    let prompt = format!(
                        "{title}\n{}",
                        message["message"].as_str().unwrap_or_default()
                    );
                    let approved = super::approve(
                        turn,
                        &prompt,
                        &[
                            ("accept", "Allow once", "true"),
                            ("decline", "Deny", "false"),
                        ],
                        &active,
                    );
                    response = json!({"type":"extension_ui_response","id":message["id"],
                        "confirmed":approved.as_ref().is_ok_and(|value| value.as_deref() == Some("true"))});
                    if let Err(error) = approved
                        && error != super::CANCELED
                    {
                        return Err(error);
                    }
                }
                rpc.write(&response)
                    .map_err(|error| failure("extension dialog", error))?;
            }
            Some("message_start") if message["message"]["role"] == "assistant" => answer.clear(),
            Some("message_update") if message["assistantMessageEvent"]["type"] == "text_delta" => {
                if let Some(delta) = message["assistantMessageEvent"]["delta"].as_str() {
                    answer.push_str(delta);
                    emit(&Event::AssistantText(delta.into()))?;
                }
            }
            Some("message_end") if message["message"]["role"] == "assistant" => {
                match message["message"]["stopReason"].as_str() {
                    Some("error") => return Err("Pi reported a model error".into()),
                    Some("aborted") => return Err(super::CANCELED.into()),
                    _ => {}
                }
            }
            Some("agent_end") => break,
            _ => {}
        }
    }
    Ok(Completed {
        session_id: session,
        cursor: None,
        text: answer,
        completed_at: None,
        context_tokens: None,
        prompt_cache_expires_at: None,
    })
}

fn request(
    rpc: &mut Connection,
    mut record: Value,
    deadline: Instant,
    active: impl Fn() -> bool,
) -> Result<Value, String> {
    let kind = record["type"].as_str().expect("Pi command type").to_owned();
    record["id"] = json!(format!("t3-{kind}"));
    rpc.write(&record).map_err(|error| failure(&kind, error))?;
    loop {
        let message = rpc
            .receive(deadline, &active)
            .map_err(|error| failure(&kind, error))?;
        if message["type"] == "response" && message["id"] == record["id"] {
            return if message["success"] == true {
                Ok(message["data"].clone())
            } else {
                Err(format!("Pi RPC {kind} rejected"))
            };
        }
    }
}

fn failure(method: &str, error: Failure) -> String {
    match error {
        Failure::Stopped(_) => super::CANCELED.into(),
        _ => format!("Pi RPC {method} failed"),
    }
}

const VALUE_FLAGS: &[&str] = &[
    "--api-key",
    "--append-system-prompt",
    "--exclude-tools",
    "-xt",
    "--extension",
    "-e",
    "--model",
    "--models",
    "--name",
    "-n",
    "--prompt-template",
    "--provider",
    "--session-dir",
    "--skill",
    "--system-prompt",
    "--theme",
    "--thinking",
    "--tools",
    "-t",
    "--tui-mode",
    "--use-theme",
];
const BOOLEAN_FLAGS: &[&str] = &[
    "--approve",
    "-a",
    "--no-approve",
    "-na",
    "--no-builtin-tools",
    "-nbt",
    "--no-context-files",
    "-nc",
    "--no-extensions",
    "-ne",
    "--no-prompt-templates",
    "-np",
    "--no-skills",
    "-ns",
    "--no-themes",
    "--no-tools",
    "-nt",
    "--offline",
    "--verbose",
];
const RESERVED_FLAGS: &[&str] = &[
    "--continue",
    "-c",
    "--export",
    "--fork",
    "--help",
    "-h",
    "--list-models",
    "--mode",
    "--no-session",
    "--print",
    "-p",
    "--resume",
    "-r",
    "--session",
    "--session-id",
    "--version",
    "-v",
];

pub(super) fn tokenize_args(input: &str) -> Vec<String> {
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

pub(crate) fn launch_args(input: &str, supervised: bool) -> Result<Vec<String>, String> {
    if input.contains('\0') {
        return Err("Invalid Pi launch arguments".into());
    }
    let mut tokens = tokenize_args(input)
        .into_iter()
        .flat_map(|token| {
            if let Some((name, value)) = token.split_once('=') {
                if VALUE_FLAGS.contains(&name) {
                    return vec![name.to_owned(), value.to_owned()];
                }
            }
            vec![token]
        })
        .peekable();
    let mut args = Vec::new();
    let mut has_provider = false;
    let mut has_model = false;
    while let Some(token) = tokens.next() {
        let flag = token
            .split_once('=')
            .map_or(token.as_str(), |(name, _)| name);
        if RESERVED_FLAGS.contains(&flag) || flag == "--" {
            return Err("Pi launch arguments cannot change T3's RPC or session settings".into());
        }
        if VALUE_FLAGS.contains(&token.as_str()) {
            let value = tokens.next().ok_or("Pi launch option requires a value")?;
            has_provider |= token == "--provider";
            has_model |= token == "--model";
            if !supervised || !matches!(token.as_str(), "-e" | "--extension") {
                args.extend([token, value]);
            }
        } else if BOOLEAN_FLAGS.contains(&token.as_str()) || token.starts_with("--") {
            let takes_value = !BOOLEAN_FLAGS.contains(&token.as_str()) && !token.contains('=');
            args.push(token);
            if takes_value
                && tokens
                    .peek()
                    .is_some_and(|value| !value.starts_with(['-', '@']))
            {
                args.extend(tokens.next());
            }
        } else {
            return Err("Invalid Pi launch argument or positional prompt".into());
        }
    }
    if has_provider && !has_model {
        return Err("Pi launch --provider requires --model".into());
    }
    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_args_keep_quoted_and_extension_options_without_overriding_sessions() {
        let flags = r#"--provider=demo --model="my model" --extension='plugin path' --offline"#;
        assert_eq!(
            launch_args(flags, true).unwrap(),
            ["--provider", "demo", "--model", "my model", "--offline"]
        );
        assert_eq!(
            launch_args(flags, false).unwrap(),
            [
                "--provider",
                "demo",
                "--model",
                "my model",
                "--extension",
                "plugin path",
                "--offline"
            ]
        );
        for invalid in [
            "--session=elsewhere",
            "--mode rpc",
            "--provider=demo",
            "prompt",
            "-- --verbose",
        ] {
            assert!(launch_args(invalid, false).is_err());
        }
    }
}
