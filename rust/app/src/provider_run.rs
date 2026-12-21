use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    env, fs,
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Mutex, OnceLock,
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
pub(crate) mod acp;
pub(crate) mod antigravity;
pub(crate) mod claude_input;
mod claude_tools;
mod codex_fork;
mod codex_turn;
pub(crate) mod muse_title;
pub(crate) mod opencode_title;
pub(crate) mod pi_title;
pub(crate) mod title_launch;
mod fx;
mod kiro;
mod local_acp;
pub(crate) mod user_mcp;
pub(crate) mod cursor;
mod opencode_remote;
pub(crate) use opencode_remote::server_url as open_code_url;
mod muse;
mod pi;
pub(crate) use pi::tokenize_args;
pub(crate) use local_acp::{
    Agent as AcpAgent, Options as LocalAcpOptions, extract_release_archive,
    registry as acp_registry,
};
pub(crate) use codex_fork::{APP_SERVER_TIMED_OUT, codex_consume_credit, codex_limits, fork_codex, rewind_codex, run_initialized};
pub(crate) use claude_input::check_image_budget as check_claude_image_budget;
pub(crate) use codex_turn::Pool as CodexPool;
#[cfg(windows)]
pub(crate) mod windows;
#[cfg(unix)]
mod unix;

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Provider {
    Codex,
    Claude,
    /// Kiro's `kiro-cli acp`, an ACP agent.
    Kiro,
    /// fx's `fx acp`, an ACP agent.
    Fx,
    /// Antigravity's `agy acp`, an ACP agent.
    Antigravity,
    LocalAcp,
    Cursor,
    OpenCode,
    Pi,
    Muse,
}

impl Provider {
    /// Node's driver kind.
    pub(crate) fn driver(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claudeAgent",
            Self::Kiro => "kiro",
            Self::Fx => "fx",
            Self::Antigravity => "antigravity",
            Self::LocalAcp => "acpRegistry",
            Self::Cursor => "cursor",
            Self::OpenCode => "opencode",
            Self::Pi => "pi",
            Self::Muse => "muse",
        }
    }

    pub(crate) fn from_driver(driver: &str) -> Option<Self> {
        [Self::Codex, Self::Claude, Self::Kiro, Self::Fx, Self::Antigravity, Self::LocalAcp, Self::Cursor, Self::OpenCode, Self::Pi, Self::Muse]
            .into_iter()
            .find(|provider| provider.driver() == driver)
    }
}
pub(crate) const MAX_PROMPT_BYTES: usize = 1024 * 1024;
pub(crate) struct Turn {
    pub provider: Provider,
    pub executable: PathBuf,
    pub environment: Vec<(String, String)>,
    pub launch_args: Vec<String>,
    pub local_acp: Option<local_acp::Options>,
    pub cursor: Option<cursor::Launch>,
    pub cwd: PathBuf,
    pub model: Option<String>,
    /// Codex `model_reasoning_effort` or Claude `--effort`.
    pub effort: Option<String>,
    /// Codex `service_tier`.
    pub service_tier: Option<String>,
    pub runtime_mode: String,
    pub plan: bool,
    pub prompt: String,
    pub resume: Option<String>,
    pub fork_session: bool,
    pub resume_cursor: Option<String>,
    pub images: Vec<PathBuf>,
    pub preview_thread_id: Option<String>,
    pub delivery_scope: Option<(PathBuf, String)>,
    pub preview: Option<crate::serve::preview::Credential>,
    pub skill_state_dir: Option<PathBuf>,
    /// The user's saved MCP servers, resolved for this thread (Node's `ResolvedMcpServer`s).
    pub user_mcp_servers: Vec<Value>,
    /// What an Antigravity turn needs besides the rest: its instance and settings.
    pub antigravity: Option<AntigravityLaunch>,
    /// The instance whose installation a provider update must not replace while this turn
    /// starts its CLI.
    pub instance: Option<String>,
}
/// The instance an Antigravity turn runs for: its state folder, id and settings, and the
/// thread's model options (its thinking level).
pub(crate) struct AntigravityLaunch {
    pub dir: PathBuf,
    pub instance: String,
    pub config: Value,
    pub options: Vec<(String, String)>,
}
pub(crate) enum Event {
    Started(String),
    AssistantText(String),
    /// The model the provider says it ran the turn on.
    Model(String),
    AssistantOutput { id: String, text: String, streaming: bool },
    /// A Codex work item (command, reasoning, file change, tool call, search or plan) or a
    /// Claude tool call as it starts, updates or completes.
    Item(Value),
    /// What a Codex native subagent did: spawned, ran, chose a model, replied or ended.
    Subagent(Value),
    SteerFinished { id: String, error: Option<String> },
    Request { id: String, kind: &'static str, params: Value },
}
fn approve(
    turn: &Turn,
    prompt: &str,
    choices: &[(&str, &str, &str)],
    active: &impl Fn() -> bool,
) -> Result<Option<String>, String> {
    approve_with_warning(turn, prompt, choices, None, active)
}

/// `approve`, with a warning on the "this session" choice as in Node's `ProviderApprovalOption`.
fn approve_with_warning(
    turn: &Turn,
    prompt: &str,
    choices: &[(&str, &str, &str)],
    warning: Option<&str>,
    active: &impl Fn() -> bool,
) -> Result<Option<String>, String> {
    let prompt: String = prompt.chars().filter(|c| !c.is_control() || *c == '\n').take(2048).collect();
    let warning = warning.map(|text| text.chars().filter(|c| !c.is_control()).collect::<String>());
    let options: Vec<Value> = choices.iter().map(|(decision, label, _)| {
        let label: String = label.chars().filter(|c| !c.is_control()).take(120).collect();
        let mut option = serde_json::json!({"decision":decision,"label":if label.trim().is_empty() { decision } else { label.trim() }});
        if *decision == "acceptForSession" && let Some(warning) = warning.as_deref().map(str::trim).filter(|text| !text.is_empty()) {
            option["warning"] = warning.into();
        }
        option
    }).collect();
    let decision = crate::provider_jobs::approvals::ask(
        turn.delivery_scope.as_ref(), turn.provider, &prompt, &options, active,
    ).map_err(|_| "Could not process provider approval")?;
    if !active() { return Err(CANCELED.into()); }
    Ok(decision.and_then(|decision| choices.iter().find(|choice| choice.0 == decision))
        .map(|choice| choice.2.to_owned()))
}

pub(crate) struct Completed {
    pub session_id: String,
    pub cursor: Option<String>,
    pub text: String,
    pub completed_at: Option<String>,
    pub context_tokens: Option<u64>,
    pub prompt_cache_expires_at: Option<SystemTime>,
}
/// Claude Code no longer has the conversation behind `--resume`, so asking again cannot work.
pub(crate) const CONVERSATION_LOST: &str = "Claude can no longer resume this conversation. \
    The next message starts a new session without the earlier conversation.";
pub(crate) const FORK_CURSOR_UNAVAILABLE: &str = "Claude cannot open the selected native message";

struct CachedBinary {
    path: PathBuf,
    len: u64,
    modified: Option<SystemTime>,
}

static BINARY_CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedBinary>>> = OnceLock::new();

pub(crate) fn instance_path(environment: &[(String, String)]) -> Option<&str> {
    environment.iter().rev()
        .find(|(key, _)| key == "PATH" || (cfg!(windows) && key.eq_ignore_ascii_case("PATH")))
        .map(|(_, path)| path.as_str())
}

/// Select a launch binary from an instance's PATH when it overrides the host PATH.
pub(crate) fn binary_on_instance_path(
    provider: Provider,
    name: PathBuf,
    environment: &[(String, String)],
) -> Result<PathBuf, String> {
    let Some(path) = instance_path(environment) else {
        return Ok(name);
    };
    if name.is_absolute() || name.components().count() != 1 {
        return Ok(name);
    }
    let mut names = vec![name.clone()];
    if cfg!(windows) && name.extension().is_none() {
        names[0].set_extension("exe");
        if provider == Provider::Pi && name == Path::new("pi") {
            names.push(PathBuf::from("pi.cmd"));
        }
    }
    env::split_paths(path)
        .filter(|directory| directory.is_absolute())
        .find_map(|directory| {
            names.iter().map(|name| directory.join(name)).find(|path| path.is_file())
        })
        .ok_or_else(|| "Provider executable was not found on the instance PATH".into())
}

pub(crate) fn check_executable(
    provider: Provider,
    name: PathBuf,
    environment: &[(String, String)],
) -> Result<(), String> {
    if provider == Provider::Pi {
        return pi::command(&name, environment).map(drop);
    }
    binary(&binary_on_instance_path(provider, name, environment)?).map(drop)
}

pub(crate) fn binary(name: &Path) -> Result<PathBuf, String> {
    let candidate = if name.is_absolute() {
        name.to_owned()
    } else {
        if name.components().count() != 1 {
            return Err("Provider executable must be absolute or a command name".into());
        }
        let mut name = name.to_owned();
        if cfg!(windows) && name.extension().is_none() {
            name.set_extension("exe");
        }
        env::split_paths(&env::var_os("PATH").unwrap_or_default())
            .filter(|p| p.is_absolute())
            .map(|dir| dir.join(&name))
            .find(|path| path.is_file())
            .ok_or_else(|| {
                format!(
                    "Provider executable {} was not found on PATH",
                    name.display()
                )
            })?
    };
    let path = fs::canonicalize(&candidate)
        .map_err(|e| format!("Provider executable {}: {e}", candidate.display()))?;
    let cache = BINARY_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(cached) = cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&path)
        .and_then(|entry| {
            let meta = fs::metadata(&entry.path).ok()?;
            (meta.is_file()
                && meta.len() == entry.len
                && meta.modified().ok() == entry.modified)
                .then(|| entry.path.clone())
        })
    {
        return Ok(cached);
    }
    let mut first = [0; 4];
    let mut file = fs::File::open(&path).map_err(|e| e.to_string())?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    file.read_exact(&mut first).map_err(|e| e.to_string())?;
    if !matches!(
        &first,
        b"\x7fELF"
            | b"\xfe\xed\xfa\xcf"
            | b"\xcf\xfa\xed\xfe"
            | b"\xca\xfe\xba\xbe"
            | b"\xca\xfe\xba\xbf"
            | b"\xbe\xba\xfe\xca"
            | b"\xbf\xba\xfe\xca"
    ) && &first[..2] != b"MZ"
    {
        return Err("Provider executable must be a native binary".into());
    }
    cache.lock().unwrap_or_else(|e| e.into_inner()).insert(
        path.clone(),
        CachedBinary {
            path: path.clone(),
            len: meta.len(),
            modified: meta.modified().ok(),
        },
    );
    Ok(path)
}

