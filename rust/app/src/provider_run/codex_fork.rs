use super::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_credit_claim_uses_the_app_server_idempotency_parameter() {
        assert_eq!(
            codex_consume_request("a989f893-4755-4147-8f92-89b7569f5880"),
            json!({"id":4,"method":"account/rateLimitResetCredit/consume","params":{
                "idempotencyKey":"a989f893-4755-4147-8f92-89b7569f5880"
            }})
        );
    }

    #[test]
    fn codex_revert_uses_the_exclusive_boundary_and_is_safe_to_retry() {
        let mut pages = [
            serde_json::json!({"data":[{"id":"latest"}],"nextCursor":"older"}),
            serde_json::json!({"data":[{"id":"first-removed"},{"id":"kept"}],"nextCursor":null}),
        ]
        .into_iter();
        assert_eq!(
            revert_boundary("kept", |_| Ok(pages.next().unwrap()))
                .unwrap()
                .as_deref(),
            Some("first-removed")
        );
        let head = serde_json::json!({"data":[{"id":"kept"}],"nextCursor":null});
        assert_eq!(revert_boundary("kept", |_| Ok(head.clone())).unwrap(), None);
        assert!(revert_boundary("missing", |_| Ok(head.clone())).is_err());
        let repeated = serde_json::json!({"data":[{"id":"other"}],"nextCursor":"again"});
        assert!(revert_boundary("missing", |_| Ok(repeated.clone())).is_err());
    }

    #[test]
    fn codex_cursor_requires_the_completed_exec_turn() {
        const ID: &str = "019dd6ba-268b-7f82-8f4c-9fde0edcfd55";
        let turn = serde_json::json!({
            "id": ID, "status": "completed", "startedAt": 100, "completedAt": 104,
            "items": [
                {"type":"userMessage", "content":[{"type":"text", "text":"first marker"}]},
                {"type":"agentMessage", "text":"first marker acknowledged"}
            ]
        });
        assert_eq!(
            codex_exec_cursor(&turn, "first marker", "first marker acknowledged", 100, 105)
                .as_deref(),
            Some(ID)
        );
        assert_eq!(
            codex_exec_cursor(
                &turn,
                "second marker",
                "first marker acknowledged",
                100,
                105
            ),
            None
        );
        assert_eq!(
            codex_exec_cursor(&turn, "first marker", "first marker acknowledged", 101, 105),
            None
        );
        assert_eq!(
            codex_exec_cursor(&turn, "first marker", "first marker acknowledged", 100, 103),
            None
        );
    }
}

pub(crate) fn fork_codex(
    executable: &Path,
    cwd: &Path,
    environment: &[(String, String)],
    launch_args: &[String],
    source: &str,
    cursor: Option<&str>,
    active: impl FnMut() -> bool,
) -> Result<String, String> {
    if uuid::Uuid::parse_str(source).is_err()
        || cursor.is_some_and(|cursor| uuid::Uuid::parse_str(cursor).is_err())
    {
        return Err("Invalid Codex fork source or turn".into());
    }
    let mut params = serde_json::json!({"threadId":source,"excludeTurns":true});
    if let Some(cursor) = cursor {
        params["lastTurnId"] = cursor.into();
    }
    with_app_server(executable, cwd, environment, launch_args, active, |request| {
        let result = request(
            serde_json::json!({"id":1,"method":"thread/fork","params":params}),
            Some(1),
        )?;
        let fork = result["thread"]["id"]
            .as_str()
            .filter(|value| *value != source && uuid::Uuid::parse_str(value).is_ok())
            .ok_or("Codex did not return a fresh fork session")?;
        if let Some(cursor) = cursor {
            // Unknown fork parameters can be ignored by older app servers.
            let history = request(turns_request(fork, 1, "notLoaded"), Some(2))?;
            if history["data"][0]["id"] != cursor {
                return Err("Codex fork did not end at the selected native turn".into());
            }
        }
        Ok(fork.to_owned())
    })
}

