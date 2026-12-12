//! A T3-started `opencode serve` on loopback, used when no external server URL is configured.
//! Ports Node's `OpenCodeRuntime.startOpenCodeServerProcess`: a random free port, a password
//! that is always set, readiness from the `server listening on` line, and retries while
//! OpenCode's shared database is locked. The server lives for one turn.
use super::*;
use crate::provider_run::Tree;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::Map;
use std::{
    io::BufRead,
    net::TcpListener,
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    thread,
};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_STARTUP_OUTPUT: usize = 64 * 1024;
const LOCKED_RETRIES: usize = 3;
const PASSWORD_ENV: &str = "OPENCODE_SERVER_PASSWORD";
const CONFIG_ENV: &str = "OPENCODE_CONFIG_CONTENT";

/// Session IDs from this server are stored under their own key, because each turn's port differs.
fn session_key() -> String {
    format!("{SESSION_PREFIX}local:")
}

/// Node's `parseServerUrlFromOutput`: `/server listening on\s+(https?:\/\/[^\s]+)/i`.
pub(super) fn listening_url(output: &str) -> Option<Url> {
    output.lines().find_map(|line| {
        const NEEDLE: &str = "server listening on";
        let at = line.to_ascii_lowercase().find(NEEDLE)?;
        let rest = &line[at + NEEDLE.len()..];
        if !rest.starts_with(char::is_whitespace) {
            return None;
        }
        let url = rest.split_whitespace().next()?;
        let lower = url.to_ascii_lowercase();
        (lower.starts_with("http://") || lower.starts_with("https://"))
            .then(|| server_url(url))
            .flatten()
    })
}

fn inherited(environment: &[(String, String)], name: &str) -> Option<String> {
    environment
        .iter()
        .rev()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.clone())
        .or_else(|| std::env::var(name).ok())
}

