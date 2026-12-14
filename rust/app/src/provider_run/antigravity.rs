//! One Antigravity turn over ACP (`agy acp`): a port of the turn path of Node's Antigravity
//! adapter (orchestration-v2/Adapters/AntigravityAdapterV2.ts over provider-acp, with
//! antigravityAuthSupport.ts and acp/AntigravityAcpSupport.ts), adapted from Ferrum's
//! `local_services/provider_turns/acp.rs` and `provider_status/antigravity_text.rs` (MIT,
//! Portions Copyright T3 Tools Inc.).
//!
//! Each turn prepares the instance's private profile (its own `GEMINI_HOME`, the sign-in
//! settings and a browser that only reports the sign-in URL), starts `agy acp` with a cleared
//! environment, checks the runtime's version, authenticates with the configured method, opens or
//! resumes the thread's session, selects its model, thinking level and mode, prompts, and stops
//! the agent when the prompt ends. What the session reports (account, models, modes, commands)
//! goes to the provider's status.
//!
//! Not ported yet: in-app Google sign-in (a turn that needs one fails and marks the account
//! signed out), interactive approvals (what agy would ask the user is refused), file reads served
//! to the agent, T3's MCP server and its tools, sub-agents and background work outliving the
//! prompt, steering, prompt inactivity, the pull-request linking prompt, usage, and on Windows
//! the user's skills and rules linked into the profile.
use super::{
    AntigravityLaunch, Completed, Event, Turn,
    acp::{
        Connection, ERROR_OUTPUT, Failure, Incoming, OUTPUT, initialize_params,
        turn::{State, approval_outcome, prompt, select_values, unfinished_stop_message},
    },
};
use crate::provider_status::{
    ANTIGRAVITY_DEFAULT_MODEL, AntigravityAuth, AntigravityExecutable,
    antigravity_command_candidates, antigravity_executable, antigravity_profile,
    antigravity_runtime_refusal, antigravity_session_started, antigravity_session_update,
    antigravity_sign_in_required,
};
use serde_json::{Map, Value, json};
use std::{
    io::{Read, Seek, SeekFrom},
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const SETUP_TIMEOUT: Duration = Duration::from_secs(60);
const TURN_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);
/// How long a Stop waits for agy to answer its cancelled prompt (`wait-for-prompt`).
const STOP_CONFIRM_TIMEOUT: Duration = Duration::from_secs(15);
const PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(30);
const AUTH_REQUIRED: i64 = -32000;
const INTERNAL_ERROR: i64 = -32603;
const INVALID_PARAMS: i64 = -32602;
const CANCELED: &str = "Provider turn canceled";
/// A session that could not open because the account is signed out.
const SIGN_IN_REQUIRED: &str = "Sign in to Antigravity in Settings before you continue.";
/// A prompt refused for a sign-in (`antigravityPromptFailure`).
const SIGN_IN: &str = "The provider needs you to sign in. Sign in from its provider settings or with its own CLI or app, then retry the turn.";
const FAILED: &str = "Provider turn failed.";
const CLOSED: &str = "The provider event stream closed unexpectedly. Retry the turn; if it keeps failing, check the provider and server logs.";
const NODE_REQUIRED: &str = "Antigravity sign-in requires Node.js. Install Node.js and make sure node is on PATH, then retry.";
/// `ANTIGRAVITY_AUTH_BROWSER_MARKER`: what the browser helper writes before the URL.
const AUTH_URL_MARKER: &str = "__T3_ANTIGRAVITY_AUTH_URL__";
/// What agy prints when it wants a sign-in.
const AUTH_URL_LINE: &str = "Open the following link to authenticate the ACP server: ";
const BROWSER_PREFLIGHT_URL: &str = "https://example.invalid/t3-antigravity-browser-preflight";
/// The empty value of a select option (`ACP_EMPTY_OPTION_VALUE`).
const EMPTY_OPTION_VALUE: &str = "_t3/empty";
/// `removedEnvironmentKeys`: what agy must not inherit, compared case-insensitively.
pub(crate) const REMOVED_ENV: [&str; 18] = [
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_LOCATION",
    "GOOGLE_CLOUD_QUOTA_PROJECT",
    "GOOGLE_GENAI_USE_VERTEXAI",
    "GCLOUD_PROJECT",
    "CLOUDSDK_CORE_PROJECT",
    "AGY_ACP_CCPA_PROJECT",
    "AGY_ACP_ENABLE_OAUTH",
    "GEMINI_HOME",
    "AGY_ACP_FORCE_FILE_STORAGE",
    "AGY_CLI_DISABLE_AUTO_UPDATE",
    "BROWSER",
    "PYTHONUNBUFFERED",
    "ELECTRON_RUN_AS_NODE",
    "CHROME_CRASHPAD_PIPE_NAME",
];

