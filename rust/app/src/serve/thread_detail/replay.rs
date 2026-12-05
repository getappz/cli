use super::{Connection, OptionalExtension, Result, Value, json};
use crate::orchestration_replay;
use rusqlite::params;

const MAX_EVENTS: usize = 128;
const MAX_BYTES: usize = 1_048_576;

pub(super) fn read(
    db: &Connection,
    id: &str,
    after: u64,
    through: u64,
) -> Result<Option<Vec<Value>>> {
    let (after, through) = (i64::try_from(after)?, i64::try_from(through)?);
    let pruned: Option<i64> = db
        .query_row(
            "SELECT last_sequence FROM orchestration_v2_projection_metadata
         WHERE projection_name='event-log-pruned-through'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if after < pruned.unwrap_or(0) {
        return Ok(None);
    }
    let sql = orchestration_replay::statement("events agent thread").unwrap();
    let mut query = db.prepare(&sql)?;
    let mut rows = query.query(params![after, through, id, MAX_EVENTS as i64 + 1])?;
    let (mut raw_bytes, mut encoded_bytes) = (0, 0);
    let mut events = Vec::new();
    while let Some(row) = rows.next()? {
        if events.len() == MAX_EVENTS || row.get_ref("event_type")?.as_str()? != "message.updated" {
            return Ok(None);
        }
        let payload = row.get_ref("payload_json")?.as_str()?;
        let metadata = row.get_ref("metadata_json")?.as_str()?;
        raw_bytes += payload.len() + metadata.len();
        if raw_bytes > MAX_BYTES {
            return Ok(None);
        }
        let Some(payload) = plain_message(serde_json::from_str(payload)?, id) else {
            return Ok(None);
        };
        let event_id = row.get_ref("event_id")?.as_str()?;
        let occurred_at = row.get_ref("occurred_at")?.as_str()?;
        if !valid_id(event_id) || chrono::DateTime::parse_from_rfc3339(occurred_at).is_err() {
            return Ok(None);
        }
        let mut event = json!({
            "id":event_id,"threadId":id,"type":"message.updated","occurredAt":occurred_at,"payload":payload,
        });
        let metadata: Value = serde_json::from_str(metadata)?;
        for key in [
            "runId",
            "nodeId",
            "driver",
            "providerInstanceId",
            "rawEventId",
        ] {
            if let Some(value) = metadata.get(key) {
                let validate = match key {
                    "driver" | "providerInstanceId" => provider_slug,
                    _ => valid_id,
                };
                if !value.as_str().is_some_and(validate) {
                    return Ok(None);
                }
                event[key] = value.clone();
            }
        }
        let sequence: i64 = row.get("sequence")?;
        let item = json!({"kind":"event","sequence":sequence,"event":event});
        encoded_bytes += item.to_string().len();
        if encoded_bytes > MAX_BYTES {
            return Ok(None);
        }
        events.push(item);
    }
    let complete = events.last().and_then(|item| item["sequence"].as_i64()) == Some(through);
    Ok(complete.then_some(events))
}

// shortcut: replay messages with the base fields and empty attachments until rich payload schemas are ported.
fn plain_message(payload: Value, thread_id: &str) -> Option<Value> {
    let fields = payload.as_object()?;
    let valid = fields.len() == 12
        && fields.get("id")?.as_str().is_some_and(valid_id)
        && fields.get("threadId")?.as_str() == Some(thread_id)
        && ["runId", "nodeId"].iter().all(|key| {
            fields
                .get(*key)
                .is_some_and(|value| value.is_null() || value.as_str().is_some_and(valid_id))
        })
        && matches!(
            fields.get("role")?.as_str()?,
            "user" | "assistant" | "system"
        )
        && fields.get("text")?.is_string()
        && fields.get("attachments")?.as_array()?.is_empty()
        && fields.get("streaming")?.is_boolean()
        && matches!(
            fields.get("createdBy")?.as_str()?,
            "user" | "agent" | "system"
        )
        && matches!(
            fields.get("creationSource")?.as_str()?,
            "web" | "mobile" | "mcp" | "provider" | "server"
        )
        && ["createdAt", "updatedAt"].iter().all(|key| {
            fields
                .get(*key)
                .and_then(Value::as_str)
                .is_some_and(|value| chrono::DateTime::parse_from_rfc3339(value).is_ok())
        });
    valid.then_some(payload)
}

fn valid_id(value: &str) -> bool {
    !value.is_empty() && value.trim() == value
}

fn provider_slug(value: &str) -> bool {
    value.len() <= 64
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}
