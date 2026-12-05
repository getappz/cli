// These statements run on the caller's current SQLite connection, including inside transactions.
const RESTORED_PAYLOAD: &str = "CASE
    WHEN orchestration_events.event_type IN ('subagent.updated', 'turn-item.updated')
      AND json_type(orchestration_events.payload_json, '$.promptSequence') = 'integer'
    THEN json_set(json_remove(orchestration_events.payload_json, '$.promptSequence'), '$.prompt',
      (SELECT json_extract(anchor.payload_json, '$.prompt') FROM orchestration_events AS anchor
       WHERE anchor.sequence = json_extract(orchestration_events.payload_json, '$.promptSequence')))
    ELSE orchestration_events.payload_json END";
const THREAD: &str = "application_event_version = 2 AND aggregate_kind = 'thread'";
const APPLICATION: &str =
    "aggregate_kind = 'project' OR (application_event_version = 2 AND aggregate_kind = 'thread')";
const HIGH_WATER: &str = "INDEXED BY idx_orchestration_events_application_high_water";

/// Compile the fixed command vocabulary. All event identifiers and range values remain bindings.
pub(super) fn statement(command: &str) -> Option<String> {
    let mut parts = command.split_ascii_whitespace();
    let name = parts.next()?;
    let sql = match name {
        "events" => {
            let agent = match parts.next()? {
                "agent" => true,
                "application" => false,
                _ => return None,
            };
            let mut filters = String::new();
            let mut index = if agent { "" } else { HIGH_WATER };
            for field in parts {
                let column = match field {
                    "thread" => "stream_id",
                    "command" => {
                        index = "INDEXED BY idx_orch_events_command_id";
                        "command_id"
                    }
                    "type" => "event_type",
                    _ => return None,
                };
                filters.push_str(&format!(" AND {column} = ?"));
            }
            let scope = if agent { THREAD } else { APPLICATION };
            return Some(format!("SELECT sequence,event_id,command_id,aggregate_kind,stream_id,event_type,
                occurred_at,{RESTORED_PAYLOAD} AS payload_json,metadata_json,application_event_version,
                causation_event_id,correlation_id FROM orchestration_events {index}
                WHERE sequence > ? AND sequence <= ? AND ({scope}) {filters} ORDER BY sequence ASC LIMIT ?"));
        }
        "agent-stats" => format!("SELECT COUNT(*) AS eventCount,
            COALESCE(SUM(octet_length(payload_json)),0) AS rawPayloadBytes,
            COALESCE(MAX(event_type = 'thread.created'),0) AS hasCreateEvent FROM
            (SELECT {RESTORED_PAYLOAD} AS payload_json,event_type FROM orchestration_events
             WHERE {THREAD} AND stream_id = ? AND sequence > ? AND sequence <= ? ORDER BY sequence ASC LIMIT ?)"),
        "application-stats" => format!("SELECT COUNT(*) AS eventCount,
            COALESCE(SUM(octet_length({RESTORED_PAYLOAD})),0) AS rawPayloadBytes FROM orchestration_events {HIGH_WATER}
            WHERE sequence > ? AND sequence <= ? AND ({APPLICATION})"),
        "latest-agent" => format!("SELECT MAX(sequence) AS sequence FROM orchestration_events
            INDEXED BY idx_orchestration_events_application_sequence WHERE {THREAD}"),
        "latest-thread" => format!("SELECT MAX(sequence) AS sequence FROM orchestration_events
            INDEXED BY idx_orchestration_events_agent_stream_sequence WHERE {THREAD} AND stream_id = ?"),
        "latest-application" => format!("SELECT MAX(sequence) AS sequence FROM orchestration_events {HIGH_WATER} WHERE {APPLICATION}"),
        "pruned-through" => "SELECT last_sequence FROM orchestration_v2_projection_metadata WHERE projection_name = ?".to_owned(),
        _ => return None,
    };
    parts.next().is_none().then_some(sql)
}
