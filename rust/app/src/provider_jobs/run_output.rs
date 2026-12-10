use super::*;

fn validator(schema: &Value) -> Result<jsonschema::Validator> {
    if !schema.is_object() {
        return Err("The output schema must be a JSON object.".into());
    }
    if schema.to_string().encode_utf16().count() > 32_000 {
        return Err("The output schema is larger than 32000 characters.".into());
    }
    jsonschema::draft202012::options()
        .build(schema)
        .map_err(|_| "The output schema is not a usable JSON Schema.".into())
}

pub(super) fn validate_request(schema: &Value, text: &str, no_attachments: bool) -> Result<()> {
    let command = text.trim();
    if no_attachments
        && (command.eq_ignore_ascii_case("/compact")
            || command.eq_ignore_ascii_case("/logout")
            || command == "/goal"
            || command
                .strip_prefix("/goal")
                .is_some_and(|rest| rest.starts_with(char::is_whitespace)))
    {
        return Err("A command cannot be asked for a result. Ask for it in a message.".into());
    }
    validator(schema)?;
    Ok(())
}

pub(super) fn append_instructions(prompt: &mut String, schema: &Value) {
    prompt.push_str("\n\nA program reads the result of this turn, not a person.\nWhen the work is done, call the `t3_submit_output` tool once with `json` set to JSON text matching this JSON Schema:\n");
    prompt.push_str(&schema.to_string());
    prompt.push_str("\nIf you could not finish, still submit, with the fields that say so. A rejected submission names what did not fit: correct it and submit again.");
}

pub(crate) fn submit_output(dir: &Path, principal: &McpPrincipal, args: &Value) -> Result<Value> {
    let thread = principal
        .thread_id
        .as_deref()
        .ok_or("This tool requires an active T3 thread.")?;
    let text = args["json"].as_str().ok_or("Expected JSON text.")?;
    let value: Value = serde_json::from_str(text).map_err(|_| "`json` is not valid JSON text.")?;

    let mut db = open(dir)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let active: Option<(String, String)> = tx
        .query_row(
            "SELECT r.run_id,r.payload_json FROM native_agent_mcp_sessions a
         JOIN auth_sessions s USING(session_id)
         JOIN native_provider_jobs j USING(run_id,thread_id)
         JOIN orchestration_v2_projection_runs r USING(run_id,thread_id)
         JOIN orchestration_v2_projection_threads t USING(thread_id)
         WHERE a.session_id=?1 AND a.thread_id=?2 AND s.revoked_at IS NULL
           AND julianday(s.expires_at)>julianday('now') AND j.state='running'
           AND r.status IN ('preparing','starting','running','waiting')
           AND t.archived_at IS NULL AND t.deleted_at IS NULL
           AND NOT EXISTS (SELECT 1 FROM native_provider_restarts x WHERE x.run_id=r.run_id)",
            params![principal.session_id, thread],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let (mut run, raw) = active.ok_or("This tool requires an active T3 thread.")?;
    let mut payload: Value = serde_json::from_str(&raw)?;
    if payload.get("outputSchema").is_none() {
        let owed: Option<(String, String, String)> = tx
            .query_row(
                "SELECT r.run_id,r.status,r.payload_json FROM orchestration_v2_projection_runs r
             WHERE r.thread_id=?1 AND json_type(r.payload_json,'$.outputSchema')='object'
               AND json_type(r.payload_json,'$.startedAt')='text'
               AND r.ordinal>=(
                   SELECT coalesce(max(clear.ordinal),0) FROM orchestration_v2_projection_runs clear
                   JOIN orchestration_v2_projection_messages m
                     ON m.message_id=json_extract(clear.payload_json,'$.userMessageId')
                   WHERE clear.thread_id=?1 AND clear.status!='rolled_back'
                     AND json_type(clear.payload_json,'$.startedAt')='text'
                     AND json_extract(clear.payload_json,'$.freshContext')=1
                     AND json_extract(m.payload_json,'$.scheduledTaskId') IS NULL
               )
             ORDER BY r.ordinal DESC LIMIT 1",
                [thread],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        if let Some((id, _, raw)) = owed.filter(|(_, status, _)| status == "completed") {
            let candidate: Value = serde_json::from_str(&raw)?;
            run = id;
            payload = candidate;
        }
    }
    let schema = payload
        .get("outputSchema")
        .ok_or("This turn was not asked for a result. Reply in your message instead.")?;
    if payload.pointer("/output/value") == Some(&value) {
        return Ok(json!({"runId": run}));
    }
    if payload.get("output").is_some() && payload["status"] == "completed" {
        return Err("This turn was not asked for a result. Reply in your message instead.".into());
    }
    if let Err(error) = validator(schema)?.validate(&value) {
        let detail: String = error.to_string().chars().take(2000).collect();
        return Err(
            format!("The submitted JSON does not match the output schema.\n{detail}").into(),
        );
    }

    let at = now();
    let output = json!({"value": value, "submittedAt": at});
    payload["output"] = output.clone();
    tx.execute(
        "UPDATE orchestration_v2_projection_runs SET payload_json=?2 WHERE run_id=?1",
        params![run, payload.to_string()],
    )?;
    projection::event(
        &tx,
        thread,
        Some(&run),
        "run.output-submitted",
        &json!({"runId": run, "output": output}),
        &at,
    )?;
    tx.commit()?;
    publish_projection(thread);
    worker::notify_settled();
    Ok(json!({"runId": run}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_output_schema_without_retrieving_external_resources() {
        for reference in [
            "file:///nonexistent.json",
            "https://example.invalid/schema",
            "#/$defs/missing",
        ] {
            assert!(validator(&json!({"$ref": reference})).is_err());
        }
        let schema =
            json!({"type":"object","properties":{"count":{"type":"integer"}},"required":["count"]});
        let validator = validator(&schema).unwrap();
        assert!(validator.is_valid(&json!({"count": 2})));
        assert!(!validator.is_valid(&json!({"count": "wrong"})));
        assert!(validate_request(&schema, "/compact", true).is_err());
    }
}
