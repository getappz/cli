//! OpenCode 2's external HTTP and server-sent event transport.
use super::{Completed, Event, Turn, acp};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    cell::RefCell,
    io::{BufReader, Read},
    sync::mpsc::{self, Receiver, RecvTimeoutError},
    time::{Duration, Instant},
};
use url::Url;

pub(super) mod managed;
mod v1;

pub(super) const SESSION_PREFIX: &str = "opencode-remote:";
const TIMEOUT: Duration = Duration::from_secs(15);
const MAX_RESPONSE: u64 = 8 * 1024 * 1024;

pub(crate) fn server_url(value: &str) -> Option<Url> {
    let url = Url::parse(value.trim()).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none())
    .then_some(url)
}

pub(super) struct Remote {
    url: Url,
    authorization: Option<String>,
    variant: Option<String>,
}

impl Remote {
    pub(super) fn from_config(config: &Value, selection: &Value) -> Result<Option<Self>, String> {
        let Some(url) = config["serverUrl"]
            .as_str()
            .map(str::trim)
            .filter(|url| !url.is_empty())
        else {
            return Ok(None);
        };
        let url = server_url(url).ok_or("Invalid OpenCode server URL")?;
        let password = match config.get("serverPassword") {
            None | Some(Value::Null) => "",
            Some(Value::String(password)) if password != "••••••" && !password.contains('\0') => {
                password.trim()
            }
            _ => return Err("OpenCode server password is unavailable".into()),
        };
        let options = selection["options"].as_array().map(Vec::as_slice);
        Ok(Some(Self::new(
            url,
            password,
            variant(options.unwrap_or_default()),
        )))
    }

    fn new(url: Url, password: &str, variant: Option<String>) -> Self {
        Self {
            url,
            authorization: (!password.is_empty())
                .then(|| format!("Basic {}", STANDARD.encode(format!("opencode:{password}")))),
            variant,
        }
    }

    fn request(&self, agent: &ureq::Agent, method: &str, route: &str) -> ureq::Request {
        // Route parameters are validated before interpolation, and redirects are disabled.
        let url = format!("{}{route}", self.url.as_str().trim_end_matches('/'));
        let request = agent.request(method, &url);
        match &self.authorization {
            Some(authorization) => request.set("Authorization", authorization),
            None => request,
        }
    }

    fn json(
        &self,
        agent: &ureq::Agent,
        method: &str,
        route: &str,
        body: Option<Value>,
    ) -> Result<Value, String> {
        self.json_at(agent, method, route, body, None)
    }

    fn json_at(
        &self,
        agent: &ureq::Agent,
        method: &str,
        route: &str,
        body: Option<Value>,
        directory: Option<&str>,
    ) -> Result<Value, String> {
        let mut request = self
            .request(agent, method, route)
            .set("Accept", "application/json");
        if let Some(directory) = directory {
            request = request.query("directory", directory);
        }
        let response = match body {
            Some(body) => request
                .set("Content-Type", "application/json")
                .send_string(&body.to_string()),
            None => request.call(),
        }
        .map_err(|error| match error {
            ureq::Error::Status(401 | 403, _) => "OpenCode server rejected the credentials",
            _ => "OpenCode server request failed",
        })?;
        match response.status() {
            204 => Ok(Value::Null),
            200..=299 => {
                let mut bytes = Vec::new();
                response
                    .into_reader()
                    .take(MAX_RESPONSE + 1)
                    .read_to_end(&mut bytes)
                    .map_err(|_| "Could not read OpenCode server response")?;
                if bytes.len() as u64 > MAX_RESPONSE {
                    return Err("OpenCode server response is too large".into());
                }
                serde_json::from_slice(&bytes)
                    .map_err(|_| "Invalid OpenCode server response".into())
            }
            _ => Err("OpenCode server returned an unexpected status".into()),
        }
    }

