use super::*;

#[cfg(test)]
mod tests {
    use super::*;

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
    with_app_server(executable, cwd, active, |request| {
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
    with_app_server(&turn.executable, &turn.cwd, active, |request| {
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

fn with_app_server<T>(
    executable: &Path,
    cwd: &Path,
    mut active: impl FnMut() -> bool,
    operation: impl FnOnce(
        &mut dyn FnMut(Value, Option<u64>) -> Result<Value, String>,
    ) -> Result<T, String>,
) -> Result<T, String> {
    if !active() {
        return Err("Codex app-server request was cancelled".into());
    }
    let mut command = Command::new(binary(executable)?);
    command
        .current_dir(cwd)
        .arg("app-server")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut process = Tree::new(&mut command).map_err(|error| error.to_string())?;
    let mut input = process
        .child
        .stdin
        .take()
        .ok_or("Codex app server stdin unavailable")?;
    let output = process
        .child
        .stdout
        .take()
        .ok_or("Codex app server stdout unavailable")?;
    let (sender, receiver) = mpsc::sync_channel(16);
    thread::spawn(move || {
        let mut reader = BufReader::new(output);
        loop {
            let mut line = Vec::new();
            match (&mut reader)
                .take((MAX_LINE + 1) as u64)
                .read_until(b'\n', &mut line)
            {
                Ok(size) if size > 0 && size <= MAX_LINE => {
                    if sender.send(line).is_err() {
                        break;
                    }
                }
                _ => break,
            }
        }
    });
    let deadline = Instant::now() + Duration::from_secs(25);
    let mut request = |message: Value, id: Option<u64>| -> Result<Value, String> {
        serde_json::to_writer(&mut input, &message).map_err(|error| error.to_string())?;
        writeln!(input)
            .and_then(|_| input.flush())
            .map_err(|error| error.to_string())?;
        let Some(id) = id else { return Ok(Value::Null) };
        loop {
            if Instant::now() >= deadline || !active() {
                return Err("Codex app-server request timed out or was cancelled".into());
            }
            let line = match receiver.recv_timeout(Duration::from_millis(100)) {
                Ok(line) => line,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return Err("Codex app server exited".into()),
            };
            let Ok(frame) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            if frame["id"] != id {
                continue;
            }
            if let Some(error) = frame["error"]["message"].as_str() {
                return Err(error.to_owned());
            }
            return Ok(frame["result"].clone());
        }
    };
    request(
        serde_json::json!({"id":0,"method":"initialize","params":{"clientInfo":{"name":"t3","version":"0.1.13"},"capabilities":{"experimentalApi":true}}}),
        Some(0),
    )?;
    request(serde_json::json!({"method":"initialized"}), None)?;
    operation(&mut request)
}
