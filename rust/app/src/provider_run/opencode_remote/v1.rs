//! OpenCode 1.x uses directory-scoped requests and message IDs to correlate turns.
use super::*;
use std::collections::{HashMap, HashSet};

pub(super) fn run(
    turn: &Turn,
    remote: &Remote,
    key: &str,
    previous: Option<&str>,
    rules: Vec<Value>,
    model: Option<Value>,
    active: &impl Fn() -> bool,
    emit: &mut impl FnMut(&Event) -> Result<(), String>,
) -> Result<Completed, String> {
    let directory = turn.cwd.to_str().ok_or("Invalid OpenCode workspace path")?;
    let mut parts = Vec::new();
    if !turn.prompt.trim().is_empty() {
        parts.push(json!({"type":"text","text":turn.prompt}));
    }
    for path in &turn.images {
        let Ok(file) = std::fs::File::open(path) else {
            continue;
        };
        if !file
            .metadata()
            .is_ok_and(|meta| meta.is_file() && meta.len() <= 20 * 1024 * 1024)
        {
            continue;
        }
        let mut header = Vec::with_capacity(12);
        if file.take(12).read_to_end(&mut header).is_err() {
            continue;
        }
        if let (Some(mime), Ok(url), Some(name)) = (
            super::super::claude_input::detected_mime(&header),
            Url::from_file_path(path),
            path.file_name().and_then(|name| name.to_str()),
        ) {
            parts.push(json!({"type":"file","mime":mime,"filename":name,"url":url.as_str()}));
        }
    }
    if parts.is_empty() {
        return Err("OpenCode turns require text or a valid attachment".into());
    }
    let events = remote
        .events("/event", Some(directory))?
        .ok_or("OpenCode server did not return a supported event stream")?;
    let agent = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(TIMEOUT)
        .build();
    let request =
        |method, route: &str, body| remote.json_at(&agent, method, route, body, Some(directory));
    let rules: Vec<_> = rules
        .iter()
        .map(|rule| {
            let action = if rule["action"] == "shell" {
                json!("bash")
            } else {
                rule["action"].clone()
            };
            json!({"permission":action,"pattern":rule["resource"],"action":rule["effect"]})
        })
        .collect();
    if !active() {
        return Err(super::super::CANCELED.into());
    }
    let session = if let Some(previous) = previous {
        let id = previous
            .strip_prefix("v1:")
            .ok_or("Invalid OpenCode 1 session ID")?;
        if segment(&json!(id)).is_none() {
            return Err("Invalid OpenCode 1 session ID".into());
        }
        let route = format!("/session/{id}");
        let current = request("GET", &route, None)?;
        if current["id"] != id || current["directory"] != directory {
            return Err("The external OpenCode session belongs to a different workspace".into());
        }
        let status = request("GET", "/session/status", None)?;
        if !status.is_object()
            || status
                .get(id)
                .is_some_and(|status| status["type"] != "idle")
        {
            return Err("The external OpenCode session is already running".into());
        }
        let applied = request("PATCH", &route, Some(json!({"permission":rules})))?;
        if applied["permission"] != json!(rules) {
            return Err("OpenCode did not apply the requested permission rules".into());
        }
        id.to_owned()
    } else {
        let created = request("POST", "/session", Some(json!({"permission":rules})))?;
        let id = segment(&created["id"]).ok_or("OpenCode returned no session ID")?;
        if created["directory"] != directory || created["permission"] != json!(rules) {
            return Err(
                "OpenCode did not create the requested workspace session with its permission rules"
                    .into(),
            );
        }
        id.to_owned()
    };
    let stored = format!("{key}v1:{session}");
    let route = format!("/session/{session}");
    emit(&Event::Started(stored.clone()))?;
    if !active() {
        return Err(super::super::CANCELED.into());
    }
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| "Invalid system clock")?
        .as_millis();
    let message = format!(
        "msg_{:012x}{}",
        (millis << 12 | 1) & 0xffff_ffff_ffff,
        uuid::Uuid::new_v4().simple()
    );
    let mut body = json!({"messageID":message,"parts":parts});
    if let Some(model) = model {
        body["model"] = json!({"providerID":model["providerID"],"modelID":model["id"]});
        if model["variant"].is_string() {
            body["variant"] = model["variant"].clone();
        }
    }
    let result = request("POST", &format!("{route}/prompt_async"), Some(body)).and_then(|_| {
        let deadline = Instant::now() + Duration::from_secs(24 * 60 * 60);
        let mut admitted = false;
        let mut assistants = HashSet::new();
        let mut streaming_parts = HashMap::<String, String>::new();
        while active() && Instant::now() < deadline {
            let event = match events.recv_timeout(Duration::from_millis(200)) {
                Ok(event) => event,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    return Err("OpenCode event stream closed before the turn ended".into());
                }
            };
            let props = &event["properties"];
            match event["type"].as_str() {
                Some("message.updated") if props["info"]["sessionID"] == session => {
                    let info = &props["info"];
                    if info["role"] == "user" && info["id"] == message {
                        admitted = true;
                    } else if info["role"] == "assistant"
                        && info["parentID"] == message
                        && let Some(id) = segment(&info["id"])
                    {
                        admitted = true;
                        assistants.insert(id.to_owned());
                        if !info["error"].is_null() {
                            return Err("External OpenCode turn failed".into());
                        }
                    }
                }
                Some("message.part.delta")
                    if props["sessionID"] == session
                        && props["field"] == "text"
                        && props["messageID"]
                            .as_str()
                            .is_some_and(|id| assistants.contains(id)) =>
                {
                    if let (Some(id), Some(delta)) =
                        (segment(&props["partID"]), props["delta"].as_str())
                    {
                        let text = streaming_parts.entry(id.to_owned()).or_default();
                        text.push_str(delta);
                        emit(&Event::AssistantOutput {
                            id: id.to_owned(),
                            text: text.clone(),
                            streaming: true,
                        })?;
                    }
                }
                Some("permission.asked") if admitted && props["sessionID"] == session => {
                    let id = segment(&props["id"]).ok_or("Invalid OpenCode permission request")?;
                    let action = props["permission"].as_str().unwrap_or("tool");
                    let detail = props["patterns"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .take(8)
                        .collect::<Vec<_>>()
                        .join("\n");
                    let choice = super::super::approve(
                        turn,
                        &format!("Allow OpenCode {action}?\n{detail}"),
                        PERMISSION_OPTIONS,
                        active,
                    )?;
                    if choice.as_deref() == Some("cancel") {
                        return Err(super::super::CANCELED.into());
                    }
                    request(
                        "POST",
                        &format!("/permission/{id}/reply"),
                        Some(json!({"reply":choice.unwrap_or_else(|| "reject".into())})),
                    )?;
                }
                Some("question.asked") if admitted && props["sessionID"] == session => {
                    let id = segment(&props["id"]).ok_or("Invalid OpenCode question request")?;
                    let asked = props["questions"].as_array().map_or(&[][..], Vec::as_slice);
                    let questions: Vec<Value> = asked
                        .iter()
                        .enumerate()
                        .map(|(index, question)| question_form(index, question))
                        .collect();
                    let answers = crate::provider_jobs::interactive::ask_question(
                        turn.delivery_scope.as_ref(),
                        id,
                        &questions,
                        active,
                    )
                    .map_err(|_| "Could not process OpenCode question")?;
                    if !active() {
                        return Err(super::super::CANCELED.into());
                    }
                    match answers {
                        Some(answers) => {
                            let replies: Vec<Value> = questions
                                .iter()
                                .map(|question| {
                                    let values =
                                        answers.get(question["id"].as_str().unwrap_or_default());
                                    // OpenCode takes only text answers; uploaded files have no slot.
                                    json!(
                                        values
                                            .and_then(Value::as_array)
                                            .into_iter()
                                            .flatten()
                                            .filter(|value| value.is_string())
                                            .collect::<Vec<_>>()
                                    )
                                })
                                .collect();
                            request(
                                "POST",
                                &format!("/question/{id}/reply"),
                                Some(json!({"answers":replies})),
                            )?;
                        }
                        None => {
                            request("POST", &format!("/question/{id}/reject"), None)?;
                        }
                    }
                }
                Some("session.error") if admitted && props["sessionID"] == session => {
                    return Err("External OpenCode turn failed".into());
                }
                Some("session.idle" | "session.status")
                    if admitted
                        && props["sessionID"] == session
                        && (event["type"] == "session.idle"
                            || props["status"]["type"] == "idle") =>
                {
                    // Native V1 may omit deltas on resumed turns. Read the authoritative parts.
                    let history = request("GET", &format!("{route}/message"), None)?;
                    let history = history
                        .as_array()
                        .ok_or("Invalid OpenCode message history")?;
                    let mut text = Vec::new();
                    for entry in history {
                        let info = &entry["info"];
                        if info["sessionID"] != session
                            || info["role"] != "assistant"
                            || info["parentID"] != message
                        {
                            continue;
                        }
                        if !info["error"].is_null() {
                            return Err("External OpenCode turn failed".into());
                        }
                        for part in entry["parts"].as_array().into_iter().flatten() {
                            if part["type"] == "text"
                                && let Some(content) = part["text"].as_str()
                            {
                                let id = segment(&part["id"])
                                    .ok_or("OpenCode returned an invalid text part")?;
                                emit(&Event::AssistantOutput {
                                    id: id.to_owned(),
                                    text: content.to_owned(),
                                    streaming: false,
                                })?;
                                text.push(content);
                            }
                        }
                    }
                    return Ok(text.join("\n"));
                }
                _ => {}
            }
        }
        Err(if active() {
            "OpenCode turn timed out"
        } else {
            super::super::CANCELED
        }
        .into())
    });
    if result.is_err() {
        let abort = ureq::AgentBuilder::new()
            .redirects(0)
            .timeout(Duration::from_secs(3))
            .build();
        let _ = remote.json_at(
            &abort,
            "POST",
            &format!("{route}/abort"),
            None,
            Some(directory),
        );
    }
    result.map(|text| Completed {
        session_id: stored,
        text,
        cursor: None,
        completed_at: None,
        context_tokens: None,
        prompt_cache_expires_at: None,
    })
}