pub(crate) fn rewind_codex(
    executable: &Path,
    cwd: &Path,
    environment: &[(String, String)],
    launch_args: &[String],
    session: &str,
    kept: &str,
) -> Result<(), String> {
    use serde_json::json;
    if [session, kept]
        .iter()
        .any(|id| uuid::Uuid::parse_str(id).is_err())
    {
        return Err("Invalid Codex rollback session or turn".into());
    }
    with_app_server(
        executable,
        cwd,
        environment,
        launch_args,
        || true,
        |request| {
            let thread = request(
                json!({"id":1,"method":"thread/read","params":{"threadId":session,"includeTurns":false}}),
                Some(1),
            )?;
            if thread["thread"]["historyMode"] != "paginated" {
                return Err("Codex conversation rollback requires paginated history".into());
            }
            let Some(before) = revert_boundary(kept, |cursor| {
                let mut page = turns_request(session, 100, "notLoaded");
                page["params"]["cursor"] = json!(cursor);
                request(page, Some(2))
            })?
            else {
                return Ok(());
            };
            if thread["thread"]["status"]["type"] == "notLoaded" {
                request(
                    json!({"id":3,"method":"thread/resume","params":{"threadId":session,"excludeTurns":true}}),
                    Some(3),
                )?;
            }
            let result = request(
                json!({"id":4,"method":"thread/revert","params":{"threadId":session,"beforeTurnId":before}}),
                Some(4),
            )?;
            let head = request(turns_request(session, 1, "notLoaded"), Some(2))?;
            if result["thread"]["id"] != session || head["data"][0]["id"] != kept {
                return Err("Codex did not confirm the requested rollback boundary".into());
            }
            Ok(())
        },
    )
}

fn revert_boundary(
    kept: &str,
    mut list: impl FnMut(Option<&str>) -> Result<Value, String>,
) -> Result<Option<String>, String> {
    let mut previous = None;
    let mut cursor: Option<String> = None;
    let mut visited = std::collections::HashSet::new();
    loop {
        let page = list(cursor.as_deref())?;
        for turn in page["data"]
            .as_array()
            .ok_or("Invalid Codex turn history")?
        {
            let id = turn["id"].as_str().ok_or("Missing Codex turn ID")?;
            if id == kept {
                return Ok(previous);
            }
            previous = Some(id.to_owned());
        }
        let next = page["nextCursor"]
            .as_str()
            .ok_or("Checkpoint turn is no longer in Codex history")?;
        if !visited.insert(next.to_owned()) {
            return Err("Codex turn history repeated a cursor".into());
        }
        cursor = Some(next.to_owned());
    }
}

fn turns_request(session: &str, limit: u32, view: &str) -> Value {
    serde_json::json!({"id":2,"method":"thread/turns/list","params":{
        "threadId":session,"limit":limit,"sortDirection":"desc","itemsView":view
    }})
}

pub(super) fn exec_cursor(
    turn: &Turn,
    source: &str,
    reply: &str,
    started: u64,
    finished: u64,
    active: impl FnMut() -> bool,
) -> Option<String> {
    // exec --json omits the turn ID. Correlate its successful turn with persisted history.
    with_app_server(&turn.executable, &turn.cwd, &turn.environment, &turn.launch_args, active, |request| {
        let history = request(turns_request(source, 2, "full"), Some(2))?;
        let turns = &history["data"];
        if turns[1]["completedAt"]
            .as_u64()
            .is_some_and(|at| at >= started)
        {
            return Ok(None);
        }
        Ok(codex_exec_cursor(
            &turns[0],
            &turn.prompt,
            reply,
            started,
            finished,
        ))
    })
    .ok()
    .flatten()
}

fn codex_exec_cursor(
    turn: &Value,
    prompt: &str,
    reply: &str,
    started: u64,
    finished: u64,
) -> Option<String> {
    if turn["status"] != "completed"
        || turn["startedAt"].as_u64()? < started
        || turn["completedAt"].as_u64()? > finished
    {
        return None;
    }
    let items = turn["items"].as_array()?;
    let input = items.iter().find(|item| item["type"] == "userMessage")?;
    let input = input["content"]
        .as_array()?
        .iter()
        .filter(|item| item["type"] == "text")
        .filter_map(|item| item["text"].as_str())
        .collect::<String>();
    let output = items
        .iter()
        .rev()
        .find(|item| item["type"] == "agentMessage")?;
    if input.trim() != prompt.trim() || output["text"].as_str()? != reply {
        return None;
    }
    turn["id"]
        .as_str()
        .filter(|id| uuid::Uuid::parse_str(id).is_ok())
        .map(str::to_owned)
}

pub(crate) fn codex_limits(
    executable: &Path,
    home: &Path,
) -> Result<Option<(Value, Value)>, String> {
    with_codex_account(
        executable,
        home,
        Duration::from_secs(8),
        || true,
        |account, request| {
            let limits = request(
                json!({"id":3,"method":"account/rateLimits/read","params":null}),
                Some(3),
            )?;
            Ok((account, limits))
        },
    )
}