pub(super) fn run(
    turn: &Turn,
    active: impl FnMut() -> bool,
    mut emit: impl FnMut(&Event) -> Result<(), String>,
) -> Result<Completed, String> {
    let launch = turn
        .antigravity
        .as_ref()
        .ok_or("Antigravity turns need their instance")?;
    let active = std::cell::RefCell::new(active);
    let active = &|| (active.borrow_mut())();
    let emit: &mut dyn FnMut(&Event) -> Result<(), String> = &mut emit;
    let auth = AntigravityAuth::of(&launch.config);
    if let Some(issue) = auth.config_issue() {
        return Err(issue.into());
    }
    let base = launch.dir.parent().unwrap_or(&launch.dir);
    let executable =
        antigravity_executable(base, launch.config["binaryPath"].as_str().unwrap_or(""), &turn.environment)?;
    if let Some(refusal) = executable
        .version
        .as_deref()
        .and_then(|version| antigravity_runtime_refusal(version, &executable))
    {
        return Err(refusal);
    }
    let profile = antigravity_profile(&launch.dir, &launch.instance);
    let agent = connect(&executable, &profile, "antigravity-acp".as_ref(), &turn.cwd, &auth, &turn.environment, Some(turn))?;
    let mut session = Session {
        agent,
        launch,
        setup: Setup::default(),
        active,
        deadline: Instant::now() + SETUP_TIMEOUT,
    };
    if let Err(error) = session.open(turn, &executable, &auth, true) {
        if error == SIGN_IN_REQUIRED {
            antigravity_sign_in_required(&launch.dir, &launch.instance, &launch.config);
        }
        return Err(error);
    }
    emit(&Event::Started(session.setup.session.clone()))?;
    session.configure(turn)?;
    let id = session
        .agent
        .send(
            "session/prompt",
            json!({"sessionId":session.setup.session,"prompt":prompt(turn, "Antigravity")?}),
        )
        .map_err(|error| prompt_failure(&error))?;
    let session_id = session.setup.session.clone();
    let cwd = turn.cwd.display().to_string();
    let mut turn_state = Prompt {
        state: State::default(),
        emit,
        launch,
        turn,
        session: &session_id,
        active,
        cwd: &cwd,
        stopping: false,
    };
    let result = session.agent.wait_for(
        id,
        Instant::now() + TURN_TIMEOUT,
        active,
        |connection, incoming| turn_state.handle(connection, incoming),
    );
    if matches!(&result, Err(Failure::Stopped(reason)) if reason == "canceled") {
        // `wait-for-prompt`: agy saves what the turn did once it answers its cancelled prompt.
        let _ = session
            .agent
            .notify("session/cancel", json!({"sessionId":session_id}));
        turn_state.stopping = true;
        let _ = session.agent.wait_for(
            id,
            Instant::now() + STOP_CONFIRM_TIMEOUT,
            || true,
            |connection, incoming| turn_state.handle(connection, incoming),
        );
    }
    turn_state.state.flush(&mut turn_state.emit)?;
    if let Some(model) = executed_model(&profile, &session_id) {
        (turn_state.emit)(&Event::Model(model))?;
    }
    let result = result.map_err(|error| {
        if matches!(&error, Failure::Error(error) if sign_in_required(error))
            || matches!(&error, Failure::Stopped(reason) if reason == SIGN_IN_REQUIRED)
        {
            antigravity_sign_in_required(&launch.dir, &launch.instance, &launch.config);
        }
        match error {
            Failure::Stopped(reason) if reason == "canceled" => CANCELED.to_owned(),
            Failure::Stopped(reason) => reason,
            other => prompt_failure(&other),
        }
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

/// Node's `readAntigravityExecutedModel`: the model on the latest `PLANNER_RESPONSE` since the
/// last user prompt in the session's transcript tail. agy reports it only there, not over ACP.
fn executed_model(profile: &Path, session: &str) -> Option<String> {
    const TAIL: u64 = 256 * 1024;
    if session.is_empty()
        || session.len() > 64
        || !session.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return None;
    }
    let mut path = profile.canonicalize().ok()?;
    for segment in ["antigravity-acp", "brain", session, ".system_generated", "logs", "transcript.jsonl"] {
        path.push(segment);
        // The agent writes here: a link would let it point the read anywhere.
        if std::fs::symlink_metadata(&path).ok()?.is_symlink() {
            return None;
        }
    }
    if !path.is_file() {
        return None;
    }
    let mut file = std::fs::File::open(&path).ok()?;
    let start = file.metadata().ok()?.len().saturating_sub(TAIL);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut tail = Vec::new();
    file.take(TAIL).read_to_end(&mut tail).ok()?;
    for line in String::from_utf8_lossy(&tail).lines().rev() {
        let Ok(step) = serde_json::from_str::<Value>(line) else { continue };
        if !step["step_index"].is_u64() {
            continue;
        }
        match step["type"].as_str() {
            Some("USER_INPUT") => return None,
            Some("PLANNER_RESPONSE") => {
                if let Some(model) = step["model"].as_str().map(str::trim).filter(|model| !model.is_empty()) {
                    return Some(model.to_owned());
                }
            }
            _ => {}
        }
    }
    None
}

pub(crate) fn generate_title(
    dir: &Path, instance: &str, launch: &super::title_launch::Launch, selection: &Value, model: &str, prompt: &str,
    stop: &std::sync::atomic::AtomicBool,
) -> Result<Value, String> {
    let config = &launch.config;
    let profile = antigravity_profile(dir, instance);
    for (name, key) in [("hooks.json", "hooks"), ("mcp_config.json", "mcpServers")] {
        use std::io::Read;
        let path = profile.join("config").join(name);
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.to_string()),
        };
        if !metadata.is_file() || metadata.len() > 64_000 {
            return Err("Could not verify Antigravity title configuration".into());
        }
        let mut bytes = Vec::new();
        std::fs::File::open(path).and_then(|file| file.take(64_001).read_to_end(&mut bytes))
            .map_err(|error| error.to_string())?;
        if bytes.len() > 64_000 {
            return Err("Could not verify Antigravity title configuration".into());
        }
        if !bytes.iter().all(u8::is_ascii_whitespace) {
            let json: Value = serde_json::from_slice(&bytes)
                .map_err(|_| "Could not verify Antigravity title configuration")?;
            if !json.get(key).unwrap_or(&json).as_object().is_some_and(Map::is_empty) {
                return Err("Antigravity title generation requires a profile without hooks or MCP servers".into());
            }
        }
    }
    let auth = AntigravityAuth::of(config);
    if let Some(issue) = auth.config_issue() {
        return Err(issue.into());
    }
    let executable = antigravity_executable(
        dir.parent().unwrap_or(dir), &launch.executable.to_string_lossy(), &launch.environment,
    )?;
    let workspace = tempfile::tempdir().map_err(|error| error.to_string())?;
    let cwd = workspace.path().canonicalize().map_err(|error| error.to_string())?;
    private_dir(&profile)?;
    let data = tempfile::Builder::new().prefix("t3-title-").tempdir_in(&profile)
        .map_err(|error| error.to_string())?;
    // agy resolves the app-data directory under its profile. A private directory means no
    // title prompt gets saved alongside the user's conversations.
    let app_data = data.path().file_name().ok_or("Invalid Antigravity title directory")?;
    let agent = connect(&executable, &profile, app_data, &cwd, &auth, &launch.environment, None)?;
    let deadline = Instant::now() + SETUP_TIMEOUT;
    let active = || !stop.load(std::sync::atomic::Ordering::Acquire) && Instant::now() < deadline;
    let turn = Turn {
        provider: super::Provider::Antigravity, executable: executable.path.clone(), cwd,
        model: Some(model.to_owned()), effort: None, service_tier: None,
        runtime_mode: "approval-required".into(), plan: false, preview_thread_id: None, prompt: String::new(), resume: None,
        fork_session: false, resume_cursor: None, images: vec![], delivery_scope: None,
        preview: None, skill_state_dir: None, user_mcp_servers: Vec::new(), antigravity: None, instance: None,
        environment: launch.environment.clone(), launch_args: vec![], local_acp: None, cursor: None,
    };
    let launch = AntigravityLaunch {
        dir: dir.to_owned(), instance: instance.to_owned(), config: config.clone(),
        options: selection["options"].as_array().into_iter().flatten()
            .filter_map(|option| Some((option["id"].as_str()?.to_owned(), option["value"].as_str()?.to_owned())))
            .collect(),
    };
    let mut session = Session { agent, launch: &launch, setup: Setup::default(), active: &active, deadline };
    session.open(&turn, &executable, &auth, false)?;
    session.configure(&turn)?;
    let session_id = session.setup.session.clone();
    let mut text = String::new();
    let result = session.agent.request_while("session/prompt", json!({"sessionId":session_id,
        "prompt":[{"type":"text","text":format!(
            "Use only the input below. Do not use tools, access files, run commands, or ask questions. Return only a JSON object with a title string.\n\n{prompt}"
        )}]}), deadline, active, |connection, incoming| {
        match incoming {
            Incoming::Request { id, .. } => {
                connection.decline(id)?;
                return Err(Failure::Stopped("Antigravity requested a tool or user input during title generation".into()));
            }
            Incoming::Notification { method, params }
                if method == "session/update" && params["sessionId"] == session_id =>
            {
                let update = &params["update"];
                match update["sessionUpdate"].as_str() {
                    Some("tool_call" | "tool_call_update") => {
                        return Err(Failure::Stopped("Antigravity attempted tool work during title generation".into()));
                    }
                    Some("agent_message_chunk") if update["content"]["type"] == "text" => {
                        text.push_str(update["content"]["text"].as_str().unwrap_or(""));
                        if text.len() > 64 * 1024 {
                            return Err(Failure::Stopped("Antigravity title output exceeded its limit".into()));
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        Ok(())
    }).map_err(|error| match error {
        Failure::Stopped(reason) => reason,
        other => prompt_failure(&other),
    })?;
    if result["stopReason"] != "end_turn" {
        return Err("Antigravity title generation did not complete".into());
    }
    drop(session);
    let mut directories = vec![turn.cwd.clone()];
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(directory).map_err(|error| error.to_string())? {
            let entry = entry.map_err(|error| error.to_string())?;
            let path = entry.path();
            let allowed = [".agents", ".agents/skills", ".gemini", ".gemini/skills"]
                .iter().any(|allowed| path == turn.cwd.join(allowed));
            if !allowed || !entry.file_type().map_err(|error| error.to_string())?.is_dir() {
                return Err("Antigravity wrote files during title generation".into());
            }
            directories.push(path);
        }
    }
    serde_json::from_str(text.trim()).map_err(|_| "Antigravity returned an invalid title".into())
}

fn connect(
    executable: &AntigravityExecutable, profile: &Path, app_data: &std::ffi::OsStr,
    cwd: &Path, auth: &AntigravityAuth, environment_overrides: &[(String, String)], turn: Option<&super::Turn>,
) -> Result<Connection, String> {
    let mut inherited: std::collections::BTreeMap<String, String> = std::env::vars()
        .map(|(key, value)| (if cfg!(windows) { key.to_ascii_uppercase() } else { key }, value))
        .collect();
    inherited.extend(environment_overrides.iter().cloned());
    inherited.retain(|key, _| {
        if turn.is_none() {
            !super::title_forbidden_env(key)
        } else {
            !crate::serve::preview::RELAY_ENV.iter().any(|name| key.eq_ignore_ascii_case(name))
                && !key.eq_ignore_ascii_case(crate::serve::preview::TOKEN_ENV)
        }
    });
    let inherited: Vec<_> = inherited.into_iter().collect();
    let browser = prepare_profile(profile, &inherited, auth)?;
    let mut command = Command::new(&executable.path);
    command.args(["acp", "--gemini-dir"]).arg(profile)
        .arg("--app-data-dir").arg(app_data).current_dir(cwd)
        .env_clear().envs(environment(&inherited, profile, auth, &browser, ca_bundle(&inherited)));
    if let Some(turn) = turn {
        turn.mark_preview_owner(&mut command);
    }
    Connection::start_with(&mut command, true)
        .map_err(|error| format!("Antigravity could not start: {error}"))
}

// ---------------------------------------------------------------------------
// The profile and the environment

/// `browserHelperSource`: Antigravity's browser, which only reports the URL it was asked to open.
fn browser_helper_source() -> String {
    format!(
        "process.stderr.on(\"error\",()=>process.exit(0)).write(\"{AUTH_URL_MARKER}\"+JSON.stringify(process.argv[1])+\"\\n\",()=>process.exit(0))"
    )
}

/// `quoteBrowserArgument`.
fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

/// The `BROWSER` command (`prepareAntigravityProfile`): Node running the helper, each part
/// quoted. The command must not hold agy's list separator, nor the helper a line break or `%s`.
fn browser_command(node: &str) -> Result<String, String> {
    let helper = if cfg!(windows) {
        node.replace('\\', "/")
    } else {
        node.to_owned()
    };
    let source = browser_helper_source();
    let command = [helper.as_str(), "-e", source.as_str(), "--", "%s"]
        .map(quote)
        .join(" ");
    let separator = if cfg!(windows) { ';' } else { ':' };
    if command.contains(separator) || helper.contains(['\r', '\n', '\0']) || helper.contains("%s") {
        return Err(
            "The T3 runtime path cannot be used to suppress Antigravity browser launches.".into(),
        );
    }
    Ok(command)
}

/// `resolveAntigravityCaBundle`: a CA bundle for agy's bundled Python, on Linux only.
pub(crate) fn ca_bundle(inherited: &[(String, String)]) -> Option<String> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let nix = inherited
        .iter()
        .find(|(key, _)| key == "NIX_SSL_CERT_FILE")
        .map(|(_, value)| value.clone());
    [
        nix,
        Some("/etc/ssl/certs/ca-bundle.crt".into()),
        Some("/etc/ssl/certs/ca-certificates.crt".into()),
        Some("/etc/pki/tls/certs/ca-bundle.crt".into()),
        Some("/etc/ssl/cert.pem".into()),
    ]
    .into_iter()
    .flatten()
    .find(|candidate| Path::new(candidate).is_absolute() && Path::new(candidate).exists())
}

/// `antigravityEnvironment`: the inherited environment without what agy must not see, the
/// credential for the sign-in method, and the profile's own settings.
fn environment(
    inherited: &[(String, String)],
    profile: &Path,
    auth: &AntigravityAuth,
    browser: &str,
    ca_bundle: Option<String>,
) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = inherited
        .iter()
        // Windows treats environment keys as case-insensitive: aliases go too.
        .filter(|(key, _)| !REMOVED_ENV.contains(&key.to_uppercase().as_str()))
        .cloned()
        .collect();
    let has = |name: &str| inherited.iter().any(|(key, _)| key == name);
    let mut set = |key: &str, value: String| {
        env.retain(|(existing, _)| existing != key);
        env.push((key.to_owned(), value));
    };
    if !auth.api_key.is_empty() {
        match auth.method.as_str() {
            "gemini-api-key" => set("GEMINI_API_KEY", auth.api_key.clone()),
            "agent-platform" => set("GOOGLE_API_KEY", auth.api_key.clone()),
            _ => {}
        }
    }
    if let Some(bundle) = ca_bundle
        && !has("SSL_CERT_FILE")
        && !has("SSL_CERT_DIR")
    {
        set("SSL_CERT_FILE", bundle);
    }
    // The 1.5 CLI keeps Google sign-ins in one OS keyring entry for every profile unless it
    // believes it runs over SSH.
    if auth.method == "oauth-personal" {
        let ssh = inherited
            .iter()
            .find(|(key, value)| key == "SSH_CONNECTION" && !value.is_empty())
            .map_or_else(
                || "127.0.0.1 0 127.0.0.1 0".to_owned(),
                |(_, value)| value.clone(),
            );
        set("SSH_CONNECTION", ssh);
    }
    env.push(("GEMINI_HOME".into(), profile.display().to_string()));
    env.push(("AGY_ACP_FORCE_FILE_STORAGE".into(), "1".into()));
    // agy's troubleshooting docs specify "true"; the interactive CLI keeps self-updating with "1".
    env.push(("AGY_CLI_DISABLE_AUTO_UPDATE".into(), "true".into()));
    env.push(("BROWSER".into(), browser.to_owned()));
    env.push(("PYTHONUNBUFFERED".into(), "1".into()));
    env.push(("ELECTRON_RUN_AS_NODE".into(), "1".into()));
    env
}

/// `antigravityProfileSettings`.
fn profile_settings(auth: &AntigravityAuth) -> String {
    let mut settings = Map::new();
    settings.insert("auth".into(), json!({"type":auth.method}));
    let mut gcp = Map::new();
    if !auth.gcp_project.is_empty() {
        gcp.insert("project".into(), json!(auth.gcp_project));
    }
    if !auth.gcp_location.is_empty() {
        gcp.insert("location".into(), json!(auth.gcp_location));
    }
    if !gcp.is_empty() {
        settings.insert("gcp".into(), Value::Object(gcp));
    }
    format!("{}\n", Value::Object(settings))
}

fn private_dir(directory: &Path) -> Result<(), String> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        builder.mode(0o700);
        builder
            .create(directory)
            .map_err(|_| "The Antigravity profile directory could not be created.")?;
        return std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))
            .map_err(|_| "The Antigravity profile directory permissions could not be set.".into());
    }
    #[cfg(not(unix))]
    builder
        .create(directory)
        .map_err(|_| "The Antigravity profile directory could not be created.".into())
}