/// Node's `requestQuestions`: the form a user answers for one OpenCode question.
fn question_form(index: usize, question: &Value) -> Value {
    let text = |value: &Value| value.as_str().unwrap_or_default().trim().to_owned();
    let header = text(&question["header"]);
    let (mut slug, mut replacing) = (String::new(), false);
    for c in header.to_lowercase().chars() {
        let kept = c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-';
        if kept {
            slug.push(c);
        } else if !replacing {
            slug.push('-');
        }
        replacing = !kept;
    }
    let fallback = format!("Question {}", index + 1);
    let prompt = Some(text(&question["question"]))
        .filter(|prompt| !prompt.is_empty())
        .or_else(|| Some(header.clone()).filter(|header| !header.is_empty()))
        .unwrap_or_else(|| fallback.clone());
    let options: Vec<Value> = question["options"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|option| {
            let label = Some(text(&option["label"])).filter(|label| !label.is_empty());
            let description = Some(text(&option["description"])).filter(|text| !text.is_empty());
            json!({
                "label": label.clone().unwrap_or_else(|| "Option".into()),
                "description": description.or(label).unwrap_or_else(|| "Option".into()),
            })
        })
        .collect();
    let mut form = json!({
        "id": if header.is_empty() { format!("question-{index}") } else { format!("question-{index}-{slug}") },
        "header": if header.is_empty() { fallback } else { header },
        "question": prompt,
        "options": options,
    });
    for (source, field) in [("multiple", "multiSelect"), ("custom", "allowCustomAnswer")] {
        if let Some(flag) = question[source].as_bool() {
            form[field] = flag.into();
        }
    }
    form
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn questions_get_node_form_ids_and_fallbacks() {
        let form = question_form(
            0,
            &json!({"header":"  Pick a DB!! ","question":"Which?",
            "multiple":true,"options":[{"label":"Postgres","description":""}]}),
        );
        assert_eq!(form["id"], "question-0-pick-a-db-");
        assert_eq!(form["header"], "Pick a DB!!");
        assert_eq!(form["multiSelect"], true);
        assert!(form.get("allowCustomAnswer").is_none());
        assert_eq!(
            form["options"][0],
            json!({"label":"Postgres","description":"Postgres"})
        );
        let blank = question_form(2, &json!({"header":"","question":"","options":[]}));
        assert_eq!(
            blank,
            json!({"id":"question-2","header":"Question 3","question":"Question 3","options":[]})
        );
    }
}