pub(crate) fn codex_consume_credit(
    executable: &Path,
    home: &Path,
    key: &str,
    expected_email: Option<&str>,
    expected_workspace: Option<&str>,
    active: impl FnMut() -> bool,
) -> Result<Option<Value>, String> {
    with_codex_account(
        executable,
        home,
        Duration::from_secs(20),
        active,
        |account, request| {
            if expected_email.is_some_and(|expected| {
                account["email"]
                    .as_str()
                    .is_none_or(|email| !expected.eq_ignore_ascii_case(email.trim()))
            }) {
                return Err("Codex changed accounts before the reset.".into());
            }
            if let Some(workspace) = expected_workspace {
                let limits = request(
                    json!({"id":3,"method":"account/rateLimits/read","params":null}),
                    Some(3),
                )?;
                if limits["accountId"].as_str().map(str::trim) != Some(workspace) {
                    return Err("Codex changed accounts before the reset.".into());
                }
            }
            request(codex_consume_request(key), Some(4))
        },
    )
}

fn codex_consume_request(key: &str) -> Value {
    json!({"id":4,"method":"account/rateLimitResetCredit/consume","params":{"idempotencyKey":key}})
}

fn with_codex_account<T>(
    executable: &Path,
    home: &Path,
    timeout: Duration,
    active: impl FnMut() -> bool,
    operation: impl FnOnce(
        Value,
        &mut dyn FnMut(Value, Option<u64>) -> Result<Value, String>,
    ) -> Result<T, String>,
) -> Result<Option<T>, String> {
    let mut command = Command::new(binary(executable)?);
    command.env("CODEX_HOME", home).arg("app-server");
    run_app_server(command, timeout, active, |request| {
        let account = request(
            json!({"id":1,"method":"account/read","params":{"refreshToken":false}}),
            Some(1),
        )?;
        if account["requiresOpenaiAuth"] != true || account["account"]["type"] != "chatgpt" {
            return Ok(None);
        }
        let config = request(
            json!({"id":2,"method":"config/read","params":{"includeLayers":false}}),
            Some(2),
        )?;
        let config = config
            .get("config")
            .filter(|config| config.is_object())
            .ok_or("Missing Codex routing config")?;
        let provider = config["model_provider"].as_str().unwrap_or("openai");
        let endpoint = if provider == "openai" {
            config["openai_base_url"].as_str().filter(|s| !s.is_empty())
        } else {
            let route = config["model_providers"]
                .get(provider)
                .ok_or("Missing Codex route")?;
            route["base_url"].as_str()
        };
        if endpoint.is_some_and(|endpoint| {
            !url::Url::parse(endpoint).ok().is_some_and(|url| {
                url.scheme() == "https"
                    && matches!(url.host_str(), Some("api.openai.com" | "chatgpt.com"))
            })
        }) {
            return Ok(None);
        }
        operation(account["account"].clone(), request).map(Some)
    })
}

fn with_app_server<T>(
    executable: &Path,
    cwd: &Path,
    environment: &[(String, String)],
    launch_args: &[String],
    active: impl FnMut() -> bool,
    operation: impl FnOnce(
        &mut dyn FnMut(Value, Option<u64>) -> Result<Value, String>,
    ) -> Result<T, String>,
) -> Result<T, String> {
    let executable = super::binary_on_instance_path(super::Provider::Codex, executable.into(), environment)?;
    let mut command = Command::new(binary(&executable)?);
    command.current_dir(cwd).arg("app-server").args(launch_args);
    crate::codex_managed::apply_environment(&mut command, environment, launch_args);
    run_app_server(command, Duration::from_secs(25), active, operation)
}

/// What a request that outlived its deadline, or its caller, fails with.
pub(crate) const APP_SERVER_TIMED_OUT: &str = "Codex app-server request timed out or was cancelled";

pub(super) struct AppServer {
    process: Tree,
    // Dropped after the process: a pooled server is still running in its folder.
    _live: Option<crate::workspace_lease::Live>,
    input: std::process::ChildStdin,
    receiver: mpsc::Receiver<Result<Vec<u8>, String>>,
    next_id: u64,
}

impl AppServer {
    #[cfg(test)]
    pub(super) fn receive_fixture_frame(&self) -> Value {
        let line = self
            .receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("fixture must send a frame")
            .expect("read fixture frame");
        serde_json::from_slice(&line).expect("decode fixture frame")
    }

    #[cfg(test)]
    pub(super) fn finish_lookup_fixture(&mut self) {
        let id = self.next_id();
        self.request(
            json!({"id":id,"method":"fixture/finish"}),
            id,
            Instant::now() + Duration::from_secs(10),
            &mut || true,
        ).unwrap();
        assert!(self.process.child_mut().wait().unwrap().success());
        assert_eq!(self.receive().unwrap_err(), "Codex app server exited");
    }