/// `linkAntigravityUserConfig` on Unix: the user's global skills and rules, linked into the
/// private profile. A failure leaves them unlinked.
#[cfg(unix)]
fn link_user_config(profile: &Path) {
    let Some(user) = std::env::home_dir().map(|home| home.join(".gemini")) else {
        return;
    };
    for relative in [
        "config/skills",
        "antigravity-cli/skills",
        "AGENTS.md",
        "GEMINI.md",
        "config/skills.json",
        "config/mcp_config.json",
    ] {
        let link = profile.join(relative);
        let target = user.join(relative);
        let linked = (|| -> std::io::Result<()> {
            let existing = std::fs::read_link(&link).ok();
            if !target.exists() {
                if existing.is_some() {
                    std::fs::remove_file(&link)?;
                }
                return Ok(());
            }
            if existing.as_deref() == Some(target.as_path()) {
                return Ok(());
            }
            if existing.is_some() {
                std::fs::remove_file(&link)?;
            } else if link.exists() {
                // The user's own file in the profile stays.
                return Ok(());
            }
            if let Some(parent) = link.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::os::unix::fs::symlink(&target, &link)
        })();
        // Node only logs a failure.
        drop(linked);
    }
}

/// Not ported: Windows links folders with junctions and copies the rule files.
#[cfg(not(unix))]
fn link_user_config(_profile: &Path) {}

