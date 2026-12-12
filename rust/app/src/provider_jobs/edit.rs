use super::*;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Edit<'a> {
    #[serde(rename = "type")]
    _kind: &'a str,
    command_id: &'a str,
    thread_id: &'a str,
    run_id: &'a str,
    text: &'a str,
    attachments: Option<Vec<Value>>,
    model_selection: Option<Value>,
    context: Option<Value>,
}

impl Edit<'_> {
    fn target(&self, db: &Connection) -> Result<(Value, Value)> {
        let (selection, message): (String, String) = db.query_row(
            "SELECT job.selection,message.payload_json FROM native_provider_jobs job
             JOIN orchestration_v2_projection_runs run USING(run_id)
             JOIN orchestration_v2_projection_threads thread ON thread.thread_id=run.thread_id
             JOIN projection_projects project ON project.project_id=thread.project_id
             JOIN orchestration_v2_projection_messages message ON message.run_id=run.run_id
               AND message.message_id=json_extract(run.payload_json,'$.userMessageId') AND message.role='user'
             WHERE job.run_id=?1 AND job.thread_id=?2 AND run.thread_id=?2
               AND job.state='queued' AND run.status='queued'
               AND thread.archived_at IS NULL AND thread.deleted_at IS NULL
               AND project.archived_at IS NULL AND project.deleted_at IS NULL",
            params![self.run_id, self.thread_id], |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?.ok_or("Run has no editable queued message in this thread")?;
        if queue_steer::in_flight(db, self.run_id)? {
            return Err("The queued message is being sent as steering.".into());
        }
        Ok((
            serde_json::from_str(&selection)?,
            serde_json::from_str(&message)?,
        ))
    }
}

pub(super) fn dispatch(dir: &Path, input: &Value, authorized: impl Fn() -> bool) -> Result<Value> {
    let edit = Edit::deserialize(input)?;
    if [edit.command_id, edit.thread_id, edit.run_id]
        .into_iter()
        .any(|id| !valid_browser_id(id))
    {
        return Err("Invalid command, thread or run identifier".into());
    }
    if edit.text.trim().is_empty() || edit.text.chars().count() > 120000 {
        return Err("Invalid queued message text".into());
    }
    if !authorized() {
        return Err("Missing orchestration permission".into());
    }
    let mut db = open(dir)?;
    let key = serde_json::to_string(&("browser.dispatch", edit.command_id))?;
    let mut staged = None;
    if let Some(attachments) = &edit.attachments {
        if let Some(result) = request_receipt(&db, &key, input)? {
            return Ok(result);
        }
        let prepare = || -> Result<_> {
            let (_, message) = edit.target(&db)?;
            let old = message["attachments"]
                .as_array()
                .map_or(&[][..], Vec::as_slice);
            let claimed = ClaimedAttachments::stage(
                dir,
                edit.thread_id,
                message["id"].as_str(),
                attachments,
                old,
            )?;
            Ok((message["attachments"].clone(), claimed))
        };
        staged = match prepare() {
            Ok(claimed) => Some(claimed),
            Err(error) => {
                if authorized()
                    && let Some(result) = request_receipt(&db, &key, input)?
                {
                    return Ok(result);
                }
                return Err(error);
            }
        };
    }

    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !authorized() {
        return Err("Missing orchestration permission".into());
    }
    if let Some(result) = request_receipt(&tx, &key, input)? {
        return Ok(result);
    }
    let (mut selection, mut message) = edit.target(&tx)?;
    if let Some(requested) = &edit.model_selection {
        update_follow_up_model(&mut selection, requested)?;
    }
    let instance = selection["instanceId"]
        .as_str()
        .ok_or("Invalid saved model selection")?;
    let (selected_provider, _) = driver(&settings(dir)?, instance)?;
    if let Some((original, claimed)) = &mut staged {
        if message["attachments"] != *original {
            return Err("Queued attachments changed while preparing the edit".into());
        }
        claimed.publish()?;
        message["attachments"] = json!(claimed.metadata);
    }
    if let Some(sent) = edit.context.as_ref().filter(|context| !context.is_null()) {
        let stored = staged
            .as_ref()
            .map_or(&[][..], |(_, claimed)| claimed.metadata.as_slice());
        message["context"] = context::bind(
            sent,
            edit.attachments.as_deref().unwrap_or_default(),
            stored,
        )?;
    }
    let prompt = context::provider_text(edit.text, records(message.get("context")));
    let attachments = message["attachments"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    if image_sizes(attachments).next().is_some() {
        if selected_provider == Provider::Claude {
            let (prompt, _) =
                provider_inputs(dir, edit.thread_id, prompt.clone(), attachments, None)?;
            provider_run::check_claude_image_budget(&prompt, image_sizes(attachments))?;
        }
    }
    let at = now();
    tx.execute(
        "UPDATE native_provider_jobs SET prompt=?1,selection=?2 WHERE run_id=?3",
        params![prompt, selection.to_string(), edit.run_id],
    )?;
    if edit.model_selection.is_some() {
        let payload: String = tx.query_row(
            "UPDATE orchestration_v2_projection_runs SET provider_instance_id=?3,provider=?4,
               payload_json=json_set(payload_json,'$.modelSelection',json(?2),'$.providerInstanceId',?3)
             WHERE run_id=?1 RETURNING payload_json",
            params![edit.run_id, selection.to_string(), instance,
                selected_provider.driver()], |row| row.get(0),
        )?;
        projection::event(
            &tx,
            edit.thread_id,
            Some(edit.run_id),
            "run.updated",
            &serde_json::from_str(&payload)?,
            &at,
        )?;
    }
    message["text"] = edit.text.into();
    message["updatedAt"] = at.clone().into();
    let mid = message["id"].as_str().ok_or("Missing queued message id")?;
    tx.execute("UPDATE orchestration_v2_projection_messages SET updated_at=?1,search_text=?2,payload_json=?3 WHERE message_id=?4",
        params![at, edit.text, message.to_string(), mid])?;
    projection::event(
        &tx,
        edit.thread_id,
        Some(edit.run_id),
        "message.updated",
        &message,
        &at,
    )?;
    let item: Option<String> = tx
        .query_row(
            "UPDATE orchestration_v2_projection_turn_items
         SET updated_at=?1,payload_json=json_patch(
               json_set(payload_json,'$.text',?2,'$.updatedAt',?1,'$.attachments',json(?3)),
               -- a null context removes the key, as the message has none
               json_object('context',json(?6)))
         WHERE run_id=?4 AND type='user_message' AND json_extract(payload_json,'$.messageId')=?5
         RETURNING payload_json",
            params![
                at,
                edit.text,
                message["attachments"].to_string(),
                edit.run_id,
                mid,
                message.get("context").map(Value::to_string)
            ],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(item) = item {
        projection::event(
            &tx,
            edit.thread_id,
            Some(edit.run_id),
            "turn-item.updated",
            &serde_json::from_str(&item)?,
            &at,
        )?;
    }
    let result = control::commit(tx, edit.thread_id, &key, input)?;
    if let Some((_, claimed)) = staged {
        claimed.keep();
    }
    Ok(result)
}