    pub(super) fn spawn(mut command: Command) -> Result<Self, String> {
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        let live = command.get_current_dir().map(crate::workspace_lease::record);
        let mut process = Tree::new(&mut command).map_err(|error| error.to_string())?;
        let input = process.child.stdin.take().ok_or("Codex app server stdin unavailable")?;
        let output = process.child.stdout.take().ok_or("Codex app server stdout unavailable")?;
        let (sender, receiver) = mpsc::sync_channel(0);
        thread::spawn(move || {
            let mut reader = BufReader::new(output);
            loop {
                match read_codex_line(&mut reader, CODEX_MESSAGE_LIMIT) {
                    Ok(Some(line)) => {
                        if sender.send(Ok(line)).is_err() { break; }
                    }
                    Ok(None) => break,
                    Err(error) => {
                        let _ = sender.send(Err(error));
                        break;
                    }
                }
            }
        });
        Ok(Self { _live: live, process, input, receiver, next_id: 1 })
    }

    pub(super) fn next_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    pub(super) fn running(&mut self) -> bool {
        matches!(self.process.try_wait(), Ok(None))
    }

    pub(super) fn send(&mut self, message: Value) -> Result<(), String> {
        serde_json::to_writer(&mut self.input, &message).map_err(|error| error.to_string())?;
        writeln!(self.input).and_then(|_| self.input.flush()).map_err(|error| error.to_string())
    }

    pub(super) fn try_receive(&self) -> Result<Option<Value>, String> {
        match self.receiver.try_recv() {
            Ok(line) => {
                let line = line?;
                if line.iter().all(u8::is_ascii_whitespace) { return Ok(None); }
                serde_json::from_slice(&line).map(Some).map_err(|_| CODEX_JSON_ERROR.into())
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => Ok(None),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Err("Codex app server exited".into()),
        }
    }

    pub(super) fn receive(&self) -> Result<Option<Value>, String> {
        match self.receiver.recv_timeout(Duration::from_millis(100)) {
            Ok(line) => {
                let line = line?;
                if line.iter().all(u8::is_ascii_whitespace) { return Ok(None); }
                serde_json::from_slice(&line).map(Some).map_err(|_| CODEX_JSON_ERROR.into())
            }
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err("Codex app server exited".into()),
        }
    }

    pub(super) fn request(
        &mut self,
        message: Value,
        id: u64,
        deadline: Instant,
        active: &mut impl FnMut() -> bool,
    ) -> Result<Value, String> {
        if Instant::now() >= deadline || !active() {
            return Err(APP_SERVER_TIMED_OUT.into());
        }
        self.send(message)?;
        while Instant::now() < deadline && active() {
            if let Some(frame) = self.receive()? && frame["id"] == id && frame["method"].is_null() {
                return Self::result(frame);
            }
        }
        Err("Codex app-server request timed out or was cancelled".into())
    }

    pub(super) fn result(mut frame: Value) -> Result<Value, String> {
        if !frame["error"].is_null() {
            return Err(frame["error"]["message"].as_str().unwrap_or("Codex app-server request failed").into());
        }
        frame.get_mut("result").map(Value::take).ok_or("Missing Codex app-server result".into())
    }

    pub(super) fn initialize(
        &mut self, params: Value, deadline: Instant, active: &mut impl FnMut() -> bool,
    ) -> Result<Value, String> {
        let result = self.request(json!({"id":0,"method":"initialize","params":params}), 0, deadline, active)?;
        self.send(json!({"method":"initialized"}))?;
        Ok(result)
    }
}

pub(super) fn turn_client() -> Value {
    json!({"clientInfo":{"name":"t3","version":"0.1.13"},"capabilities":{"experimentalApi":true}})
}

fn run_app_server<T>(
    command: Command,
    timeout: Duration,
    active: impl FnMut() -> bool,
    operation: impl FnOnce(
        &mut dyn FnMut(Value, Option<u64>) -> Result<Value, String>,
    ) -> Result<T, String>,
) -> Result<T, String> {
    run_initialized(command, timeout, turn_client(), active, |_, request| operation(request))
}

/// Runs a prepared app-server command with the caller's `initialize` params.
pub(crate) fn run_initialized<T>(
    command: Command,
    timeout: Duration,
    initialize: Value,
    mut active: impl FnMut() -> bool,
    operation: impl FnOnce(
        &Value,
        &mut dyn FnMut(Value, Option<u64>) -> Result<Value, String>,
    ) -> Result<T, String>,
) -> Result<T, String> {
    if !active() {
        return Err("Codex app-server request was cancelled".into());
    }
    let mut server = AppServer::spawn(command)?;
    let deadline = Instant::now() + timeout;
    let initialized = server.initialize(initialize, deadline, &mut active)?;
    operation(&initialized, &mut |message, id| match id {
        Some(id) => server.request(message, id, deadline, &mut active),
        None => server.send(message).map(|_| Value::Null),
    })
}