/// `prepareAntigravityProfile`: the browser command (checked first by running it), the private
/// profile and its sign-in settings. Returns the browser command.
fn prepare_profile(
    profile: &Path,
    inherited: &[(String, String)],
    auth: &AntigravityAuth,
) -> Result<String, String> {
    let node = antigravity_command_candidates("node")
        .into_iter()
        .next()
        .ok_or(NODE_REQUIRED)?;
    let browser = browser_command(&node.display().to_string())?;
    let mut preflight = Command::new(&node);
    preflight
        .args(["-e", &browser_helper_source(), "--", BROWSER_PREFLIGHT_URL])
        .env_clear()
        .envs(environment(inherited, profile, auth, &browser, None))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let unverified = || "Antigravity browser suppression could not be verified.".to_owned();
    let mut child = preflight.spawn().map_err(|_| unverified())?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() < PREFLIGHT_TIMEOUT => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("Antigravity browser suppression verification timed out.".into());
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(unverified());
            }
        }
    }
    let output = child.wait_with_output().map_err(|_| unverified())?;
    let expected = format!("{AUTH_URL_MARKER}\"{BROWSER_PREFLIGHT_URL}\"\n");
    if !output.status.success()
        || !output.stdout.is_empty()
        || output.stderr.len() > 4_096
        || output.stderr != expected.as_bytes()
    {
        return Err(unverified());
    }
    let acp = profile.join("antigravity-acp");
    private_dir(profile)?;
    private_dir(&acp)?;
    std::fs::write(acp.join("settings.json"), profile_settings(auth))
        .map_err(|_| "The Antigravity profile settings could not be written.")?;
    link_user_config(profile);
    Ok(browser)
}

// ---------------------------------------------------------------------------
// The session

/// `isAntigravitySignInRequiredError`.
fn sign_in_required(error: &Value) -> bool {
    error["code"] == AUTH_REQUIRED
        || (error["code"] == INTERNAL_ERROR
            && error["message"]
                .as_str()
                .is_some_and(|message| message.starts_with("No browser is available here")))
}

/// A line agy wrote outside JSON-RPC that asks for a sign-in: its own link, or the browser
/// helper's report.
fn asks_sign_in(method: &str, params: &Value) -> bool {
    let line = params["line"].as_str().unwrap_or("");
    (method == OUTPUT && line.starts_with(AUTH_URL_LINE))
        || ((method == OUTPUT || method == ERROR_OUTPUT) && line.starts_with(AUTH_URL_MARKER))
}