/// Node's `resolveOpenCodeServerPassword` for a server T3 starts: the configured password, else
/// the environment's, else a generated one kept in memory.
pub(super) fn password(
    configured: Option<&str>,
    environment: &[(String, String)],
) -> Result<String, String> {
    if let Some(password) = configured.filter(|password| !password.is_empty()) {
        return Ok(password.to_owned());
    }
    if let Some(password) = inherited(environment, PASSWORD_ENV).filter(|value| !value.is_empty()) {
        return Ok(password);
    }
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(|_| "Could not generate an OpenCode server password")?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

/// The configuration content passed to the server: the environment's (Node defaults to `{}`),
/// with this turn's T3 MCP servers added as local servers when the content is a JSON object.
fn config_content(environment: &[(String, String)], mcp: Map<String, Value>) -> String {
    let content = inherited(environment, CONFIG_ENV).unwrap_or_else(|| "{}".into());
    if mcp.is_empty() {
        return content;
    }
    let Ok(Value::Object(mut config)) = serde_json::from_str::<Value>(&content) else {
        return content;
    };
    let servers = config.entry("mcp").or_insert_with(|| json!({}));
    if let Some(servers) = servers.as_object_mut() {
        for (name, server) in mcp {
            let mut command = vec![server["command"].clone()];
            command.extend(server["args"].as_array().cloned().unwrap_or_default());
            servers.insert(
                name,
                json!({"type":"local","command":command,"enabled":true}),
            );
        }
    }
    Value::Object(config).to_string()
}

pub(super) struct Server {
    pub(super) url: Url,
    // Dropping the server stops its process group.
    _tree: Tree,
}

enum StartFailure {
    Locked(String),
    Other(String),
}

fn free_port() -> Result<u16, String> {
    TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .map(|address| address.port())
        .map_err(|_| "Failed to find an available port for OpenCode".into())
}

fn start_once(
    mut command: Command,
    active: &mut impl FnMut() -> bool,
    timeout: Duration,
) -> Result<Server, StartFailure> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut tree = Tree::new(&mut command).map_err(|error| {
        StartFailure::Other(format!("Failed to spawn OpenCode server process: {error}"))
    })?;
    let child = tree.child_mut();
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return Err(StartFailure::Other(
            "OpenCode server output is unavailable".into(),
        ));
    };
    let (lines, output) = mpsc::channel::<String>();
    // fire-and-forget: drains standard output until OpenCode closes it, so a full pipe never
    // blocks the server; lines after startup are discarded.
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        while reader.read_line(&mut line).is_ok_and(|read| read > 0) {
            let _ = lines.send(std::mem::take(&mut line));
        }
    });
    let errors = Arc::new(Mutex::new(Some(String::new())));
    let collected = Arc::clone(&errors);
    // fire-and-forget: drains standard error until OpenCode closes it, keeping a bounded tail
    // only while startup diagnostics are needed.
    thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut line = String::new();
        while reader.read_line(&mut line).is_ok_and(|read| read > 0) {
            if let Ok(mut tail) = collected.lock()
                && let Some(tail) = tail.as_mut()
            {
                tail.push_str(&line);
                if tail.len() > MAX_STARTUP_OUTPUT {
                    let cut = tail.len() - MAX_STARTUP_OUTPUT;
                    let cut = (cut..tail.len())
                        .find(|at| tail.is_char_boundary(*at))
                        .unwrap_or(0);
                    tail.drain(..cut);
                }
            }
            line.clear();
        }
    });
    let stderr_tail = || {
        errors
            .lock()
            .ok()
            .and_then(|tail| tail.clone())
            .unwrap_or_default()
    };
    let deadline = Instant::now() + timeout;
    let mut stdout_text = String::new();
    loop {
        if !active() {
            return Err(StartFailure::Other(super::super::CANCELED.into()));
        }
        match output.recv_timeout(Duration::from_millis(50)) {
            Ok(line) => {
                stdout_text.push_str(&line);
                if let Some(url) = listening_url(&stdout_text) {
                    if let Ok(mut tail) = errors.lock() {
                        *tail = None;
                    }
                    return Ok(Server { url, _tree: tree });
                }
                if stdout_text.len() > MAX_STARTUP_OUTPUT {
                    let cut = stdout_text.len() - MAX_STARTUP_OUTPUT;
                    let cut = (cut..stdout_text.len())
                        .find(|at| stdout_text.is_char_boundary(*at))
                        .unwrap_or(0);
                    stdout_text.drain(..cut);
                }
                continue;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => thread::sleep(Duration::from_millis(50)),
        }
        if let Ok(Some(status)) = tree.try_wait() {
            // Let trailing diagnostics drain, as Node does for 500 ms.
            thread::sleep(Duration::from_millis(100));
            let stderr = stderr_tail();
            let code = status
                .code()
                .map_or_else(|| "null".to_owned(), |code| code.to_string());
            let detail = [
                Some(format!(
                    "OpenCode server exited before startup completed (code: {code})."
                )),
                (!stdout_text.trim().is_empty())
                    .then(|| format!("stdout:\n{}", stdout_text.trim())),
                (!stderr.trim().is_empty()).then(|| format!("stderr:\n{}", stderr.trim())),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("\n\n");
            let lower = stderr.to_ascii_lowercase();
            return Err(
                if stderr.contains("SQLITE_BUSY") || lower.contains("database is locked") {
                    StartFailure::Locked(detail)
                } else {
                    StartFailure::Other(detail)
                },
            );
        }
        if Instant::now() >= deadline {
            return Err(StartFailure::Other(format!(
                "Timed out waiting for OpenCode server start after {}ms.",
                timeout.as_millis()
            )));
        }
    }
}

/// Starts the server, retrying only while OpenCode's shared database is locked.
fn start(
    mut command: impl FnMut() -> Result<Command, String>,
    active: &mut impl FnMut() -> bool,
    timeout: Duration,
) -> Result<Server, String> {
    let mut attempt = 0;
    loop {
        match start_once(command()?, active, timeout) {
            Ok(server) => return Ok(server),
            Err(StartFailure::Locked(_)) if attempt < LOCKED_RETRIES => {
                attempt += 1;
                thread::sleep(Duration::from_millis(250));
            }
            Err(StartFailure::Locked(detail) | StartFailure::Other(detail)) => return Err(detail),
        }
    }
}

pub(in super::super) fn run(
    turn: &Turn,
    configured_password: Option<&str>,
    options: &[Value],
    active: impl FnMut() -> bool,
    emit: impl FnMut(&Event) -> Result<(), String>,
) -> Result<Completed, String> {
    let key = session_key();
    // A conversation begun over OpenCode's ACP command stored the bare OpenCode session ID; the
    // server API reaches the same session through OpenCode 1's routes.
    let legacy;
    let previous = match turn.resume.as_deref() {
        Some(session) if session.starts_with(SESSION_PREFIX) => {
            Some(session.strip_prefix(&key).ok_or(
                "The external OpenCode connection changed since this conversation started",
            )?)
        }
        Some(session) => {
            legacy = format!("v1:{session}");
            Some(legacy.as_str())
        }
        None => None,
    };
    let password = password(configured_password, &turn.environment)?;
    let content = config_content(&turn.environment, turn.mcp_servers()?);
    let executable = super::super::binary(&turn.executable)?;
    let mut active = active;
    let server = start(
        || {
            let port = free_port()?;
            let mut command = Command::new(&executable);
            command
                .args(["serve", "--hostname=127.0.0.1", &format!("--port={port}")])
                .current_dir(&turn.cwd);
            turn.apply_environment(&mut command);
            command
                .env(PASSWORD_ENV, &password)
                .env(CONFIG_ENV, &content);
            Ok(command)
        },
        &mut active,
        STARTUP_TIMEOUT,
    )?;
    let remote = Remote::new(server.url.clone(), &password, variant(options));
    let result = run_session(turn, &remote, &key, previous, active, emit);
    drop(server);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listening_url_matches_node() {
        let url = listening_url("booting\nopencode server listening on http://127.0.0.1:4096\n");
        assert_eq!(url.unwrap().as_str(), "http://127.0.0.1:4096/");
        assert!(listening_url("Server Listening On  https://localhost:1/x").is_some());
        assert!(listening_url("server listening onhttp://127.0.0.1:1").is_none());
        assert!(listening_url("server listening on ftp://127.0.0.1:1").is_none());
        assert!(listening_url("listening on http://127.0.0.1:1").is_none());
    }

    #[test]
    fn password_prefers_configured_then_environment_then_generated() {
        let environment = [(PASSWORD_ENV.to_owned(), "from-env".to_owned())];
        assert_eq!(password(Some("set"), &environment).unwrap(), "set");
        assert_eq!(password(Some(""), &environment).unwrap(), "from-env");
        let empty = [(PASSWORD_ENV.to_owned(), String::new())];
        let generated = password(None, &empty).unwrap();
        // 32 random bytes in unpadded base64url, as Node's `Base64Url.encode`.
        assert_eq!(generated.len(), 43);
        assert_ne!(generated, password(None, &empty).unwrap());
    }

    #[test]
    fn config_content_defaults_and_adds_local_mcp_servers() {
        assert_eq!(
            config_content(&[], Map::new()),
            std::env::var(CONFIG_ENV).unwrap_or("{}".into())
        );
        let mut mcp = Map::new();
        mcp.insert(
            "t3".into(),
            json!({"command":"t3.exe","args":["__agent-mcp","dir","run"]}),
        );
        let environment = [(
            CONFIG_ENV.to_owned(),
            r#"{"mcp":{"mine":{"type":"remote"}},"x":1}"#.to_owned(),
        )];
        let content: Value =
            serde_json::from_str(&config_content(&environment, mcp.clone())).unwrap();
        assert_eq!(content["x"], 1);
        assert_eq!(content["mcp"]["mine"]["type"], "remote");
        assert_eq!(
            content["mcp"]["t3"],
            json!({"type":"local","command":["t3.exe","__agent-mcp","dir","run"],"enabled":true})
        );
        let invalid = [(CONFIG_ENV.to_owned(), "not json".to_owned())];
        assert_eq!(config_content(&invalid, mcp), "not json");
    }

    /// A shell command standing in for `opencode serve`.
    fn shell(script: &str) -> Command {
        #[cfg(windows)]
        {
            let mut command = Command::new("cmd");
            command.args(["/D", "/C", script]);
            command
        }
        #[cfg(unix)]
        {
            let mut command = Command::new("sh");
            command.args(["-c", script]);
            command
        }
    }

    #[test]
    fn start_waits_for_readiness_and_retries_only_a_locked_database() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let ready = format!(
            "echo opencode server listening on http://{}",
            listener.local_addr().unwrap()
        );
        let mut active = || true;
        let server = start(|| Ok(shell(&ready)), &mut active, Duration::from_secs(10)).unwrap();
        assert_eq!(server.url.host_str(), Some("127.0.0.1"));

        let mut attempts = 0;
        let locked = start(
            || {
                attempts += 1;
                Ok(shell("echo SQLITE_BUSY: database is locked 1>&2 && exit 3"))
            },
            &mut active,
            Duration::from_secs(10),
        )
        .err()
        .unwrap();
        assert_eq!(attempts, 1 + LOCKED_RETRIES);
        assert!(locked.contains("code: 3"), "{locked}");
        assert!(locked.contains("database is locked"), "{locked}");

        let mut attempts = 0;
        let failed = start(
            || {
                attempts += 1;
                Ok(shell("echo bad config 1>&2 && exit 2"))
            },
            &mut active,
            Duration::from_secs(10),
        )
        .err()
        .unwrap();
        assert_eq!(attempts, 1);
        assert!(failed.contains("stderr:\nbad config"), "{failed}");

        let mut canceled = || false;
        let error = start(|| Ok(shell(&ready)), &mut canceled, Duration::from_secs(10))
            .err()
            .unwrap();
        assert_eq!(error, super::super::super::CANCELED);
    }
}