pub(crate) fn launch_args(
    provider: Provider,
    config: &Value,
    environment: &[(String, String)],
    supervised: bool,
) -> Result<Vec<String>, String> {
    let configured = config["launchArgs"].as_str().unwrap_or_default();
    let override_args = || {
        environment.iter().rev()
            .find(|(key, _)| key == "T3CODE_CODEX_LAUNCH_ARGS")
            .map(|(_, value)| value.clone())
            .or_else(|| env::var("T3CODE_CODEX_LAUNCH_ARGS").ok())
            .filter(|value| !value.trim().is_empty())
    };
    let override_value = (provider == Provider::Codex).then(override_args).flatten();
    let input = override_value.as_deref().unwrap_or(configured);
    if input.contains('\0') {
        return Err("Invalid provider launch arguments".into());
    }
    let args = match provider {
        Provider::Pi => return pi::launch_args(input, supervised),
        Provider::Codex => {
            let mut result = Vec::new();
            if override_value.is_none()
                && config["shadowHomePath"].as_str().is_some_and(|path| !path.trim().is_empty())
                && let Some((_, home)) = environment.iter().rev().find(|(name, _)| name == "CODEX_HOME")
            {
                let source = Path::new(home).join(".tmp/bundled-marketplaces/openai-bundled");
                result.extend(["-c".into(), format!(
                    "marketplaces.openai-bundled.source={}", json!(source)
                )]);
            }
            let mut args = pi::tokenize_args(input).into_iter();
            while let Some(arg) = args.next() {
                let inline = arg.split_once('=')
                    .or_else(|| ["-c", "-p"].into_iter().find_map(|flag| {
                        arg.strip_prefix(flag).filter(|value| !value.is_empty())
                            .map(|value| (flag, value))
                    }));
                let flag = inline.map_or(arg.as_str(), |(flag, _)| flag);
                match flag {
                    "--strict-config" | "--oss" if inline.is_none() => result.push(arg),
                    "-c" | "--config" | "--enable" | "--disable" | "-p" | "--profile" | "--local-provider" => {
                        let value = match inline {
                            Some((_, value)) => value.to_owned(),
                            None => args.next().filter(|value| !value.starts_with('-'))
                                .ok_or("Codex launch option requires a value")?,
                        };
                        result.extend([flag.to_owned(), value]);
                    }
                    _ => return Err("Unsupported Codex launch argument".into()),
                }
            }
            result
        }
        Provider::Claude => {
            let args = pi::tokenize_args(input);
            let mut has_flag = false;
            for arg in &args {
                if arg.starts_with('-') {
                    let flag = arg.split_once('=').map_or(arg.as_str(), |(flag, _)| flag);
                    if !flag.starts_with("--") || matches!(flag,
                        "--" | "--print" | "--input-format" | "--output-format" | "--verbose"
                        | "--permission-mode" | "--dangerously-skip-permissions"
                        | "--allow-dangerously-skip-permissions" | "--permission-prompt-tool"
                        | "--resume" | "--continue" | "--session-id" | "--fork-session"
                        | "--resume-session-at" | "--model" | "--effort" | "--mcp-config"
                        | "--allowedTools" | "--allowed-tools" | "--no-session-persistence"
                    ) {
                        return Err("Claude launch arguments cannot change T3's session or permission settings".into());
                    }
                    has_flag = true;
                } else if !has_flag {
                    return Err("Claude launch arguments must start with an option".into());
                }
            }
            args
        }
        _ => Vec::new(),
    };
    Ok(args)
}

pub(crate) fn valid_model(model: &str) -> bool {
    !model.trim().is_empty() && !model.starts_with('-') && !model.chars().any(char::is_control)
}

pub(crate) fn apply_environment(command: &mut Command, environment: &[(String, String)]) {
    command.envs(environment.iter().map(|(name, value)| (name, value)));
    for key in crate::serve::preview::RELAY_ENV {
        command.env_remove(key);
    }
    command.env_remove(crate::serve::preview::TOKEN_ENV);
    crate::serve::agent_vault::strip_orchestrator_env(command);
}

impl Turn {
    fn mark_preview_owner(&self, cmd: &mut Command) {
        const OWNER: &str = "T3CODE_THREAD_ID";
        if let Some(thread) = &self.preview_thread_id {
            cmd.env(OWNER, thread);
        } else {
            cmd.env_remove(OWNER);
        }
    }

    fn mcp_servers(&self) -> Result<Map<String, Value>, String> {
        let mut mcp_servers = Map::new();
        if self.delivery_scope.is_some() || self.skill_state_dir.is_some() {
            let exe = env::current_exe().map_err(|error| error.to_string())?;
            if let Some((dir, run)) = &self.delivery_scope {
                mcp_servers.insert("t3_delivered_files".into(), json!({
                    "command": exe,
                    "args": ["__deliver-files-mcp", &dir.to_string_lossy(), run],
                }));
                mcp_servers.insert("t3-code".into(), json!({
                    "command": exe,
                    "args": ["__agent-mcp", &dir.to_string_lossy(), run],
                }));
            }
            if let Some(dir) = &self.skill_state_dir {
                let dir = std::path::absolute(dir).map_err(|error| error.to_string())?;
                mcp_servers.insert("t3_skills".into(), json!({
                    "command": exe,
                    "args": ["__skills-mcp", &dir.to_string_lossy()],
                }));
            }
        }
        Ok(mcp_servers)
    }

    fn apply_environment(&self, command: &mut Command) {
        apply_environment(command, &self.environment);
    }