/// What a failed setup request says.
fn setup_failure(method: &str, error: &Failure) -> String {
    match error {
        Failure::Error(error) if sign_in_required(error) => SIGN_IN_REQUIRED.into(),
        Failure::Error(error) => error["message"]
            .as_str()
            .filter(|message| !message.trim().is_empty())
            .map_or_else(|| FAILED.to_owned(), str::to_owned),
        Failure::TimedOut => format!("{method} timed out waiting for RPC response"),
        Failure::Closed => CLOSED.into(),
        Failure::Stopped(reason) if reason == "canceled" => CANCELED.into(),
        Failure::Stopped(reason) => reason.clone(),
    }
}

/// `antigravityPromptFailure`.
fn prompt_failure(error: &Failure) -> String {
    match error {
        Failure::Error(error) if error["code"] == AUTH_REQUIRED => SIGN_IN.into(),
        Failure::Error(_) => FAILED.into(),
        Failure::TimedOut => "session/prompt timed out waiting for RPC response".into(),
        Failure::Closed => CLOSED.into(),
        Failure::Stopped(_) => CANCELED.into(),
    }
}

/// `initialize` as Node's client sends it for Antigravity.
fn initialize() -> Value {
    let mut params = initialize_params("t3-code");
    let info = json!({"name":"t3-code","title":"Appz Studio","version":env!("CARGO_PKG_VERSION")});
    params["info"] = info.clone();
    params["clientInfo"] = info;
    params
}

/// What agy said of its session.
#[derive(Default)]
struct Setup {
    session: String,
    options: Vec<Value>,
    modes: Vec<String>,
    current_mode: Option<String>,
    current_model: Option<String>,
}

impl Setup {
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
        if let Some(model) = setup["models"]["currentModelId"].as_str() {
            self.current_model = Some(model.to_owned());
        }
    }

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

    fn option(&self, matches: impl Fn(&Value) -> bool) -> Option<Value> {
        self.options
            .iter()
            .find(|option| matches(option) && option["type"] == "select")
            .cloned()
    }

    fn model_option(&self) -> Option<Value> {
        self.option(|option| option["id"] == "model")
    }

    fn mode_option(&self) -> Option<Value> {
        self.option(|option| option["category"] == "mode")
    }
}

struct Session<'a> {
    agent: Connection,
    launch: &'a AntigravityLaunch,
    setup: Setup,
    active: &'a dyn Fn() -> bool,
    deadline: Instant,
}