    fn events(
        &self,
        route: &str,
        directory: Option<&str>,
    ) -> Result<Option<Receiver<Value>>, String> {
        let agent = ureq::AgentBuilder::new()
            .redirects(0)
            .timeout_connect(TIMEOUT)
            .timeout_read(Duration::from_secs(45))
            .build();
        let mut request = self
            .request(&agent, "GET", route)
            .set("Accept", "text/event-stream");
        if let Some(directory) = directory {
            request = request.query("directory", directory);
        }
        let response = match request.call() {
            Ok(response) => response,
            Err(ureq::Error::Status(404 | 405, _)) => return Ok(None),
            Err(ureq::Error::Status(401 | 403, _)) => {
                return Err("OpenCode server rejected the credentials".into());
            }
            Err(_) => return Err("Could not subscribe to external OpenCode events".into()),
        };
        if response.status() != 200
            || !response.header("Content-Type").is_some_and(|kind| {
                kind.split(';')
                    .next()
                    .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("text/event-stream"))
            })
        {
            return Ok(None);
        }
        let (send, receive) = mpsc::sync_channel(32);
        std::thread::spawn(move || {
            let mut stream = BufReader::new(response.into_reader());
            let mut data = Vec::new();
            while let Some(line) = acp::read_line(&mut stream) {
                let line = line.strip_suffix(b"\n").unwrap_or(&line);
                let line = line.strip_suffix(b"\r").unwrap_or(line);
                if let Some(fragment) = line.strip_prefix(b"data:") {
                    if data.len() + fragment.len() + 1 > MAX_RESPONSE as usize {
                        break;
                    }
                    data.extend_from_slice(fragment.strip_prefix(b" ").unwrap_or(fragment));
                    data.push(b'\n');
                } else if line.is_empty() && !data.is_empty() {
                    let Ok(event) = serde_json::from_slice(&data) else {
                        break;
                    };
                    if send.send(event).is_err() {
                        break;
                    }
                    data.clear();
                }
            }
        });
        Ok(Some(receive))
    }
}

/// The model variant a selection's options request, if any.
pub(super) fn variant(options: &[Value]) -> Option<String> {
    options
        .iter()
        .find(|option| option["id"] == "variant")
        .and_then(|option| option["value"].as_str())
        .filter(|variant| !matches!(*variant, "default" | ""))
        .map(str::to_owned)
}

fn segment(value: &Value) -> Option<&str> {
    value.as_str().filter(|value| {
        !value.is_empty()
            && value.len() <= 200
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    })
}

const PERMISSION_OPTIONS: &[(&str, &str, &str)] = &[
    ("accept", "Allow once", "once"),
    ("decline", "Deny", "reject"),
    ("cancel", "Cancel turn", "cancel"),
];

pub(super) fn run(
    turn: &Turn,
    remote: &Remote,
    active: impl FnMut() -> bool,
    emit: impl FnMut(&Event) -> Result<(), String>,
) -> Result<Completed, String> {
    let key = format!(
        "{SESSION_PREFIX}{:x}:",
        Sha256::digest(remote.url.as_str().trim_end_matches('/'))
    );
    let previous = turn
        .resume
        .as_deref()
        .map(|session| {
            session
                .strip_prefix(&key)
                .ok_or("The external OpenCode connection changed since this conversation started")
        })
        .transpose()?;
    run_session(turn, remote, &key, previous, active, emit)
}