    fn command(&self, app_server: bool) -> Result<(Command, Option<tempfile::TempDir>), String> {
        if (self.prompt.trim().is_empty() && self.images.is_empty()) || self.prompt.len() > MAX_PROMPT_BYTES {
            return Err("Invalid provider prompt".into());
        }
        if let Some(id) = &self.resume
            && uuid::Uuid::parse_str(id).is_err()
        {
            return Err("Invalid native session id".into());
        }
        let cwd = fs::canonicalize(&self.cwd).map_err(|e| format!("Provider workspace: {e}"))?;
        if !cwd.is_dir() {
            return Err("Provider workspace must be a directory".into());
        }
        let mut cmd = Command::new(binary(&self.executable)?);
        cmd.current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if self.provider == Provider::Codex {
            crate::codex_managed::apply_environment(&mut cmd, &self.environment, &self.launch_args);
        } else {
            self.apply_environment(&mut cmd);
        }
        self.mark_preview_owner(&mut cmd);
        if let Some(model) = &self.model
            && !valid_model(model)
        {
            return Err("Invalid provider model".into());
        }
        if app_server {
            cmd.arg("app-server");
            if !self.launch_args.iter().any(|arg| arg == "--strict-config") {
                cmd.args(["-c", "thread_unload_delay_secs=0"]);
            }
            cmd.args(&self.launch_args);
            return Ok((cmd, None));
        }
        let mut mcp_servers = self.mcp_servers()?;
        let mut image_dir = None;
        match self.provider {
            Provider::Kiro | Provider::Fx | Provider::Antigravity | Provider::LocalAcp | Provider::Cursor | Provider::OpenCode | Provider::Pi | Provider::Muse => {
                return Err("ACP turns run through their own client".into());
            }
            Provider::Codex => {
                let sandbox = match self.runtime_mode.as_str() {
                    "approval-required" => "read-only",
                    "auto-accept-edits" | "auto" => "workspace-write",
                    "full-access" => "danger-full-access",
                    _ => return Err("Unknown runtime mode".into()),
                };
                cmd.arg("exec").args(&self.launch_args)
                    .args(["--sandbox", sandbox, "-c", "approval_policy=\"never\""]);
                if let Some(id) = &self.resume {
                    cmd.args(["resume", id]);
                }
                cmd.args(["--json", "--skip-git-repo-check"]);
                if let Some(model) = self.model.as_deref().filter(|model| *model != "default") {
                    cmd.args(["--model", model]);
                }
                // As in Node, T3's own entry replaces a saved server of the same name.
                for server in &self.user_mcp_servers {
                    let name = server["name"].as_str().unwrap_or_default();
                    if mcp_servers.contains_key(name) {
                        continue;
                    }
                    cmd.arg("-c").arg(format!("mcp_servers.{name}={}", user_mcp::toml_inline(&user_mcp::codex(server))));
                }
                for (name, config) in &mcp_servers {
                    cmd.arg("-c").arg(format!("mcp_servers.{name}.command={}", config["command"]))
                        .arg("-c").arg(format!("mcp_servers.{name}.args={}", config["args"]));
                }
                if let Some(effort) = &self.effort {
                    cmd.arg("-c").arg(format!("model_reasoning_effort=\"{effort}\""));
                }
                if let Some(tier) = self.service_tier.as_deref().filter(|tier| *tier != "default") {
                    cmd.arg("-c").arg(format!("service_tier=\"{tier}\""));
                }
                if let Some(preview) = &self.preview {
                    preview.configure_codex(&mut cmd);
                }
                // An explicit empty prompt keeps image-only turns out of the CLI's required stdin path.
                cmd.arg(if self.prompt.trim().is_empty() { "" } else { "-" });
                for (index, image) in self.images.iter().enumerate() {
                    if !image.to_string_lossy().contains(',') {
                        cmd.arg("--image").arg(image);
                        continue;
                    }
                    // Codex treats commas as separators within --image values.
                    if image_dir.is_none() {
                        let dir = tempfile::tempdir().map_err(|err| format!("Image staging: {err}"))?;
                        if dir.path().to_string_lossy().contains(',') {
                            return Err("Codex images require a temporary directory without commas".into());
                        }
                        image_dir = Some(dir);
                    }
                    let ext = image.extension().ok_or("Missing image extension")?;
                    let alias = image_dir.as_ref().unwrap().path().join(index.to_string()).with_extension(ext);
                    fs::copy(image, &alias).map_err(|err| format!("Image staging: {err}"))?;
                    cmd.arg("--image").arg(alias);
                }
            }
            Provider::Claude => {
                let runtime = match self.runtime_mode.as_str() {
                    "approval-required" => "manual",
                    "auto-accept-edits" => "acceptEdits",
                    "auto" => "auto",
                    "full-access" => "bypassPermissions",
                    _ => return Err("Unknown runtime mode".into()),
                };
                let mode = if self.plan { "plan" } else { runtime };
                cmd.args([
                    "--print",
                    "--verbose",
                    "--output-format",
                    "stream-json",
                    "--input-format",
                    if self.images.is_empty() { "text" } else { "stream-json" },
                    "--permission-mode",
                    mode,
                ]);
                cmd.args(&self.launch_args);
                if let Some(id) = &self.resume {
                    cmd.args(["--resume", id]);
                    if self.fork_session {
                        cmd.arg("--fork-session");
                    }
                    if let Some(cursor) = &self.resume_cursor {
                        if uuid::Uuid::parse_str(cursor).is_err() {
                            return Err(FORK_CURSOR_UNAVAILABLE.into());
                        }
                        cmd.args(["--resume-session-at", cursor]);
                    }
                }
                if let Some(model) = self.model.as_deref().filter(|model| *model != "default") {
                    cmd.args(["--model", model]);
                }
                if let Some(effort) = &self.effort {
                    cmd.args(["--effort", effort]);
                }
                if let Some(preview) = &self.preview {
                    mcp_servers.insert("t3-preview".into(), preview.claude_server(&mut cmd));
                }
                // Node spreads T3's own servers over the user's.
                let mut servers: Map<_, _> = self.user_mcp_servers.iter()
                    .map(|server| (server["name"].as_str().unwrap_or_default().to_owned(), user_mcp::claude(server, true)))
                    .collect();
                servers.extend(std::mem::take(&mut mcp_servers));
                let mcp_servers = servers;
                if !mcp_servers.is_empty() {
                    cmd.arg("--mcp-config").arg(json!({"mcpServers": mcp_servers}).to_string());
                }
                if self.skill_state_dir.is_some() {
                    // Print mode has no approval prompt for read-only skill tools.
                    cmd.args([
                        "--allowedTools",
                        "mcp__t3_skills__t3_skill_list",
                        "mcp__t3_skills__t3_skill_load",
                        "mcp__t3_skills__t3_skill_read_file",
                    ]);
                }
            }
        }
        Ok((cmd, image_dir))
    }
}

pub(crate) struct Tree {
    child: Child,
    #[cfg(windows)]
    job: Option<std::os::windows::io::OwnedHandle>,
    #[cfg(unix)]
    control:Option<std::os::unix::net::UnixStream>,
}
impl Tree {
    pub(crate) fn new(cmd: &mut Command) -> io::Result<Self> {
        Self::spawn(cmd, None)
    }

    pub(crate) fn with_memory_limit(cmd: &mut Command, memory_limit: usize) -> io::Result<Self> {
        Self::spawn(cmd, Some(memory_limit))
    }

    fn spawn(cmd: &mut Command, memory_limit: Option<usize>) -> io::Result<Self> {
        #[cfg(windows)]
        {
            let (child, job) = windows::spawn(cmd, memory_limit)?;
            Ok(Self {
                child,
                job: Some(job),
            })
        }
        #[cfg(unix)]
        {
            // The converter applies its own Linux limit before parsing.
            let _ = memory_limit;
            let(child,control)=unix::spawn(cmd)?;
            Ok(Self{child,control:Some(control)})
        }
    }

    pub(crate) fn try_wait(&mut self) -> io::Result<Option<std::process::ExitStatus>> {
        self.child.try_wait()
    }

    pub(crate) fn child_mut(&mut self) -> &mut Child {
        &mut self.child
    }

    /// Kills the tree and, on Windows, returns once none of it runs, so its folder can go.
    pub(crate) fn stop(self) {
        #[cfg(windows)]
        if let Some(job) = &self.job {
            windows::end(job);
        }
    }