impl Session<'_> {
    /// A setup request; `options` takes the options its result lists. A line asking for a
    /// sign-in ends it: agy would wait for the browser.
    fn call(&mut self, method: &str, params: Value, options: bool) -> Result<Value, Failure> {
        let setup = &mut self.setup;
        let result = self.agent.request_while(
            method,
            params,
            self.deadline,
            self.active,
            |connection, incoming| match incoming {
                Incoming::Request { id, .. } => connection.decline(id),
                Incoming::Notification { method, params } if asks_sign_in(&method, &params) => {
                    Err(Failure::Stopped(SIGN_IN_REQUIRED.into()))
                }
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

    /// Initializes agy, refuses a runtime that cannot serve Appz Studio, authenticates with the
    /// configured method (`authenticateEagerly`), and opens or resumes the thread's session.
    fn open(
        &mut self,
        turn: &Turn,
        executable: &AntigravityExecutable,
        auth: &AntigravityAuth,
        publish_status: bool,
    ) -> Result<(), String> {
        let initialized = self
            .call("initialize", initialize(), false)
            .map_err(|error| setup_failure("initialize", &error))?;
        if let Some(refusal) = initialized["agentInfo"]["version"]
            .as_str()
            .and_then(|version| antigravity_runtime_refusal(version, executable))
        {
            return Err(refusal);
        }
        self.call("authenticate", json!({"methodId":auth.method}), false)
            .map_err(|error| setup_failure("authenticate", &error))?;
        let cwd = turn.cwd.display().to_string();
        // Antigravity takes http entries without advertising them (Node's `acceptsUnadvertisedHttpMcp`).
        let mcp_servers = super::local_acp::session_servers(turn, &initialized, true)?;
        let resumed = match &turn.resume {
            Some(session) => {
                if initialized["agentCapabilities"]["sessionCapabilities"]["resume"].is_null() {
                    return Err(
                        "ACP agent does not advertise session/load or session/resume support"
                            .into(),
                    );
                }
                self.setup.session = session.clone();
                let params = json!({"sessionId":session,"cwd":cwd,"mcpServers":mcp_servers});
                let result = self
                    .call("session/resume", params, false)
                    .map_err(|error| setup_failure("session/resume", &error))?;
                self.setup.note(&result);
                result
            }
            None => {
                let created = self
                    .call("session/new", json!({"cwd":cwd,"mcpServers":mcp_servers}), false)
                    .map_err(|error| setup_failure("session/new", &error))?;
                self.setup.session = created["sessionId"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .ok_or("ACP session/new returned no sessionId")?
                    .to_owned();
                self.setup.note(&created);
                created
            }
        };
        if publish_status {
            antigravity_session_started(
                &self.launch.dir, &self.launch.instance, &self.launch.config,
                &initialized, &resumed, &cwd, turn.resume.is_some(),
            );
        }
        Ok(())
    }

    fn set_option(&mut self, id: &str, value: &str) -> Result<(), Failure> {
        let params = json!({"sessionId":self.setup.session,"configId":id,"value":value});
        self.call("session/set_config_option", params, true)
            .map(drop)
    }

    /// The thread's model (`applyAntigravityAcpModelSelection`), its other options (its thinking
    /// level), then the session mode for the runtime mode.
    fn configure(&mut self, turn: &Turn) -> Result<(), String> {
        self.model(turn.model.as_deref().map_or("", str::trim))?;
        for (id, value) in &self.launch.options {
            let value = if value == EMPTY_OPTION_VALUE {
                ""
            } else {
                value
            };
            let Some(option) = self.setup.option(|option| option["id"] == id.as_str()) else {
                continue;
            };
            if option["category"] == "model"
                || option["currentValue"] == value
                || !select_values(&option).contains(&value)
            {
                continue;
            }
            match self.set_option(id, value) {
                // A per-model refusal keeps agy's value.
                Err(Failure::Error(error)) if error["code"] == INVALID_PARAMS => {}
                other => {
                    other.map_err(|error| setup_failure("session/set_config_option", &error))?
                }
            }
        }
        self.mode(&turn.runtime_mode)
            .map_err(|error| setup_failure("session/set_config_option", &error))
    }

    /// `applyAntigravityAcpModelSelection`: the default keeps the session's model; a model the
    /// session lists is selected, as is an older id of a listed family (`gemini-3.8-flash-high`
    /// for `gemini-3.8-flash`); any other is unavailable.
    fn model(&mut self, requested: &str) -> Result<(), String> {
        if requested.is_empty() || requested == ANTIGRAVITY_DEFAULT_MODEL {
            return Ok(());
        }
        let unavailable = || {
            format!(
                "Antigravity model '{requested}' is unavailable for this Google account. Select an available model."
            )
        };
        let option = self.setup.model_option();
        let listed: Vec<String> = option
            .as_ref()
            .map(|option| {
                select_values(option)
                    .into_iter()
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let legacy = !listed.iter().any(|value| value == requested)
            && listed
                .iter()
                .any(|family| requested.starts_with(&format!("{family}-")));
        if !legacy && !listed.iter().any(|value| value == requested) {
            return Err(unavailable());
        }
        let current = option
            .as_ref()
            .and_then(|option| option["currentValue"].as_str())
            .map(str::to_owned)
            .or_else(|| self.setup.current_model.clone());
        if current.as_deref() == Some(requested) {
            return Ok(());
        }
        self.set_option("model", requested)
            .map_err(|error| match error {
                Failure::Error(error) if error["code"] == INVALID_PARAMS => unavailable(),
                other => setup_failure("session/set_config_option", &other),
            })?;
        self.setup.current_model = Some(requested.to_owned());
        Ok(())
    }

    /// `antigravityPermissionMode` through `antigravitySessionMode`: agy's own Auto where the
    /// session offers it, else its default mode; T3 answers the rest of the policy itself.
    fn mode(&mut self, runtime_mode: &str) -> Result<(), Failure> {
        let option = self.setup.mode_option();
        let offers_auto = option
            .as_ref()
            .is_some_and(|option| select_values(option).contains(&"auto"))
            || self.setup.modes.iter().any(|mode| mode == "auto");
        let wanted = if runtime_mode == "auto" && offers_auto {
            "auto"
        } else {
            "default"
        };
        let current = option
            .as_ref()
            .and_then(|option| option["currentValue"].as_str().map(str::to_owned))
            .or_else(|| self.setup.current_mode.clone());
        if current.as_deref() == Some(wanted) {
            return Ok(());
        }
        match option {
            Some(option) => {
                let id = option["id"].as_str().unwrap_or("mode").to_owned();
                self.set_option(&id, wanted)?;
            }
            None => {
                let params = json!({"sessionId":self.setup.session,"modeId":wanted});
                self.call("session/set_mode", params, false)?;
            }
        }
        self.setup.current_mode = Some(wanted.to_owned());
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// The prompt

struct Prompt<'a> {
    state: State,
    emit: &'a mut dyn FnMut(&Event) -> Result<(), String>,
    launch: &'a AntigravityLaunch,
    turn: &'a Turn,
    session: &'a str,
    active: &'a dyn Fn() -> bool,
    cwd: &'a str,
    stopping: bool,
}

impl Prompt<'_> {
    fn handle(&mut self, connection: &mut Connection, incoming: Incoming) -> Result<(), Failure> {
        match incoming {
            Incoming::Notification { method, params } if asks_sign_in(&method, &params) => {
                Err(Failure::Stopped(SIGN_IN_REQUIRED.into()))
            }
            Incoming::Notification { method, mut params } if method == "session/update" => {
                if params["sessionId"]
                    .as_str()
                    .is_some_and(|id| id != self.session)
                    || params["update"]["_meta"]["isReplay"] == true
                {
                    return Ok(());
                }
                antigravity_session_update(
                    &self.launch.dir,
                    &self.launch.instance,
                    &self.launch.config,
                    &params["update"],
                    self.cwd,
                );
                let update = &mut params["update"];
                let known = update["toolCallId"]
                    .as_str()
                    .is_some_and(|id| self.state.tool_kind(id).is_some());
                normalize_tool(update, known);
                self.state
                    .update(update, &mut self.emit)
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
                    approval_outcome(self.turn, &params, allows(&self.turn.runtime_mode, kind), self.active)?
                };
                connection.respond(id, Ok(answer))
            }
            Incoming::Request { id, .. } => connection.decline(id),
        }
    }
}

/// `normalizeAntigravityToolCall`: agy's command line becomes the generic `command`, a call
/// naming one is a command, and its combined output is the output. `known` says the turn has
/// seen the call (and so its kind) before.
fn normalize_tool(update: &mut Value, known: bool) {
    if !matches!(
        update["sessionUpdate"].as_str(),
        Some("tool_call" | "tool_call_update")
    ) {
        return;
    }
    let text = |value: &Value, keys: &[&str]| {
        keys.iter()
            .find_map(|key| value[*key].as_str().filter(|text| !text.trim().is_empty()))
            .map(|text| text.trim().to_owned())
    };
    let command = text(
        &update["rawInput"],
        &["CommandLine", "command_line", "commandLine", "command"],
    )
    .or_else(|| text(&update["rawOutput"], &["commandLine", "command_line"]));
    if let Some(command) = command {
        if update["rawInput"].is_null() {
            update["rawInput"] = json!({});
        }
        if update["rawInput"].is_object() {
            update["rawInput"]["command"] = json!(command);
        }
        if update["kind"].is_null() && !known {
            update["kind"] = json!("execute");
        }
    }
    if let Some(output) = text(&update["rawOutput"], &["combinedOutput", "combined_output"])
        && update["rawOutput"].is_object()
    {
        update["rawOutput"]["output"] = json!(output);
    }
}

/// `antigravityPermissionDisposition` over `acpPermissionDisposition`: in Auto agy already
/// reviewed what it asks, so the user decides; Full access allows everything; reads never ask,
/// and Auto-accept edits allows edits. What would be asked is refused until approvals are wired.
fn allows(runtime_mode: &str, kind: Option<&str>) -> bool {
    match runtime_mode {
        "auto" => false,
        "full-access" => true,
        _ if matches!(kind, Some("read" | "search" | "think")) => true,
        "auto-accept-edits" => matches!(kind, Some("edit" | "delete" | "move")),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auth(config: Value) -> AntigravityAuth {
        AntigravityAuth::of(&config)
    }

    #[test]
    fn the_environment_drops_inherited_credentials_and_sets_the_profile() {
        let inherited = vec![
            ("PATH".into(), "/bin".into()),
            ("gemini_api_key".into(), "leak".into()),
            ("Browser".into(), "firefox".into()),
            ("SSL_CERT_DIR".into(), "/certs".into()),
        ];
        let env = environment(
            &inherited,
            Path::new("/profile"),
            &auth(json!({"authMethod":"gemini-api-key","apiKey":"k"})),
            "b",
            Some("/ca".into()),
        );
        let get = |key: &str| {
            env.iter()
                .filter(|(name, _)| name == key)
                .map(|(_, value)| value.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(get("PATH"), ["/bin"]);
        assert!(get("gemini_api_key").is_empty() && get("Browser").is_empty());
        assert_eq!(get("GEMINI_API_KEY"), ["k"]);
        assert_eq!(get("BROWSER"), ["b"]);
        assert_eq!(get("AGY_CLI_DISABLE_AUTO_UPDATE"), ["true"]);
        // SSL_CERT_DIR names the certificates already; no SSH for an API key.
        assert!(get("SSL_CERT_FILE").is_empty() && get("SSH_CONNECTION").is_empty());
        assert_eq!(
            get("GEMINI_HOME"),
            [Path::new("/profile").display().to_string()]
        );
        let personal = environment(
            &[],
            Path::new("/p"),
            &auth(json!({})),
            "b",
            Some("/ca".into()),
        );
        assert!(personal.contains(&("SSH_CONNECTION".into(), "127.0.0.1 0 127.0.0.1 0".into())));
        assert!(personal.contains(&("SSL_CERT_FILE".into(), "/ca".into())));
    }

    #[test]
    fn the_profile_settings_name_the_method_and_the_project() {
        assert_eq!(
            profile_settings(&auth(json!({}))),
            "{\"auth\":{\"type\":\"oauth-personal\"}}\n"
        );
        assert_eq!(
            profile_settings(&auth(
                json!({"authMethod":"oauth-business","gcpProject":"p","gcpLocation":"l"})
            )),
            "{\"auth\":{\"type\":\"oauth-business\"},\"gcp\":{\"project\":\"p\",\"location\":\"l\"}}\n"
        );
    }

    #[test]
    fn the_browser_command_quotes_each_part_and_refuses_separators() {
        let command = browser_command("/usr/bin/node").unwrap_or_else(|error| {
            // Windows refuses `;`, not the drive colon; this path has neither.
            panic!("{error}")
        });
        assert!(command.starts_with("'/usr/bin/node' '-e' 'process.stderr"));
        assert!(command.ends_with("'--' '%s'"));
        assert!(browser_command("/opt/n%s/node").is_err());
        let separator = if cfg!(windows) {
            "C:/a;b/node"
        } else {
            "/a:b/node"
        };
        assert!(browser_command(separator).is_err());
    }

    #[test]
    fn sign_in_is_asked_by_errors_and_by_lines() {
        assert!(sign_in_required(&json!({"code":AUTH_REQUIRED})));
        assert!(sign_in_required(
            &json!({"code":INTERNAL_ERROR,"message":"No browser is available here."})
        ));
        assert!(!sign_in_required(
            &json!({"code":INTERNAL_ERROR,"message":"other"})
        ));
        let line = |method: &str, line: &str| asks_sign_in(method, &json!({"line":line}));
        assert!(line(
            OUTPUT,
            &format!("{AUTH_URL_LINE}https://accounts.google.com/x")
        ));
        assert!(line(
            ERROR_OUTPUT,
            &format!("{AUTH_URL_MARKER}\"https://x\"")
        ));
        assert!(!line(ERROR_OUTPUT, AUTH_URL_LINE));
        assert_eq!(
            setup_failure(
                "authenticate",
                &Failure::Error(json!({"code":AUTH_REQUIRED}))
            ),
            SIGN_IN_REQUIRED
        );
        assert_eq!(
            prompt_failure(&Failure::Error(json!({"code":AUTH_REQUIRED}))),
            SIGN_IN
        );
        assert_eq!(prompt_failure(&Failure::Error(json!({"code":-1}))), FAILED);
    }

    #[test]
    fn agy_command_lines_become_commands() {
        let mut call = json!({"sessionUpdate":"tool_call","toolCallId":"t",
            "rawInput":{"CommandLine":" ls -la "}});
        normalize_tool(&mut call, false);
        assert_eq!(
            (call["rawInput"]["command"].clone(), call["kind"].clone()),
            (json!("ls -la"), json!("execute"))
        );
        let mut update = json!({"sessionUpdate":"tool_call_update","toolCallId":"t",
            "rawOutput":{"commandLine":"ls","combinedOutput":"out"}});
        normalize_tool(&mut update, true);
        assert_eq!(update["rawOutput"]["output"], "out");
        assert!(update["kind"].is_null());
        let mut read = json!({"sessionUpdate":"tool_call","toolCallId":"r","kind":"read","rawInput":{"path":"a"}});
        normalize_tool(&mut read, false);
        assert_eq!(read["kind"], "read");
        assert!(read["rawInput"].get("command").is_none());
    }

    #[test]
    fn turns_prepare_the_profile_open_a_session_and_report_it_to_the_status() {
        use super::super::{Provider, run_exec};
        if antigravity_command_candidates("node").is_empty() {
            eprintln!("skipped: the browser preflight needs node on PATH");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let agy = dir.path().join(if cfg!(windows) { "agy.exe" } else { "agy" });
        super::super::compiler::copy_fixture("provider", &agy);
        let state = dir.path().join("t3").join("userdata");
        let config = json!({"binaryPath":agy});
        let mut turn = Turn {
            environment: Vec::new(),
            launch_args: Vec::new(),
            local_acp: None,
            provider: Provider::Antigravity,
            executable: agy.clone(),
            cwd: dir.path().to_owned(),
            model: Some("gemini-b".into()),
            effort: None,
            service_tier: None,
            runtime_mode: "auto".into(),
            plan: false,
            prompt: "fixture first".into(),
            resume: None,
            fork_session: false,
            preview_thread_id: None,
            delivery_scope: None,
            skill_state_dir: None, user_mcp_servers: crate::provider_run::user_mcp::launch_fixture(),
            cursor: None,
            instance: None,
            antigravity: Some(AntigravityLaunch {
                dir: state.clone(),
                instance: "ag".into(),
                config: config.clone(),
                options: vec![("thinking_level".into(), "high".into())],
            }),
            resume_cursor: None,
            images: Vec::new(),
            preview: None,
        };
        let log = || {
            let log = std::fs::read_to_string(dir.path().join("acp-log")).unwrap();
            std::fs::remove_file(dir.path().join("acp-log")).unwrap();
            log
        };
        let mut events = Vec::new();
        let result = run_exec(&turn, || true, |event| {
            events.push(match event {
                Event::Model(model) => serde_json::json!({"model":model}),
                Event::Request { .. } | Event::SteerFinished { .. } | Event::Subagent(_) => unreachable!("Only Codex app-server emits these"),
                Event::Started(session) => json!({"started":session}),
                Event::AssistantText(text) | Event::AssistantOutput { text, .. } => json!({"text":text}),
                Event::Item(item) => {
                    json!({"item":item["item_type"],"status":item["status"],"command":item["fields"]["input"]})
                }
            });
            Ok(())
        })
        .unwrap();
        assert_eq!((result.session_id.as_str(), result.text.as_str()), ("ag-session", "agy done"));
        assert_eq!(
            events,
            [
                json!({"started":"ag-session"}),
                json!({"text":"agy response"}),
                json!({"item":"command_execution","status":"pending","command":"echo hi"}),
                json!({"item":"command_execution","status":"completed","command":"echo hi"}),
                json!({"text":"agy done"}),
                json!({"model":"gemini-ran"}),
            ]
        );
        let first = log();
        assert!(first.contains(r#""mcpServers":[{"name":"gh","command":"gh-mcp","args":["-v"],"env":[{"name":"TOKEN","value":"t"}]},{"type":"http","name":"web","url":"https://web","headers":[]}]"#), "{first}");
        let profile = antigravity_profile(&state, "ag");
        let args = format!(
            "args acp --gemini-dir {} --app-data-dir antigravity-acp",
            profile.display()
        );
        assert!(first.contains(&args), "{first}");
        assert!(first.contains(&format!("env GEMINI_HOME={}", profile.display())), "{first}");
        assert!(first.contains("env AGY_CLI_DISABLE_AUTO_UPDATE=true"), "{first}");
        assert!(first.contains("env GEMINI_API_KEY=\n"), "{first}");
        assert!(first.contains("env BROWSER set=true"), "{first}");
        assert!(first.contains(r#"settings {"auth":{"type":"oauth-personal"}}"#), "{first}");
        let at = |needle: &str| first.find(needle).unwrap_or_else(|| panic!("{needle} in {first}"));
        assert!(
            at(r#""method":"authenticate","params":{"methodId":"oauth-personal"}"#)
                < at(r#""method":"session/new""#)
                && at(r#""configId":"model","value":"gemini-b""#)
                    < at(r#""configId":"thinking_level","value":"high""#)
                && at(r#""configId":"thinking_level","value":"high""#)
                    < at(r#""configId":"mode","value":"auto""#),
            "{first}"
        );
        // agy's own Auto already reviewed what it asks: the user decides, so it is refused.
        assert!(first.contains(r#""optionId":"no""#), "{first}");
        // The session signed the account in and listed its models and commands.
        let fields = crate::provider_status::AntigravityStatus::probe(&state, &config, &[])
            .fields(&state, "ag", &config, true, "now");
        assert_eq!(
            (fields["status"].clone(), fields["version"].clone()),
            (json!("ready"), json!("1.5.22"))
        );
        let slugs: Vec<_> = fields["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|model| model["slug"].clone())
            .collect();
        assert_eq!(slugs, [json!("gemini-a"), json!("gemini-b")]);
        assert_eq!(fields["slashCommands"][0]["name"], "goal");
        assert_eq!(
            fields["supportedRuntimeModes"],
            json!(["approval-required", "auto-accept-edits", "auto", "full-access"])
        );
        // A resumed Full-access turn resumes the session, keeps its model, runs agy's default
        // mode and allows what agy asks.
        turn.resume = Some("ag-session".into());
        turn.runtime_mode = "full-access".into();
        turn.model = Some(ANTIGRAVITY_DEFAULT_MODEL.into());
        run_exec(&turn, || true, |_| Ok(())).unwrap();
        let second = log();
        assert!(second.contains(r#""method":"session/resume""#), "{second}");
        assert!(!second.contains(r#""configId":"model""#), "{second}");
        assert!(!second.contains(r#""configId":"mode""#), "{second}");
        assert!(second.contains(r#""optionId":"yes""#), "{second}");
        // A model the account does not list fails the turn before the prompt.
        turn.model = Some("gemini-z".into());
        assert_eq!(
            run_exec(&turn, || true, |_| Ok(())).err().unwrap(),
            "Antigravity model 'gemini-z' is unavailable for this Google account. Select an available model."
        );
        log();
        // A runtime older than open model access is refused at the handshake.
        turn.model = None;
        std::fs::write(dir.path().join("agy-version"), "1.5.0").unwrap();
        let refused = run_exec(&turn, || true, |_| Ok(())).err().unwrap();
        assert!(
            refused.starts_with("Antigravity 1.5.0 only serves allowlisted editors"),
            "{refused}"
        );
        log();
        std::fs::remove_file(dir.path().join("agy-version")).unwrap();
        // A sign-in link ends the turn and signs the account out.
        std::fs::write(dir.path().join("agy-signed-out"), "").unwrap();
        assert_eq!(run_exec(&turn, || true, |_| Ok(())).err().unwrap(), SIGN_IN_REQUIRED);
        let fields = crate::provider_status::AntigravityStatus::probe(&state, &config, &[])
            .fields(&state, "ag", &config, true, "now");
        assert_eq!(
            (fields["status"].clone(), fields["models"].clone()),
            (json!("warning"), json!([]))
        );
        assert_eq!(fields["auth"], json!({"status":"unauthenticated"}));
    }

    #[test]
    fn the_executed_model_is_the_last_reply_since_the_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("antigravity-acp/brain/s-1/.system_generated/logs");
        std::fs::create_dir_all(&logs).unwrap();
        let read = |steps: &str| {
            std::fs::write(logs.join("transcript.jsonl"), steps).unwrap();
            executed_model(dir.path(), "s-1")
        };
        let reply = r#"{"step_index":1,"type":"PLANNER_RESPONSE","model":" gemini-a "}"#;
        let prompt = r#"{"step_index":2,"type":"USER_INPUT"}"#;
        assert_eq!(
            read(&format!("{reply}\n{{\"type\":\"USER_INPUT\"}}\nnot json\n")).as_deref(),
            Some("gemini-a")
        );
        assert_eq!(read(&format!("{reply}\n{prompt}\n")), None);
        assert_eq!(executed_model(dir.path(), ".."), None);
        assert_eq!(executed_model(dir.path(), "missing"), None);
    }

    #[test]
    fn permissions_follow_the_runtime_mode() {
        assert!(!allows("auto", Some("read")));
        assert!(allows("full-access", Some("execute")) && allows("full-access", None));
        assert!(
            allows("auto-accept-edits", Some("edit")) && allows("auto-accept-edits", Some("read"))
        );
        assert!(!allows("auto-accept-edits", Some("execute")));
        assert!(allows("approval-required", Some("think")));
        assert!(!allows("approval-required", Some("edit")) && !allows("approval-required", None));
    }
}