/// Runs a turn whose stored session IDs start with `key`; `previous` is the stored ID without it.
fn run_session(
    turn: &Turn,
    remote: &Remote,
    key: &str,
    previous: Option<&str>,
    active: impl FnMut() -> bool,
    mut emit: impl FnMut(&Event) -> Result<(), String>,
) -> Result<Completed, String> {
    let edit = match turn.runtime_mode.as_str() {
        "approval-required" | "auto" => "ask",
        "auto-accept-edits" | "full-access" => "allow",
        _ => return Err("Unsupported external OpenCode runtime mode".into()),
    };
    if (turn.prompt.trim().is_empty() && turn.images.is_empty())
        || turn.prompt.len() > super::MAX_PROMPT_BYTES
    {
        return Err("Invalid provider prompt".into());
    }
    let directory = turn.cwd.to_str().ok_or("Invalid OpenCode workspace path")?;
    let permission =
        |action, resource, effect| json!({"action":action,"resource":resource,"effect":effect});
    let rules = if turn.runtime_mode == "full-access" {
        vec![permission("*", "*", "allow")]
    } else {
        vec![
            permission("*", "*", "ask"),
            permission("read", "*", "allow"),
            permission("grep", "*", "allow"),
            permission("glob", "*", "allow"),
            permission("list", "*", "allow"),
            permission("shell", "*", "ask"),
            permission("edit", "*", edit),
            permission("external_directory", "*", "ask"),
            permission("task", "*", "deny"),
            permission("subagent", "*", "deny"),
            permission("read", "*.env", "ask"),
            permission("read", "*.env.*", "ask"),
            permission("read", "*.env.example", "allow"),
        ]
    };
    let model = turn
        .model
        .as_deref()
        .filter(|model| *model != "default")
        .map(|model| {
            let (provider, id) = model
                .split_once('/')
                .filter(|(provider, id)| !provider.is_empty() && !id.is_empty())
                .ok_or("OpenCode models must use provider/model format")?;
            let mut model = json!({"providerID":provider,"id":id});
            if let Some(variant) = &remote.variant {
                model["variant"] = json!(variant);
            }
            Ok::<_, &str>(model)
        })
        .transpose()?;
    let agent = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(TIMEOUT)
        .build();
    let active = RefCell::new(active);
    let active = || (active.borrow_mut())();
    let stream = match previous {
        Some(id) if id.starts_with("v1:") => None,
        _ => remote.events("/api/event", None)?,
    };
    let Some(events) = stream else {
        if previous.is_some_and(|id| !id.starts_with("v1:")) {
            return Err("The external OpenCode 2 session is unavailable".into());
        }
        return v1::run(
            turn, remote, key, previous, rules, model, &active, &mut emit,
        );
    };
    // OpenCode 2 omits file URIs for external servers, which may run on a different filesystem.
    if turn.prompt.trim().is_empty() {
        return Err("An external OpenCode 2 turn requires text".into());
    }
    if !active() {
        return Err(super::CANCELED.into());
    }
    let session = if let Some(id) = previous {
        if segment(&json!(id)).is_none() {
            return Err("Invalid OpenCode session ID".into());
        }
        let route = format!("/api/session/{id}");
        let current = remote.json(&agent, "GET", &route, None)?;
        if current["data"]["id"] != id || current["data"]["location"]["directory"] != directory {
            return Err("The external OpenCode session belongs to a different workspace".into());
        }
        let running = remote.json(&agent, "GET", "/api/session/active", None)?;
        if !running.is_object() || running.get(id).is_some() {
            return Err("The external OpenCode session is already running".into());
        }
        remote.json(&agent, "PATCH", &route, Some(json!({"permissions":rules})))?;
        if let Some(model) = model.filter(|model| current["data"]["model"] != *model) {
            remote.json(
                &agent,
                "POST",
                &format!("{route}/model"),
                Some(json!({"model":model})),
            )?;
        }
        id.to_owned()
    } else {
        let mut body = json!({"location":{"directory":directory},"permissions":rules});
        if let Some(model) = model {
            body["model"] = model;
        }
        let created = remote.json(&agent, "POST", "/api/session", Some(body))?;
        let id = segment(&created["data"]["id"]).ok_or("OpenCode returned no session ID")?;
        if created["data"]["location"]["directory"] != directory {
            return Err("OpenCode opened a different workspace".into());
        }
        id.to_owned()
    };
    if !active() {
        return Err(super::CANCELED.into());
    }
    let stored = format!("{key}{session}");
    let route = format!("/api/session/{session}");
    emit(&Event::Started(stored.clone()))?;
    if !active() {
        return Err(super::CANCELED.into());
    }
    let admitted = remote.json(
        &agent,
        "POST",
        &format!("{route}/prompt"),
        Some(json!({"text":turn.prompt})),
    );
    let result = admitted.and_then(|admitted| {
        let Some(message) = segment(&admitted["data"]["id"]) else {
            return Err("OpenCode did not admit the requested prompt".into());
        };
        if admitted["data"]["sessionID"] != session {
            return Err("OpenCode did not admit the requested prompt".into());
        }
        read_turn(
            turn, remote, &agent, &events, &session, message, &route, &active, &mut emit,
        )
    });
    if result.is_err() {
        let abort = ureq::AgentBuilder::new()
            .redirects(0)
            .timeout(Duration::from_secs(3))
            .build();
        let _ = remote.json(&abort, "POST", &format!("{route}/interrupt"), None);
    }
    result.map(|text| Completed {
        session_id: stored,
        cursor: None,
        text,
        completed_at: None,
        context_tokens: None,
        prompt_cache_expires_at: None,
    })
}

