use super::*;

enum StreamEvent {
    Ready,
    Frame(Value),
}

fn subscribe(server: Server) -> mpsc::Receiver<StreamEvent> {
    let (send, receive) = mpsc::sync_channel(16);
    thread::spawn(move || {
        let Ok(response) = server
            .http_request(
                "GET",
                "/api/event",
                "text/event-stream",
                Duration::from_secs(180),
            )
            .call()
        else {
            return;
        };
        if send.send(StreamEvent::Ready).is_err() {
            return;
        }
        let mut reader = std::io::BufReader::new(response.into_reader());
        let mut data = String::new();
        use std::io::BufRead;
        loop {
            let mut line = String::new();
            match reader.by_ref().take(1_048_577).read_line(&mut line) {
                Ok(1..=1_048_576) => {}
                _ => return,
            }
            let line = line.trim_end_matches(['\r', '\n']);
            if let Some(chunk) = line.strip_prefix("data:") {
                if data.len() + chunk.len() > 1_048_576 {
                    return;
                }
                data.push_str(chunk.strip_prefix(' ').unwrap_or(chunk));
                data.push('\n');
            } else if line.is_empty() && !data.is_empty() {
                if let Ok(event) = serde_json::from_str(&data)
                    && send.send(StreamEvent::Frame(event)).is_err()
                {
                    return;
                }
                data.clear();
            }
        }
    });
    receive
}

fn receive(
    events: &mpsc::Receiver<StreamEvent>,
    stop: &AtomicBool,
    deadline: Instant,
) -> Result<StreamEvent, String> {
    while !stop.load(Ordering::Acquire) && Instant::now() < deadline {
        match events.recv_timeout(Duration::from_millis(100)) {
            Ok(event) => return Ok(event),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err("The OpenCode title event stream closed".into());
            }
        }
    }
    Err("OpenCode title generation was stopped or timed out".into())
}

pub(super) fn generate(
    server: &Server,
    (provider, model): (&str, &str),
    selection: &Value,
    prompt: &str,
    images: &[PathBuf],
    stop: &AtomicBool,
) -> Result<Value, String> {
    let events = subscribe(server.clone());
    let deadline = Instant::now() + Duration::from_secs(180);
    receive(&events, stop, Instant::now() + Duration::from_secs(10))?;
    let timeout = Duration::from_secs(5);
    let mut model = json!({"providerID":provider,"id":model});
    if let Some(variant) = crate::provider_jobs::model_option(selection, "variant")
        .filter(|variant| *variant != "t3:default")
    {
        model["variant"] = variant.into();
    }
    let opened = server.request(
        "POST",
        "/api/session",
        Some(&json!({
            "title":"T3 Code generateThreadTitle",
            "location":{"directory":server.directory},
            "model":model,
            "permissions":[{"action":"*","resource":"*","effect":"ask"}]
        })),
        timeout,
    )?;
    let session = session_id(&opened["data"]["id"])?;
    let path = format!("/api/session/{session}");
    let result = (|| {
        let files: Vec<_> = images
            .iter()
            .filter_map(|image| {
                Some(json!({
                    "uri":Url::from_file_path(image).ok()?.as_str(),
                    "name":image.file_name()?.to_str()?
                }))
            })
            .collect();
        let mut body = json!({"text":prompt});
        if !files.is_empty() {
            body["files"] = files.into();
        }
        if stop.load(Ordering::Acquire) {
            return Err("OpenCode title generation was stopped".into());
        }
        server.request("POST", &format!("{path}/prompt"), Some(&body), timeout)?;
        let mut texts: Vec<(Value, Value, String)> = Vec::new();
        loop {
            let StreamEvent::Frame(event) = receive(&events, stop, deadline)? else {
                continue;
            };
            let data = &event["data"];
            if data["sessionID"] != session {
                continue;
            }
            match event["type"].as_str() {
                Some("session.text.ended") => {
                    let text = data["text"]
                        .as_str()
                        .ok_or("OpenCode returned malformed title text")?;
                    let message = &data["assistantMessageID"];
                    let ordinal = &data["ordinal"];
                    if let Some((_, _, previous)) = texts
                        .iter_mut()
                        .find(|(id, n, _)| id == message && n == ordinal)
                    {
                        *previous = text.to_owned();
                    } else {
                        texts.push((message.clone(), ordinal.clone(), text.to_owned()));
                    }
                }
                Some("permission.asked") => {
                    let request = session_id(&data["id"])?;
                    server.request("POST", &format!("{path}/permission/{request}/reply"),
                        Some(&json!({"decision":"reject","message":"Tools are not available while generating text."})),
                        timeout)?;
                }
                Some("session.execution.succeeded") => {
                    return title_json(
                        &texts
                            .into_iter()
                            .map(|(_, _, text)| text)
                            .collect::<Vec<_>>()
                            .join("\n"),
                    );
                }
                Some("session.execution.failed" | "session.execution.interrupted") => {
                    return Err("OpenCode title generation failed or was interrupted".into());
                }
                _ => {}
            }
        }
    })();
    if result.is_err() {
        let _ = server.request("POST", &format!("{path}/interrupt"), None, timeout);
    }
    let _ = server.request("DELETE", &path, None, timeout);
    result
}