    #[cfg(unix)]
    pub(crate) fn terminate(&self) {
        // The unreaped child keeps this PID reserved until try_wait returns its exit status.
        unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM) };
    }
}
impl Drop for Tree {
    fn drop(&mut self) {
        #[cfg(windows)]
        drop(self.job.take());
        #[cfg(unix)]
        drop(self.control.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
const MAX_OUTPUT: usize = 32 * 1024 * 1024;
const MAX_LINE: usize = 1024 * 1024;
const CODEX_MESSAGE_LIMIT: usize = 128 * 1024 * 1024;
const CODEX_JSON_ERROR: &str = "Codex App Server protocol operation 'decode-wire-message' failed.";

fn read_codex_line(reader: &mut impl BufRead, limit: usize) -> Result<Option<Vec<u8>>, String> {
    let mut line = Vec::new();
    let count = reader
        .take((limit + 1) as u64)
        .read_until(b'\n', &mut line)
        .map_err(|error| {
            format!("Codex App Server transport operation 'read-input-stream' failed: {error}")
        })?;
    if count == 0 {
        return Ok(None);
    }
    if line.last() == Some(&b'\n') {
        line.pop();
    }
    if line.len() > limit {
        return Err(format!("Incoming message exceeded {limit} bytes."));
    }
    Ok(Some(line))
}

struct Transcript {
    session: Option<String>,
    started: bool,
    cursor: Option<String>,
    messages: Vec<String>,
    final_text: Option<String>,
    complete: bool,
    context_tokens: Option<u64>,
    claude_request_at: SystemTime,
    prompt_cache_expires_at: Option<SystemTime>,
    claude_calls: claude_tools::Calls,
}
impl Transcript {
    fn record(
        &mut self,
        provider: Provider,
        row: Value,
        emit: &mut impl FnMut(&Event) -> Result<(), String>,
    ) -> Result<(), String> {
        let kind = row["type"]
            .as_str()
            .ok_or("Provider returned an invalid event")?;
        let claude_root = provider == Provider::Claude
            && row["parent_tool_use_id"].is_null()
            && self.session.as_deref().is_some_and(|session| row["session_id"] == session);
        if claude_root && kind == "stream_event" && row["event"]["type"] == "message_start" {
            self.claude_request_at = SystemTime::now();
        }
        let usage = match (provider, kind) {
            (Provider::Codex, "turn.completed") => &row["usage"],
            (Provider::Claude, "assistant") if row["parent_tool_use_id"].is_null() => &row["message"]["usage"],
            (Provider::Claude, "result") if self.context_tokens.is_none() => &row["usage"],
            _ => &Value::Null,
        };
        if claude_root && kind == "assistant" && usage.is_object() {
            let cache = &usage["cache_creation"];
            let ttl = if cache["ephemeral_1h_input_tokens"].as_u64().unwrap_or(0) > 0 {
                Some(Duration::from_secs(3600))
            } else if cache["ephemeral_5m_input_tokens"].as_u64().unwrap_or(0) > 0 {
                Some(Duration::from_secs(300))
            } else {
                None
            };
            self.prompt_cache_expires_at = ttl.and_then(|ttl| self.claude_request_at.checked_add(ttl));
        }
        let sample = usage["iterations"].as_array()
            .and_then(|rows| rows.iter().rfind(|row| row["type"] == "message"))
            .unwrap_or(usage);
        if let Some(input) = sample["input_tokens"].as_u64() {
            let cache = if provider == Provider::Claude {
                sample["cache_read_input_tokens"].as_u64().unwrap_or(0)
                    .saturating_add(sample["cache_creation_input_tokens"].as_u64().unwrap_or(0))
            } else {
                0
            };
            self.context_tokens = Some(input.saturating_add(cache)
                .saturating_add(sample["output_tokens"].as_u64().unwrap_or(0)));
        }
        let id = match (provider, kind) {
            (Provider::Codex, "thread.started") => Some(&row["thread_id"]),
            (Provider::Claude, "system") if row["subtype"] == "init" => Some(&row["session_id"]),
            _ => None,
        };
        if let Some(id) = id {
            let id = id
                .as_str()
                .filter(|v| uuid::Uuid::parse_str(v).is_ok())
                .ok_or("Invalid native session id")?;
            if self.session.as_ref().is_some_and(|expected| expected != id) {
                return Err("Provider returned a different session".into());
            }
            self.session = Some(id.into());
            self.started = true;
            emit(&Event::Started(id.into()))?;
        }
        if provider == Provider::Claude
            && kind == "assistant"
            && row["parent_tool_use_id"].is_null()
            && self.session.as_deref().is_some_and(|session| row["session_id"] == session)
        {
            self.cursor = row["uuid"].as_str()
                .filter(|id| uuid::Uuid::parse_str(id).is_ok())
                .map(str::to_owned);
        }
        // CLI notices and API errors arrive as assistant messages from "<synthetic>".
        if claude_root
            && kind == "assistant"
            && let Some(model) = row["message"]["model"].as_str()
            && !model.is_empty()
            && model != "<synthetic>"
        {
            emit(&Event::Model(model.to_owned()))?;
        }
        if claude_root && matches!(kind, "assistant" | "user") {
            for item in self.claude_calls.record(&row) {
                emit(&Event::Item(item))?;
            }
        }
        if provider == Provider::Codex
            && matches!(kind, "item.started" | "item.updated" | "item.completed")
            && matches!(row["item"]["type"].as_str(), Some("reasoning" | "command_execution" | "file_change"
                | "mcp_tool_call" | "web_search" | "todo_list"))
        {
            let mut item = row["item"].clone();
            if kind == "item.completed" && item["status"].is_null() {
                item["status"] = "completed".into();
            }
            emit(&Event::Item(item))?;
        }
        let text = match (provider, kind) {
            (Provider::Codex, "item.completed") if row["item"]["type"] == "agent_message" => {
                row["item"]["text"].as_str().map(str::to_owned)
            }
            (Provider::Claude, "assistant") => row["message"]["content"].as_array().map(|items| {
                items
                    .iter()
                    .filter(|item| item["type"] == "text")
                    .filter_map(|item| item["text"].as_str())
                    .collect::<String>()
            }),
            _ => None,
        };
        if provider == Provider::Claude && kind == "assistant"
            && row["parent_tool_use_id"].is_null()
            && row["is_api_error_message"] == true
        {
            if row["api_error_status"] == 429 || row["error"] == "rate_limit" {
                return Err("Claude API rate limit reached".into());
            }
            return Err(text.filter(|text| !text.trim().is_empty())
                .unwrap_or_else(|| "Claude reported an API error".into()));
        }
        if let Some(text) = text.filter(|s| !s.trim().is_empty()) {
            emit(&Event::AssistantText(text.clone()))?;
            self.messages.push(text);
        }
        match (provider, kind) {
            (Provider::Codex, "turn.completed") => self.complete = true,
            (Provider::Codex, "turn.failed") => return Err("Codex reported a failed turn".into()),
            (Provider::Claude, "result") => {
                if !self.started && row["errors"].as_array().is_some_and(|errors| {
                    errors.iter().filter_map(Value::as_str)
                        .any(|e| e.starts_with("No message found with message.uuid of:"))
                }) {
                    return Err(FORK_CURSOR_UNAVAILABLE.into());
                }
                if row["errors"].as_array().is_some_and(|errors| {
                    errors.iter().filter_map(Value::as_str)
                        .any(|e| e.starts_with("No conversation found with session ID:"))
                }) && row["subtype"] != "success"
                {
                    return Err(CONVERSATION_LOST.into());
                }
                if row["is_error"] == true || row["subtype"] != "success" {
                    if row["api_error_status"] == 429 {
                        return Err("Claude API rate limit reached".into());
                    }
                    let details = row["result"].as_str().into_iter()
                        .chain(row["errors"].as_array().into_iter().flatten().filter_map(Value::as_str))
                        .filter(|text| !text.trim().is_empty())
                        .collect::<Vec<_>>()
                        .join("\n");
                    return Err(if details.is_empty() { "Claude reported a failed turn".into() } else { details });
                }
                if let Some(text) = row["result"].as_str().filter(|s| !s.trim().is_empty()) {
                    self.final_text = Some(text.into());
                    if self.messages.is_empty() {
                        emit(&Event::AssistantText(text.into()))?;
                    }
                }
                self.complete = true;
            }
            _ => {}
        }
        Ok(())
    }
}
pub(crate) type Steer = (String, Vec<Value>);

pub(crate) fn run(
    turn: &Turn,
    codex: (&CodexPool, &str, &str, i64),
    active: impl FnMut() -> bool,
    force_stopped: impl Fn() -> bool,
    response: impl FnMut(&str) -> Result<Option<Value>, String>,
    steer: impl FnMut() -> Result<Option<Steer>, String>,
    emit: impl FnMut(&Event) -> Result<(), String>,
) -> Result<Completed, String> {
    run_with_transport(turn, Some(codex), active, force_stopped, response, steer, emit)
}

pub(crate) fn run_exec(
    turn: &Turn,
    active: impl FnMut() -> bool,
    emit: impl FnMut(&Event) -> Result<(), String>,
) -> Result<Completed, String> {
    run_with_transport(turn, None, active, || false, |_| Ok(None), || Ok(None), emit)
}

fn run_with_transport(
    turn: &Turn,
    codex: Option<(&CodexPool, &str, &str, i64)>,
    active: impl FnMut() -> bool,
    force_stopped: impl Fn() -> bool,
    response: impl FnMut(&str) -> Result<Option<Value>, String>,
    steer: impl FnMut() -> Result<Option<Steer>, String>,
    emit: impl FnMut(&Event) -> Result<(), String>,
) -> Result<Completed, String> {
    use crate::observability::{Exit, Kind, Level, Span};
    let (name, driver) = match turn.provider {
        Provider::Codex => ("CodexAdapterV2.startNativeTurn", "codex"),
        Provider::Claude => ("ClaudeAdapterV2.startTurn", "claudeAgent"),
        Provider::Kiro | Provider::Fx | Provider::LocalAcp | Provider::OpenCode => ("AcpAdapterV2.startTurn", turn.provider.driver()),
        Provider::Cursor => ("CursorAdapterV2.startTurn", "cursor"),
        Provider::Pi => ("PiRpcAdapter.startTurn", "pi"),
        Provider::Muse => ("MuseMspAdapter.startTurn", "muse"),
        Provider::Antigravity => ("AntigravityAdapterV2.startTurn", "antigravity"),
    };
    let span = Span::start(
        name,
        Kind::Internal,
        json!({"provider.driver": driver, "provider.model": turn.model, "provider.runtimeMode": turn.runtime_mode}),
        None,
    );
    // Node gates every session open; a Codex turn reuses its pooled app-server, so it only
    // waits for an update of its installation to finish.
    if turn.provider == Provider::Codex {
        drop(turn.instance.as_deref().map(crate::provider_status::update::enter));
    }
    let result = match codex {
        Some((pool, instance, thread_id, ordinal)) if turn.provider == Provider::Codex => {
            codex_turn::run(pool, (instance, thread_id, ordinal), turn, active, force_stopped, response, steer, emit)
        }
        _ if turn.plan && !matches!(turn.provider, Provider::Claude | Provider::Cursor) => {
            Err("Plan mode requires a provider transport that supports it".into())
        }
        _ => run_turn(turn, active, emit),
    };
    match &result {
        Ok(_) => span.finish(Exit::Success),
        Err(error) if error == CANCELED => span.finish(Exit::Interrupted(error.clone())),
        Err(error) => {
            span.log(Level::Error, "Provider turn failed", json!({"error": error}));
            span.finish(Exit::Failure(error.clone()));
        }
    }
    result
}
const CANCELED: &str = "Provider turn canceled";
fn run_turn(
    turn: &Turn,
    mut active: impl FnMut() -> bool,
    mut emit: impl FnMut(&Event) -> Result<(), String>,
) -> Result<Completed, String> {
    if !active() {
        return Err("Provider turn canceled".into());
    }
    match turn.provider {
        Provider::LocalAcp | Provider::OpenCode => return local_acp::run(turn, active, emit),
        Provider::Cursor => return cursor::run(turn, active, emit),
        Provider::Pi => return pi::run(turn, active, emit),
        Provider::Muse => return muse::run(turn, active, emit),
        Provider::Kiro => return kiro::run(turn, active, emit),
        Provider::Fx => return fx::run(turn, active, emit),
        Provider::Antigravity => return antigravity::run(turn, active, emit),
        Provider::Codex | Provider::Claude => {}
    }
    let (mut cmd, _image_dir) = turn.command(false)?;
    let input = if turn.provider == Provider::Claude && !turn.images.is_empty() {
        claude_input::encode(&turn.prompt, &turn.images)?
    } else {
        turn.prompt.as_bytes().to_vec()
    };
    if !active() {
        return Err("Provider turn canceled".into());
    }
    let epoch_seconds = || SystemTime::now().duration_since(UNIX_EPOCH).ok().map(|time| time.as_secs());
    let started_at = epoch_seconds();
    let claude_request_at = SystemTime::now();
    // As Node's Claude adapter, starting the CLI waits for an update of its installation.
    let starting = turn.instance.as_deref().map(crate::provider_status::update::enter);
    let mut tree = Tree::new(&mut cmd).map_err(|e| format!("Could not start provider: {e}"))?;
    drop(starting);
    let mut stdin = tree.child.stdin.take().unwrap();
    let stdout = tree.child.stdout.take().unwrap();
    let mut stderr = tree.child.stderr.take().unwrap();
    thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let (stderr_result, stderr_rx) = mpsc::channel();
    let historical_resume = turn.resume_cursor.is_some();
    thread::spawn(move || {
        if historical_resume {
            let mut prefix = Vec::new();
            let _ = (&mut stderr).take(4096).read_to_end(&mut prefix);
            let has_unknown_option = String::from_utf8_lossy(&prefix).lines()
                .any(|line| line.contains("unknown option") && line.contains("--resume-session-at"));
            let _ = stderr_result.send(has_unknown_option);
        }
        let _ = io::copy(&mut stderr, &mut io::sink());
    });
    let codex = turn.provider == Provider::Codex;
    let (tx, rx) = mpsc::sync_channel(if codex { 0 } else { 8 });
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        loop {
            let frame = if codex {
                read_codex_line(&mut reader, CODEX_MESSAGE_LIMIT)
            } else {
                let mut line = Vec::new();
                match (&mut reader)
                    .take((MAX_LINE + 1) as u64)
                    .read_until(b'\n', &mut line)
                {
                    Ok(0) => Ok(None),
                    Ok(_) if line.len() <= MAX_LINE => Ok(Some(line)),
                    _ => Err("Invalid or oversized provider event".into()),
                }
            };
            match frame {
                Ok(Some(line)) => {
                    if tx.send(Ok(line)).is_err() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    let _ = tx.send(Err(error));
                    break;
                }
            }
        }
    });
    let mut total = 0;
    let mut state = Transcript {
        session: if turn.fork_session { None } else { turn.resume.clone() },
        started: false,
        cursor: None,
        messages: vec![],
        final_text: None,
        complete: false,
        context_tokens: None,
        claude_request_at,
        prompt_cache_expires_at: None,
        claude_calls: Default::default(),
    };
    let end = Instant::now() + Duration::from_secs(60 * 60);
    let mut closed = false;
    let mut exit_wait_ms = 2u64;
    loop {
        if !active() {
            return Err("Provider turn canceled".into());
        }
        if Instant::now() >= end {
            return Err("Provider turn timed out".into());
        }
        if closed {
            if let Some(status) = tree.child.try_wait().map_err(|e| e.to_string())? {
                if !status.success() {
                    if historical_resume && !state.started
                        && stderr_rx.recv_timeout(Duration::from_millis(100)) == Ok(true)
                    {
                        return Err(FORK_CURSOR_UNAVAILABLE.into());
                    }
                    return Err(format!("Provider exited with {status}"));
                }
                break;
            }
            thread::sleep(Duration::from_millis(exit_wait_ms));
            exit_wait_ms = (exit_wait_ms * 2).min(50);
            continue;
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(Ok(line)) => {
                if !codex {
                    total += line.len();
                    if total > MAX_OUTPUT {
                        return Err("Provider output limit exceeded".into());
                    }
                }
                if line.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                let row = serde_json::from_slice(&line).map_err(|_| {
                    if codex {
                        CODEX_JSON_ERROR
                    } else {
                        "Invalid provider JSON output"
                    }
                })?;
                state.record(turn.provider, row, &mut emit)?;
            }
            Ok(Err(e)) => return Err(e),
            Err(RecvTimeoutError::Disconnected) => closed = true,
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
    if !state.complete {
        return Err("Provider exited before completing the turn".into());
    }
    let session_id = state.session.ok_or("Missing native session id")?;
    let cursor = match turn.provider {
        Provider::Kiro | Provider::Fx | Provider::Antigravity | Provider::LocalAcp | Provider::Cursor | Provider::OpenCode | Provider::Pi | Provider::Muse => None,
        Provider::Claude => state.cursor,
        Provider::Codex => started_at.zip(epoch_seconds()).zip(state.messages.last())
            .and_then(|((started, finished), reply)| {
                codex_fork::exec_cursor(turn, &session_id, reply, started, finished, active)
            }),
    };
    let text = state
        .final_text
        .unwrap_or_else(|| state.messages.join("\n\n"));
    Ok(Completed {
        session_id,
        cursor,
        text,
        completed_at: None,
        context_tokens: state.context_tokens,
        prompt_cache_expires_at: state.prompt_cache_expires_at,
    })
}

#[cfg(test)]
#[path = "../tests/fixtures/compiler.rs"]
pub(crate) mod compiler;

#[cfg(test)]
mod tests {
    #[test]
    fn claude_and_codex_launches_carry_saved_mcp_servers_under_t3s_own() {
        let dir = tempfile::tempdir().unwrap();
        let server = serde_json::json!({"name":"gh","transport":{"type":"stdio","command":"gh-mcp","args":["-v"],
            "env":[{"name":"TOKEN","value":"t"}]}});
        let t3 = serde_json::json!({"name":"t3-code","transport":{"type":"http","url":"https://user","headers":[]}});
        let mut turn = Turn {
            environment: Vec::new(), launch_args: Vec::new(), local_acp: None, provider: Provider::Claude,
            executable: std::env::current_exe().unwrap(), cwd: dir.path().to_owned(), model: None, effort: None,
            service_tier: None, runtime_mode: "full-access".into(), plan: false, prompt: "hi".into(), resume: None,
            fork_session: false, preview_thread_id: None, delivery_scope: Some((dir.path().to_owned(), "run".into())),
            skill_state_dir: None, user_mcp_servers: vec![server, t3], antigravity: None, instance: None, cursor: None,
            resume_cursor: None, images: Vec::new(), preview: None,
        };
        let args = |turn: &Turn| -> Vec<String> {
            turn.command(false).unwrap().0.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect()
        };
        let claude = args(&turn);
        let config: serde_json::Value =
            serde_json::from_str(&claude[claude.iter().position(|a| a == "--mcp-config").unwrap() + 1]).unwrap();
        assert_eq!(config["mcpServers"]["gh"],
            serde_json::json!({"type":"stdio","command":"gh-mcp","args":["-v"],"env":{"TOKEN":"t"}}));
        assert_eq!(config["mcpServers"]["t3-code"]["args"][0], "__agent-mcp");
        turn.provider = Provider::Codex;
        let codex = args(&turn);
        assert!(codex.iter().any(|a| a == r#"mcp_servers.gh={"command" = "gh-mcp", "args" = ["-v"], "env" = {"TOKEN" = "t"}}"#));
        assert!(!codex.iter().any(|a| a.starts_with("mcp_servers.t3-code={")));
        assert!(codex.iter().any(|a| a.starts_with("mcp_servers.t3-code.command=")));
    }

    #[test]
    fn app_server_cursor_and_local_acp_launches_carry_saved_mcp_servers_under_t3s_own() {
        let dir = tempfile::tempdir().unwrap();
        let mut user = user_mcp::launch_fixture();
        user.push(serde_json::json!({"name":"t3-code","transport":{"type":"http","url":"https://user","headers":[]}}));
        let turn = Turn {
            environment: Vec::new(), launch_args: Vec::new(), local_acp: None, provider: Provider::Codex,
            executable: std::env::current_exe().unwrap(), cwd: dir.path().to_owned(), model: None, effort: None,
            service_tier: None, runtime_mode: "full-access".into(), plan: false, prompt: "hi".into(), resume: None,
            fork_session: false, preview_thread_id: None, delivery_scope: Some((dir.path().to_owned(), "run".into())),
            skill_state_dir: None, user_mcp_servers: user, antigravity: None, instance: None, cursor: None,
            resume_cursor: None, images: Vec::new(), preview: None,
        };
        let gh = serde_json::json!({"command":"gh-mcp","args":["-v"],"env":{"TOKEN":"t"}});

        let codex = codex_turn::thread_config(&turn).unwrap();
        assert_eq!(codex["mcp_servers.gh"], gh);
        assert_eq!(codex["mcp_servers.web"]["url"], "https://web");
        assert_eq!(codex["mcp_servers.t3-code"]["args"][0], "__agent-mcp");

        let cursor = cursor::worker_servers(&turn).unwrap();
        assert_eq!((&cursor["gh"]["type"], &cursor["gh"]["command"], &cursor["gh"]["env"]), (&"stdio".into(), &gh["command"], &gh["env"]));
        assert_eq!(cursor["web"]["url"], "https://web");
        assert_eq!((&cursor["t3-code"]["type"], &cursor["t3-code"]["args"][0]), (&"stdio".into(), &"__agent-mcp".into()));

        let turn = Turn { user_mcp_servers: user_mcp::launch_fixture(), provider: Provider::LocalAcp, ..turn };
        let names = |initialized| -> Vec<String> {
            local_acp::session_servers(&turn, &initialized, false).unwrap().iter()
                .map(|server| server["name"].as_str().unwrap().to_owned()).collect()
        };
        assert_eq!(names(serde_json::json!({})), ["t3_delivered_files", "t3-code", "gh"]);
        assert_eq!(
            names(serde_json::json!({"agentCapabilities":{"mcpCapabilities":{"http":true}}})),
            ["t3_delivered_files", "t3-code", "gh", "web"]
        );
    }


    #[test]
    fn executable_cache_distinguishes_two_instance_paths() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let command_name = format!("fixture{}", std::env::consts::EXE_SUFFIX);
        for directory in [first.path(), second.path(), first.path()] {
            let path = directory.join(&command_name);
            if !path.exists() {
                compiler::copy_fixture("provider", &path);
            }
            let path_override = env::join_paths([directory]).unwrap().into_string().unwrap();
            let command = binary_on_instance_path(
                Provider::Codex, command_name.clone().into(), &[("PATH".into(), path_override)],
            ).unwrap();
            assert_eq!(binary(&command).unwrap(), path.canonicalize().unwrap());
        }
    }

    #[test]
    fn provider_launch_arguments_keep_quoting_and_protect_the_session() {
        let codex = launch_args(Provider::Codex, &json!({
            "launchArgs": r#"-c 'model_provider="local"' --enable fixture"#,
        }), &[("T3CODE_CODEX_LAUNCH_ARGS".into(), "".into())], true).unwrap();
        assert_eq!(codex, ["-c", r#"model_provider="local""#, "--enable", "fixture"]);
        let claude = launch_args(Provider::Claude, &json!({
            "launchArgs": r#"--add-dir "fixture directory" --chrome"#,
        }), &[], true).unwrap();
        assert_eq!(claude, ["--add-dir", "fixture directory", "--chrome"]);
        for (provider, args) in [
            (Provider::Codex, "--listen ws://127.0.0.1:1234"),
            (Provider::Claude, "--permission-mode=bypassPermissions"),
        ] {
            assert!(launch_args(provider, &json!({"launchArgs":args}), &[], true).is_err());
        }
    }

    #[test]
    #[ignore = "requires the provider fixture executable and Node"]
    fn remaining_adapter_subprocesses() {
        let exe = std::env::var_os("T3_TEST_PROVIDER_FIXTURE").expect("T3_TEST_PROVIDER_FIXTURE");
        let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/remaining_provider_fixture.cjs");
        for (provider, mode) in [
            (Provider::Cursor, "approval-required"),
            (Provider::OpenCode, "approval-required"),
            (Provider::LocalAcp, "approval-required"),
            (Provider::Muse, "approval-required"),
            (Provider::Pi, "full-access"),
            (Provider::Pi, "approval-required"),
            (Provider::Pi, "auto-accept-edits"),
        ] {
            let workspace = tempfile::tempdir().unwrap();
            let mut options = LocalAcpOptions::new(&Value::Null, &Value::Null).unwrap();
            if provider == Provider::LocalAcp {
                let cache = workspace.path().join("caches/acp-registry");
                fs::create_dir_all(&cache).unwrap();
                fs::write(cache.join("registry.json"), json!({"agents":[{
                    "id":"fixture","version":"1.2.3",
                    "distribution":{"npx":{"package":"fixture@1.2.3","args":["acp"]}}
                }]}).to_string()).unwrap();
                options = options.with_registry(&workspace.path().join("userdata"), &json!({
                    "source":"registry","agentId":"fixture","distribution":"npx",
                }));
            }
            let mut turn = Turn {
                provider, executable: exe.clone().into(),
                environment: vec![
                    ("T3_PARITY_PROVIDER".into(), provider.driver().into()),
                    ("T3_PARITY_SCRIPT".into(), fixture.into()),
                ],
                launch_args: if provider == Provider::Pi {
                    pi::launch_args(r#"--skill="fixture skill" --offline"#, mode != "full-access").unwrap()
                } else { Vec::new() },
                local_acp: Some(options),
                cwd: workspace.path().to_owned(),
                model: (provider == Provider::Pi).then(|| "provider/model".into()),
                effort: None, service_tier: None, runtime_mode: mode.into(), plan: false,
                prompt: "question".into(), resume: None, fork_session: false, resume_cursor: None,
                images: Vec::new(), preview_thread_id: None, delivery_scope: None, preview: None,
                skill_state_dir: None, user_mcp_servers: Vec::new(), antigravity: None, instance: None, cursor: None,
            };
            let first = run_turn(&turn, || true, |_| Ok(())).unwrap_or_else(|error| panic!("{provider:?}: {error}"));
            assert_eq!(first.text, "answer", "{provider:?}");
            turn.resume = Some(first.session_id.clone());
            let resumed = run_turn(&turn, || true, |_| Ok(())).unwrap_or_else(|error| panic!("{provider:?}: {error}"));
            assert_eq!(resumed.text, "answer", "{provider:?}");
            assert_eq!(resumed.session_id, first.session_id);
            if provider == Provider::OpenCode {
                // A T3-started `opencode serve`, as Node; an ACP-era session ID still resumes.
                assert_eq!(first.session_id, "opencode-remote:local:v1:fixture-session");
                turn.resume = Some("fixture-session".into());
                let legacy = run_turn(&turn, || true, |_| Ok(())).unwrap();
                assert_eq!(legacy.session_id, first.session_id);
            }
            if provider == Provider::Pi && mode == "full-access" {
                turn.environment.push(("T3_PARITY_CANCEL".into(), "yes".into()));
                let result = run_turn(&turn, || !workspace.path().join("ready").exists(), |_| Ok(()));
                assert!(matches!(result, Err(error) if error == CANCELED));
                assert!(workspace.path().join("aborted").is_file());
            }
            if provider == Provider::Pi && mode == "approval-required" {
                turn.environment.push(("T3_PARITY_NO_EXTENSION".into(), "yes".into()));
                let result = run_turn(&turn, || true, |_| Ok(()));
                assert!(matches!(result, Err(error) if error.contains("could not load")));
            }
        }
    }

    use super::*;

    #[test]
    fn codex_message_limit_counts_bytes_and_excludes_lf() {
        let mut input = "é\r\n1234\nlast".as_bytes();
        assert_eq!(
            read_codex_line(&mut input, 3).unwrap().unwrap(),
            "é\r".as_bytes()
        );
        assert_eq!(
            read_codex_line(&mut input, 3).unwrap_err(),
            "Incoming message exceeded 3 bytes."
        );

        let mut input = "é\nend".as_bytes();
        assert_eq!(
            read_codex_line(&mut input, 3).unwrap().unwrap(),
            "é".as_bytes()
        );
        assert_eq!(read_codex_line(&mut input, 3).unwrap().unwrap(), b"end");
        assert_eq!(read_codex_line(&mut input, 3).unwrap(), None);
    }

    #[test]
    fn claude_reports_the_root_reply_model() {
        let session = "8d0dafab-45d3-45eb-abef-41b9e55d5ff9";
        let mut state = Transcript {
            session: Some(session.into()),
            started: true,
            cursor: None,
            messages: Vec::new(),
            final_text: None,
            complete: false,
            context_tokens: None,
            claude_request_at: SystemTime::now(),
            prompt_cache_expires_at: None,
            claude_calls: Default::default(),
        };
        let mut models = Vec::new();
        for (model, parent_tool) in [
            ("claude-opus-4-6-20260205", None),
            ("<synthetic>", None),
            ("claude-haiku-4-5", Some("tool")),
            ("someones-model", None),
        ] {
            let row = serde_json::json!({
                "type":"assistant", "session_id":session,
                "parent_tool_use_id":parent_tool, "message":{"model":model}
            });
            state
                .record(Provider::Claude, row, &mut |event| {
                    if let Event::Model(model) = event {
                        models.push(model.clone());
                    }
                    Ok(())
                })
                .unwrap();
        }
        assert_eq!(models, ["claude-opus-4-6-20260205", "someones-model"]);
    }

    #[test]
    fn claude_surfaces_credit_errors_without_emitting_a_reply() {
        let message = "Credit balance is too low";
        for row in [
            json!({
                "type": "assistant", "is_api_error_message": true,
                "message": {"content": [{"type": "text", "text": message}]}
            }),
            json!({"type": "result", "subtype": "success", "is_error": true, "result": message}),
            json!({"type": "result", "subtype": "error_during_execution", "errors": [message]}),
        ] {
            let mut state = Transcript {
                session: None,
                started: false,
                cursor: None,
                messages: Vec::new(),
                final_text: None,
                complete: false,
                context_tokens: None,
                claude_request_at: SystemTime::now(),
                prompt_cache_expires_at: None,
                claude_calls: Default::default(),
            };
            let error = state
                .record(Provider::Claude, row, &mut |_| panic!("error emitted as a reply"))
                .unwrap_err();
            assert!(error.contains(message), "{error}");
        }
    }

    #[test]
    fn claude_cursor_uses_the_last_root_assistant_message() {
        let session = "8d0dafab-45d3-45eb-abef-41b9e55d5ff9";
        let cursor = "68baa075-b7d4-4689-866b-96bd51e570c3";
        let mut state = Transcript {
            session: Some(session.into()),
            started: true,
            cursor: None,
            messages: Vec::new(),
            final_text: None,
            complete: false,
            context_tokens: None,
            claude_request_at: SystemTime::now(),
            prompt_cache_expires_at: None,
            claude_calls: Default::default(),
        };
        for (uuid, parent_tool) in [
            ("757295f0-9a23-4d4a-85f1-f12587f5ae0e", None),
            (cursor, None),
            ("a500df3a-adfc-4636-8341-062d033a8bcc", Some("tool")),
        ] {
            let row = serde_json::json!({
                "type":"assistant", "uuid":uuid, "session_id":session,
                "parent_tool_use_id":parent_tool, "message":{"id":"msg_not_the_cursor"}
            });
            state.record(Provider::Claude, row, &mut |_| Ok(())).unwrap();
        }
        assert_eq!(state.cursor.as_deref(), Some(cursor));
    }

    #[test]
    fn claude_cache_window_uses_root_usage_and_the_reported_ttl() {
        let session = "8d0dafab-45d3-45eb-abef-41b9e55d5ff9";
        let requested = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let mut state = Transcript {
            session: Some(session.into()),
            started: true,
            cursor: None,
            messages: Vec::new(),
            final_text: None,
            complete: false,
            context_tokens: None,
            claude_request_at: requested,
            prompt_cache_expires_at: None,
            claude_calls: Default::default(),
        };
        for (parent, hour, five_minutes, expected) in [
            (None, 0, 240_000, Some(300)),
            (Some("child-tool"), 240_000, 0, Some(300)),
            (None, 240_000, 1, Some(3600)),
            (None, 0, 0, None),
        ] {
            state.record(Provider::Claude, json!({
                "type":"assistant","session_id":session,"parent_tool_use_id":parent,
                "message":{"usage":{
                    "input_tokens":1,"cache_read_input_tokens":240000,
                    "cache_creation":{"ephemeral_1h_input_tokens":hour,"ephemeral_5m_input_tokens":five_minutes}
                }}
            }), &mut |_| Ok(())).unwrap();
            assert_eq!(state.context_tokens, Some(240_001));
            assert_eq!(state.prompt_cache_expires_at, expected.map(|ttl| requested + Duration::from_secs(ttl)));
        }
    }

    #[test]
    fn kiro_turns_open_a_session_set_its_options_and_answer_permission() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir
            .path()
            .join(if cfg!(windows) { "kiro.exe" } else { "kiro" });
        compiler::copy_fixture("provider", &exe);
        let mut turn = Turn {
            environment: Vec::new(),
            launch_args: Vec::new(),
            local_acp: None,
            provider: Provider::Kiro,
            executable: exe,
            cwd: dir.path().to_owned(),
            model: Some("fixture-model".into()),
            effort: None,
            service_tier: None,
            runtime_mode: "full-access".into(),
            plan: false,
            prompt: "fixture first".into(),
            resume: None,
            fork_session: false,
            preview_thread_id: None,
            delivery_scope: None,
            skill_state_dir: None, user_mcp_servers: crate::provider_run::user_mcp::launch_fixture(),
            antigravity: None, instance: None,
            cursor: None,
            resume_cursor: None,
            images: Vec::new(),
            preview: None,
        };
        let mut events = Vec::new();
        let result = run_exec(
            &turn,
            || true,
            |event| {
                events.push(match event {
                    Event::Model(model) => serde_json::json!({"model":model}),
                    Event::Request { .. } | Event::SteerFinished { .. } => unreachable!("Only Codex app-server emits runtime requests"),
                    Event::Started(session) => serde_json::json!({"started":session}),
                    Event::AssistantText(text) | Event::AssistantOutput { text, .. } => serde_json::json!({"text":text}),
                    Event::Subagent(_) => unreachable!("Only Codex app-server emits subagents"),
                    Event::Item(item) => {
                        serde_json::json!({"item":item.get("item_type").unwrap_or(&item["type"]),"status":item["status"]})
                    }
                });
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            (result.session_id.as_str(), result.text.as_str()),
            ("kiro-session", "Kiro done")
        );
        assert_eq!(
            events,
            [
                serde_json::json!({"started":"kiro-session"}),
                serde_json::json!({"item":"reasoning","status":"completed"}),
                serde_json::json!({"text":"Kiro response"}),
                serde_json::json!({"item":"command_execution","status":"pending"}),
                serde_json::json!({"item":"command_execution","status":"completed"}),
                serde_json::json!({"text":"Kiro done"}),
            ]
        );
        let log = fs::read_to_string(dir.path().join("acp-log")).unwrap();
        assert!(
            log.starts_with(
                "args acp --agent-engine=v3 --auth-method=cli
"
            ),
            "{log}"
        );
        assert!(
            log.contains(r#""configId":"model","value":"fixture-model""#),
            "{log}"
        );
        assert!(
            log.contains(r#""configId":"autopilot","value":"on""#),
            "{log}"
        );
        assert!(log.contains(r#""optionId":"yes""#), "{log}");
        assert!(
            log.contains(r#""hooks":{"enabled":true,"v2":true}"#),
            "{log}"
        );
        assert!(log.contains(r#""mcpServers":[{"name":"gh","command":"gh-mcp","args":["-v"],"env":[{"name":"TOKEN","value":"t"}]}]"#), "{log}");
        // A resumed turn loads the session; Approval required refuses the permission request.
        turn.resume = Some("kiro-session".into());
        turn.runtime_mode = "approval-required".into();
        turn.model = None;
        run_exec(&turn, || true, |_| Ok(())).unwrap();
        let log = fs::read_to_string(dir.path().join("acp-log")).unwrap();
        assert!(log.contains(r#""method":"session/load""#), "{log}");
        assert!(log.contains(r#""optionId":"no""#), "{log}");
        // A stopped turn ends with its agent.
        let error = run_exec(&turn, || false, |_| Ok(())).err().unwrap();
        assert_eq!(error, "Provider turn canceled");
    }

    #[test]
    fn fx_turns_open_a_session_set_its_options_and_answer_permission() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join(if cfg!(windows) { "fx.exe" } else { "fx" });
        compiler::copy_fixture("provider", &exe);
        let mut turn = Turn {
            environment: Vec::new(),
            launch_args: Vec::new(),
            local_acp: None,
            provider: Provider::Fx,
            executable: exe,
            cwd: dir.path().to_owned(),
            model: Some("codex:cx-model".into()),
            effort: Some("high".into()),
            service_tier: None,
            runtime_mode: "full-access".into(),
            plan: false,
            prompt: "fixture first".into(),
            resume: None,
            fork_session: false,
            preview_thread_id: None,
            delivery_scope: None,
            skill_state_dir: None, user_mcp_servers: crate::provider_run::user_mcp::launch_fixture(),
            antigravity: None, instance: None,
            cursor: None,
            resume_cursor: None,
            images: Vec::new(),
            preview: None,
        };
        let log = || {
            let log = fs::read_to_string(dir.path().join("acp-log")).unwrap();
            fs::remove_file(dir.path().join("acp-log")).unwrap();
            log
        };
        let mut events = Vec::new();
        let result = run_exec(
            &turn,
            || true,
            |event| {
                events.push(match event {
                    Event::Model(model) => serde_json::json!({"model":model}),
                    Event::Request { .. } | Event::SteerFinished { .. } => unreachable!("Only Codex app-server emits runtime requests"),
                    Event::Started(session) => serde_json::json!({"started":session}),
                    Event::AssistantText(text) | Event::AssistantOutput { text, .. } => serde_json::json!({"text":text}),
                    Event::Subagent(_) => unreachable!("Only Codex app-server emits subagents"),
                    Event::Item(item) => {
                        serde_json::json!({"item":item.get("item_type").unwrap_or(&item["type"]),"status":item["status"]})
                    }
                });
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            (result.session_id.as_str(), result.text.as_str()),
            ("fx-session", "fx done")
        );
        // What fx replays is no part of the turn.
        assert_eq!(
            events,
            [
                serde_json::json!({"started":"fx-session"}),
                serde_json::json!({"text":"fx response"}),
                serde_json::json!({"item":"command_execution","status":"pending"}),
                serde_json::json!({"item":"command_execution","status":"completed"}),
                serde_json::json!({"text":"fx done"}),
            ]
        );
        let first = log();
        assert!(first.contains(r#""mcpServers":[{"name":"gh","command":"gh-mcp","args":["-v"],"env":[{"name":"TOKEN","value":"t"}]}]"#), "{first}");
        // fx loads the user's MCP servers when asked, and starts on the backend the model names.
        assert!(first.contains(r#""_meta":{"fx":{"profileMcpServers":true}}"#), "{first}");
        let at = |needle: &str| first.find(needle).unwrap_or_else(|| panic!("{needle} in {first}"));
        assert!(
            at(r#""configId":"provider","value":"codex""#) < at(r#""configId":"model","value":"cx-model""#)
                && at(r#""configId":"model","value":"cx-model""#)
                    < at(r#""configId":"effort","value":"high""#)
                && at(r#""configId":"effort","value":"high""#)
                    < at(r#""configId":"mode","value":"full-access""#),
            "{first}"
        );
        assert!(first.contains(r#""optionId":"yes""#), "{first}");
        // A resumed turn loads the session; Supervised asks about commands, which are refused, and
        // writes the mode fx already reports. A thread without an effort starts at medium.
        turn.resume = Some("fx-session".into());
        turn.runtime_mode = "approval-required".into();
        turn.model = Some("gateway:gw-model".into());
        turn.effort = None;
        run_exec(&turn, || true, |_| Ok(())).unwrap();
        let second = log();
        assert!(second.contains(r#""method":"session/load""#), "{second}");
        assert!(second.contains(r#""configId":"effort","value":"medium""#), "{second}");
        assert!(second.contains(r#""configId":"mode","value":"ask""#), "{second}");
        assert!(!second.contains(r#""configId":"model""#), "{second}");
        assert!(second.contains(r#""optionId":"no""#), "{second}");
        // Auto runs the mode fx 0.0.13 calls `code`, and asks about everything.
        turn.runtime_mode = "auto".into();
        run_exec(&turn, || true, |_| Ok(())).unwrap();
        let third = log();
        assert!(third.contains(r#""configId":"mode","value":"code""#), "{third}");
        assert!(third.contains(r#""optionId":"no""#), "{third}");
        // A stopped turn cancels its prompt and waits for fx to answer it.
        turn.prompt = "fixture hold".into();
        let stopped = std::cell::Cell::new(false);
        let error = run_exec(
            &turn,
            || !stopped.get(),
            |event| {
                if matches!(event, Event::Item(_)) {
                    stopped.set(true);
                }
                Ok(())
            },
        )
        .err()
        .unwrap();
        assert_eq!(error, "Provider turn canceled");
        let last = log();
        assert!(last.contains(r#""method":"session/cancel""#), "{last}");
    }

    #[test]
    fn real_process_start_resume_errors_and_process_tree_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join(if cfg!(windows) {
            "provider.exe"
        } else {
            "provider"
        });
        compiler::copy_fixture("provider", &exe);
        fs::write(dir.path().join("workspace"), "test").unwrap();
        let mut turn = Turn {
            environment: Vec::new(),
            launch_args: Vec::new(),
            local_acp: None,
            provider: Provider::Codex,
            executable: exe,
            cwd: dir.path().to_owned(),
            model: Some("fixture-model".into()),
            effort: None,
            service_tier: None,
            runtime_mode: "approval-required".into(),
            plan: false,
            prompt: "fixture first".into(),
            resume: None,
            fork_session: false,
            preview_thread_id: None,
            delivery_scope: None,
            skill_state_dir: None, user_mcp_servers: Vec::new(),
            antigravity: None, instance: None,
            cursor: None,
            resume_cursor: None,
            images: Vec::new(),
            preview: None,
        };
        for (provider, expected) in [
            (Provider::Codex, "Codex response"),
            (Provider::Claude, "Claude response"),
        ] {
            turn.provider = provider;
            turn.resume = None;
            let option = match provider {
                Provider::Codex => "--enable fixture",
                Provider::Claude => "--add-dir 'fixture directory'",
                _ => unreachable!(),
            };
            turn.launch_args = launch_args(provider, &json!({"launchArgs":option}),
                &[("T3CODE_CODEX_LAUNCH_ARGS".into(), "".into())], true).unwrap();
            let command = turn.command(false).unwrap().0;
            assert!(command.get_args().any(|arg| arg == turn.launch_args[0].as_str()));
            let mut prompts = vec!["fixture first", "fixture continuation"];
            if provider == Provider::Codex {
                prompts.push("fixture large Codex output");
            }
            for prompt in prompts {
                turn.prompt = prompt.into();
                let mut events = Vec::new();
                let result = run_exec(
                    &turn,
                    || true,
                    |e| {
                        match e {
                            Event::Started(id) => events.push(id.clone()),
                            Event::AssistantText(text) => events.push(text.clone()),
                            Event::Item(_) | Event::Subagent(_) | Event::Model(_) | Event::AssistantOutput { .. } | Event::Request { .. } | Event::SteerFinished { .. } => {}
                        }
                        Ok(())
                    },
                )
                .unwrap();
                assert_eq!(result.text, expected);
                assert_eq!(events, [result.session_id.clone(), expected.into()]);
                turn.resume = Some(result.session_id);
            }
        }
        turn.provider = Provider::Codex;
        turn.launch_args.clear();
        turn.resume = None;
        for (prompt, error) in [
            ("fixture unfinished", "before completing"),
            ("fixture malformed", CODEX_JSON_ERROR),
        ] {
            turn.prompt = prompt.into();
            assert!(
                run_exec(&turn, || true, |_| Ok(()))
                    .err()
                    .unwrap()
                    .contains(error)
            );
        }
        turn.prompt = "fixture large Codex output".into();
        let pool = CodexPool::default();
        let mut large_items = 0;
        let completed = run(&turn, (&pool, "codex", "fixture", 1), || true, || false, |_| Ok(None), || Ok(None), |event| {
            if let Event::Item(item) = event {
                assert_eq!(item["aggregated_output"].as_str().unwrap().len(), 2 * 1024 * 1024);
                large_items += 1;
            }
            Ok(())
        }).unwrap();
        assert_eq!(large_items, 17);
        assert_eq!(completed.text, "Codex response");
        turn.prompt = "fixture rerouted".into();
        let mut rerouted = Vec::new();
        run(&turn, (&pool, "codex", "fixture", 1), || true, || false, |_| Ok(None), || Ok(None), |event| {
            if let Event::Model(model) = event {
                rerouted.push(model.clone());
            }
            Ok(())
        }).unwrap();
        assert_eq!(rerouted, ["gpt-5.4-mini"]);
        // The app server idles in the pool after its turn, still running in the folder.
        let folder = fs::canonicalize(&turn.cwd).unwrap();
        let live = || crate::workspace_lease::any_live(|cwd| cwd == folder);
        assert!(live());
        turn.prompt = "fixture malformed".into();
        assert_eq!(
            run(&turn, (&pool, "codex", "fixture", 1), || true, || false, |_| Ok(None), || Ok(None), |_| Ok(())).err().as_deref(),
            Some(CODEX_JSON_ERROR)
        );
        let fixture_mode = dir.path().join("codex-app-server-fixture");
        let session = "12345678-1234-4abc-8123-123456789abc";
        fs::write(&fixture_mode, "large").unwrap();
        assert_eq!(
            fork_codex(&turn.executable, &turn.cwd, &turn.environment, &turn.launch_args, session, None, || true).unwrap(),
            "12345678-1234-4abc-8123-123456789abd"
        );
        fs::write(&fixture_mode, "malformed").unwrap();
        assert_eq!(
            fork_codex(&turn.executable, &turn.cwd, &turn.environment, &turn.launch_args, session, None, || true).unwrap_err(),
            "Codex App Server protocol operation 'decode-wire-message' failed."
        );
        fs::remove_file(fixture_mode).unwrap();
        drop(pool);
        assert!(!live());
        turn.prompt = "fixture cancellation".into();
        assert!(
            run_exec(&turn, || !dir.path().join("started").exists(), |_| Ok(()))
                .err()
                .unwrap()
                .contains("canceled")
        );
        thread::sleep(Duration::from_millis(2300));
        assert!(!dir.path().join("orphan").exists());
    }
}

// Metadata jobs do not have a provider turn's MCP or preview grants.
pub(crate) fn title_command(binary: &Path, environment: &[(String, String)]) -> Command {
    let mut command = Command::new(binary);
    command.envs(environment.iter().map(|(key, value)| (key, value)));
    for key in std::env::vars_os().map(|(key, _)| key).chain(environment.iter().map(|(key, _)| key.into())) {
        if title_forbidden_env(&key.to_string_lossy()) {
            command.env_remove(key);
        }
    }
    command
}

fn title_forbidden_env(key: &str) -> bool {
    crate::serve::agent_vault::is_orchestrator_env(key)
        || crate::serve::preview::RELAY_ENV.into_iter().chain([
            crate::serve::preview::TOKEN_ENV,
            "T3_MCP_URL",
            "T3_MCP_BEARER_TOKEN",
            "T3_PI_MCP_EXTENSION_PATH",
        ]).any(|name| key.eq_ignore_ascii_case(name))
}

fn title_json(text: &str) -> Result<Value, String> {
    let start = text.find('{').ok_or("The provider returned no JSON title")?;
    serde_json::Deserializer::from_str(&text[start..])
        .into_iter()
        .next()
        .and_then(Result::ok)
        .ok_or_else(|| "The provider returned an invalid JSON title".into())
}