fn read_turn(
    turn: &Turn,
    remote: &Remote,
    agent: &ureq::Agent,
    events: &Receiver<Value>,
    session: &str,
    message: &str,
    route: &str,
    active: &impl Fn() -> bool,
    emit: &mut impl FnMut(&Event) -> Result<(), String>,
) -> Result<String, String> {
    let deadline = Instant::now() + Duration::from_secs(24 * 60 * 60);
    let mut started = false;
    let mut delivered = false;
    let mut texts: Vec<(String, String, bool)> = Vec::new();
    while active() {
        if Instant::now() >= deadline {
            return Err("OpenCode turn timed out".into());
        }
        let event = match events.recv_timeout(Duration::from_millis(200)) {
            Ok(event) => event,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                return Err("OpenCode event stream closed before the turn ended".into());
            }
        };
        let data = &event["data"];
        let kind = event["type"].as_str();
        let event_session = if kind == Some("form.created") {
            &data["form"]["sessionID"]
        } else {
            &data["sessionID"]
        };
        if event_session != session {
            continue;
        }
        if kind == Some("session.execution.started") {
            started = true;
        }
        if kind == Some("session.inbox.delivered") && data["inboxID"] == message {
            delivered = true;
        }
        if !started || !delivered {
            if started && kind == Some("session.execution.failed") {
                return Err("OpenCode failed before delivering the prompt".into());
            }
            continue;
        }
        match kind {
            Some("session.text.delta" | "session.text.ended") => {
                let Some(message) = segment(&data["assistantMessageID"]) else {
                    continue;
                };
                let Some(ordinal) = data["ordinal"].as_u64() else {
                    continue;
                };
                let id = format!("{message}:{ordinal}");
                let index = texts
                    .iter()
                    .position(|(key, _, _)| *key == id)
                    .unwrap_or_else(|| {
                        texts.push((id.clone(), String::new(), true));
                        texts.len() - 1
                    });
                let (_, text, streaming) = &mut texts[index];
                if !*streaming {
                    continue;
                }
                if let Some(final_text) = data["text"].as_str() {
                    *text = final_text.into();
                    *streaming = false;
                } else if let Some(delta) = data["delta"].as_str() {
                    text.push_str(delta);
                }
                emit(&Event::AssistantOutput {
                    id,
                    text: text.clone(),
                    streaming: *streaming,
                })?;
            }
            Some("permission.asked") => {
                let id = segment(&data["id"]).ok_or("Invalid OpenCode permission request")?;
                let action = data["action"].as_str().unwrap_or("tool");
                let resource = data["resources"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .take(8)
                    .collect::<Vec<_>>()
                    .join("\n");
                let decision = super::approve(
                    turn,
                    &format!("Allow OpenCode {action}?\n{resource}"),
                    PERMISSION_OPTIONS,
                    active,
                )?;
                let body = match decision.as_deref() {
                    Some("once") => json!({"decision":"once"}),
                    Some("cancel") => return Err(super::CANCELED.into()),
                    _ => json!({"decision":"reject","message":"The user declined this request."}),
                };
                remote.json(
                    agent,
                    "POST",
                    &format!("{route}/permission/{id}/reply"),
                    Some(body),
                )?;
            }
            Some("form.created") if data["form"]["sessionID"] == session => {
                let id = segment(&data["form"]["id"]).ok_or("Invalid OpenCode form request")?;
                remote.json(agent, "DELETE", &format!("{route}/form/{id}"), None)?;
            }
            Some("session.execution.interrupted") => return Err(super::CANCELED.into()),
            Some("session.execution.failed") => return Err("External OpenCode turn failed".into()),
            Some("session.execution.succeeded") => {
                for (id, text, streaming) in &texts {
                    if *streaming {
                        emit(&Event::AssistantOutput {
                            id: id.clone(),
                            text: text.clone(),
                            streaming: false,
                        })?;
                    }
                }
                return Ok(texts
                    .into_iter()
                    .map(|(_, text, _)| text)
                    .collect::<Vec<_>>()
                    .join("\n"));
            }
            _ => {}
        }
    }
    Err(super::CANCELED.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, Write},
        net::{TcpListener, TcpStream},
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
    };

    fn respond(stream: &mut TcpStream, status: &str, content_type: &str, body: &str) {
        write!(stream, "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    }

    fn read_request(stream: &mut TcpStream) -> (String, String, Vec<u8>) {
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(stream);
        let mut first = String::new();
        reader.read_line(&mut first).unwrap();
        let mut authenticated = false;
        let mut content_length = 0;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" || line.is_empty() {
                break;
            }
            let (name, value) = line.split_once(':').unwrap();
            if name.eq_ignore_ascii_case("authorization") {
                authenticated = value.trim() == "Basic b3BlbmNvZGU6dGVzdC1wYXNzd29yZA==";
            } else if name.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap();
            }
        }
        assert!(authenticated);
        let mut body = vec![0; content_length];
        reader.read_exact(&mut body).unwrap();
        let mut words = first.split_whitespace();
        (
            words.next().unwrap().into(),
            words.next().unwrap().into(),
            body,
        )
    }

    fn remote_turn(cwd: String, config: Value) -> Turn {
        Turn {
            provider: super::super::Provider::OpenCode,
            executable: "nonexistent-fixture-executable".into(),
            environment: vec![("OPENCODE_SERVER_PASSWORD".into(), "must-not-forward".into())],
            launch_args: Vec::new(),
            local_acp: Some(super::super::LocalAcpOptions::new(&config, &Value::Null).unwrap()),
            cwd: cwd.into(),
            model: None,
            effort: None,
            service_tier: None,
            runtime_mode: "approval-required".into(),
            plan: false,
            prompt: "fixture question".into(),
            resume: None,
            fork_session: false,
            resume_cursor: None,
            images: Vec::new(),
            preview_thread_id: None,
            delivery_scope: None,
            preview: None,
            skill_state_dir: None,
            antigravity: None,
            instance: None,
            cursor: None,
        }
    }

    #[test]
    fn remote_opencode_runs_and_resumes_without_a_cli() {
        let workspace = tempfile::tempdir().unwrap();
        let cwd = workspace.path().to_str().unwrap().to_owned();
        let directory = cwd.clone();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/gateway", listener.local_addr().unwrap());
        let config = json!({"serverUrl":url,"serverPassword":"test-password"});
        let abort = Arc::new(AtomicBool::new(false));
        let signal = Arc::clone(&abort);
        let server = std::thread::spawn(move || {
            let mut events = None::<TcpStream>;
            let mut routes = Vec::new();
            for _ in 0..14 {
                let (mut stream, _) = listener.accept().unwrap();
                let (method, uri, body) = read_request(&mut stream);
                let method = method.as_str();
                let route = uri.strip_prefix("/gateway").unwrap();
                routes.push(format!("{method} {route}"));
                let session =
                    json!({"data":{"id":"ses_fixture","location":{"directory":directory}}});
                match (method, route) {
                    ("GET", "/api/event") => {
                        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n: heartbeat\r\n\r\n").unwrap();
                        events = Some(stream);
                    }
                    ("POST", "/api/session") => {
                        let value: Value = serde_json::from_slice(&body).unwrap();
                        assert_eq!(value["location"]["directory"], directory);
                        assert_eq!(value["permissions"][0]["effect"], "ask");
                        respond(
                            &mut stream,
                            "200 OK",
                            "application/json",
                            &session.to_string(),
                        );
                    }
                    ("GET", "/api/session/ses_fixture") => {
                        respond(
                            &mut stream,
                            "200 OK",
                            "application/json",
                            &session.to_string(),
                        );
                    }
                    ("GET", "/api/session/active") => {
                        respond(&mut stream, "200 OK", "application/json", "{}")
                    }
                    ("PATCH", "/api/session/ses_fixture") => {
                        respond(&mut stream, "204 No Content", "application/json", "")
                    }
                    ("POST", "/api/session/ses_fixture/prompt") => {
                        let value: Value = serde_json::from_slice(&body).unwrap();
                        assert_eq!(value["text"], "fixture question");
                        respond(
                            &mut stream,
                            "200 OK",
                            "application/json",
                            r#"{"data":{"sessionID":"ses_fixture","id":"msg_user"}}"#,
                        );
                        if routes.len() == 13 {
                            signal.store(true, Ordering::Release);
                            continue;
                        }
                        let events = events.as_mut().unwrap();
                        for (kind, data) in [
                            (
                                "session.execution.succeeded",
                                json!({"sessionID":"ses_other"}),
                            ),
                            (
                                "session.execution.started",
                                json!({"sessionID":"ses_fixture"}),
                            ),
                            (
                                "session.inbox.delivered",
                                json!({"sessionID":"ses_fixture","inboxID":"msg_other"}),
                            ),
                            (
                                "session.text.delta",
                                json!({"sessionID":"ses_fixture","assistantMessageID":"msg_stale","ordinal":0,"delta":"stale"}),
                            ),
                            (
                                "session.inbox.delivered",
                                json!({"sessionID":"ses_fixture","inboxID":"msg_user"}),
                            ),
                            (
                                "session.text.delta",
                                json!({"sessionID":"ses_other","assistantMessageID":"msg_foreign","ordinal":0,"delta":"foreign"}),
                            ),
                            (
                                "session.text.delta",
                                json!({"sessionID":"ses_fixture","assistantMessageID":"msg_answer","ordinal":0,"delta":"fixture"}),
                            ),
                            (
                                "session.text.ended",
                                json!({"sessionID":"ses_fixture","assistantMessageID":"msg_answer","ordinal":0,"text":"fixture answer"}),
                            ),
                            (
                                "session.execution.succeeded",
                                json!({"sessionID":"ses_fixture"}),
                            ),
                        ] {
                            write!(events, "data: {}\r\n\r\n", json!({"type":kind,"data":data}))
                                .unwrap();
                        }
                    }
                    ("POST", "/api/session/ses_fixture/interrupt") => {
                        respond(&mut stream, "200 OK", "application/json", "{}")
                    }
                    _ => panic!("Unexpected fake OpenCode request {method} {route}"),
                }
            }
            assert_eq!(
                routes,
                [
                    "GET /api/event",
                    "POST /api/session",
                    "POST /api/session/ses_fixture/prompt",
                    "GET /api/event",
                    "GET /api/session/ses_fixture",
                    "GET /api/session/active",
                    "PATCH /api/session/ses_fixture",
                    "POST /api/session/ses_fixture/prompt",
                    "GET /api/event",
                    "GET /api/session/ses_fixture",
                    "GET /api/session/active",
                    "PATCH /api/session/ses_fixture",
                    "POST /api/session/ses_fixture/prompt",
                    "POST /api/session/ses_fixture/interrupt",
                ]
            );
        });
        let mut turn = remote_turn(cwd, config);
        for _ in 0..2 {
            let mut output = Vec::new();
            let result = super::super::run_exec(
                &turn,
                || true,
                |event| {
                    if let Event::AssistantOutput { text, .. } = event {
                        output.push(text.clone());
                    }
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(result.text, "fixture answer");
            assert_eq!(output, ["fixture", "fixture answer"]);
            if let Some(prior) = &turn.resume {
                assert_eq!(*prior, result.session_id);
            }
            turn.resume = Some(result.session_id);
        }
        assert!(
            matches!(super::super::run_exec(&turn, || !abort.load(Ordering::Acquire), |_| Ok(())),
            Err(error) if error == super::super::CANCELED)
        );
        turn.resume = Some("foreign-local-session".into());
        assert!(matches!(super::super::run_exec(&turn, || true, |_| Ok(())),
            Err(error) if error.contains("connection changed")));
        server.join().unwrap();
    }

    #[test]
    fn remote_opencode_v1_fallback_owns_the_assistant_message() {
        let workspace = tempfile::tempdir().unwrap();
        let cwd = workspace.path().to_str().unwrap().to_owned();
        let directory = cwd.clone();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let config = json!({"serverUrl":format!("http://{}", listener.local_addr().unwrap()),
            "serverPassword":"test-password"});
        let server = std::thread::spawn(move || {
            let mut events = None::<TcpStream>;
            let mut user_message = Value::Null;
            for _ in 0..5 {
                let (mut stream, _) = listener.accept().unwrap();
                let (method, uri, body) = read_request(&mut stream);
                let url = Url::parse(&format!("http://localhost{uri}")).unwrap();
                if url.path() != "/api/event" {
                    assert_eq!(url.query_pairs().next().unwrap().1, directory);
                }
                match (method.as_str(), url.path()) {
                    ("GET", "/api/event") => {
                        respond(&mut stream, "404 Not Found", "application/json", "{}")
                    }
                    ("GET", "/event") => {
                        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n: heartbeat\r\n\r\n").unwrap();
                        events = Some(stream);
                    }
                    ("POST", "/session") => {
                        let value: Value = serde_json::from_slice(&body).unwrap();
                        assert_eq!(value["permission"][0]["action"], "ask");
                        let session = json!({"id":"ses_fixture","directory":directory,"permission":value["permission"]});
                        respond(
                            &mut stream,
                            "200 OK",
                            "application/json",
                            &session.to_string(),
                        );
                    }
                    ("POST", "/session/ses_fixture/prompt_async") => {
                        let value: Value = serde_json::from_slice(&body).unwrap();
                        assert_eq!(value["parts"][0]["text"], "fixture question");
                        assert_eq!(value["parts"][1]["type"], "file");
                        assert_eq!(value["parts"][1]["mime"], "image/png");
                        assert_eq!(value["parts"][1]["filename"], "fixture.png");
                        assert!(
                            value["parts"][1]["url"]
                                .as_str()
                                .unwrap()
                                .starts_with("file:")
                        );
                        user_message = value["messageID"].clone();
                        respond(&mut stream, "204 No Content", "application/json", "");
                        for event in [
                            json!({"type":"session.idle","properties":{"sessionID":"ses_fixture"}}),
                            json!({"type":"message.updated","properties":{"info":{"sessionID":"ses_fixture","role":"user","id":user_message}}}),
                            json!({"type":"message.updated","properties":{"info":{"sessionID":"ses_fixture","role":"assistant","id":"msg_answer","parentID":user_message}}}),
                            json!({"type":"message.part.delta","properties":{"sessionID":"ses_fixture","messageID":"msg_answer","partID":"prt_answer","field":"text","delta":"fixture"}}),
                            json!({"type":"session.idle","properties":{"sessionID":"ses_fixture"}}),
                        ] {
                            write!(events.as_mut().unwrap(), "data: {event}\r\n\r\n").unwrap();
                        }
                    }
                    ("GET", "/session/ses_fixture/message") => {
                        let history = json!([
                            {"info":{"sessionID":"ses_fixture","role":"assistant","parentID":"old"},
                                "parts":[{"type":"text","text":"stale"}]},
                            {"info":{"sessionID":"ses_fixture","role":"assistant","parentID":user_message},
                                "parts":[{"type":"text","id":"prt_answer","text":"fixture answer"}]},
                        ]);
                        respond(
                            &mut stream,
                            "200 OK",
                            "application/json",
                            &history.to_string(),
                        );
                    }
                    _ => panic!("Unexpected fake OpenCode V1 request {method} {uri}"),
                }
            }
        });
        let mut turn = remote_turn(cwd, config);
        let image = workspace.path().join("fixture.png");
        std::fs::write(&image, b"\x89PNG\r\n\x1a\n\0\0\0\0").unwrap();
        turn.images.push(image);
        let mut text = Vec::new();
        let result = super::super::run_exec(
            &turn,
            || true,
            |event| {
                if let Event::AssistantOutput { text: output, .. } = event {
                    text.push(output.to_owned());
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(result.text, "fixture answer");
        assert_eq!(text, ["fixture", "fixture answer"]);
        assert!(result.session_id.ends_with(":v1:ses_fixture"));
        server.join().unwrap();
    }
}
