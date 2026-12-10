use super::{Connection, OptionalExtension, Result, Value, json};
use crate::orchestration_replay;
use rusqlite::params;
use std::collections::HashMap;

const MAX_EVENTS: i64 = 128;
const MAX_BYTES: usize = 1_048_576;

pub(super) fn read(
    db: &Connection,
    id: &str,
    after: u64,
    through: u64,
    deleted: bool,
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
    let stats = orchestration_replay::statement("agent-stats").unwrap();
    let (count, raw_bytes, created): (i64, i64, bool) =
        db.query_row(&stats, params![id, after, through, MAX_EVENTS + 1], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
    if count > MAX_EVENTS || raw_bytes > MAX_BYTES as i64 || (created && !deleted) {
        return Ok(None);
    }
    let deletion: Option<i64> = db.query_row(
        "SELECT max(sequence) FROM orchestration_events WHERE stream_id=?1
         AND aggregate_kind='thread' AND application_event_version=2 AND event_type='thread.deleted'
         AND sequence>?2 AND sequence<=?3",
        params![id, after, through],
        |row| row.get(0),
    )?;
    let sql = orchestration_replay::statement("events agent thread").unwrap();
    let mut query = db.prepare(&sql)?;
    let mut rows = query.query(params![after, through, id, MAX_EVENTS + 1])?;
    let mut events = Vec::new();
    let mut last = after;
    while let Some(row) = rows.next()? {
        last = row.get("sequence")?;
        let payload = row.get_ref("payload_json")?.as_str()?;
        let metadata = row.get_ref("metadata_json")?.as_str()?;
        let event_type = row.get_ref("event_type")?.as_str()?;
        let Some(validate) = payload_validator(event_type) else {
            continue;
        };
        let mut payload: Value = serde_json::from_str(payload)?;
        if !payload.is_object()
            || payload.get("threadId").is_some_and(|thread| thread != id)
            || !validate(&payload, id)
        {
            return Err(format!("Invalid persisted {event_type} payload").into());
        }
        if deletion.is_some_and(|sequence| last < sequence) {
            continue;
        }
        match event_type {
            "turn-item.updated" => payload = super::wire::item(payload),
            "checkpoint.captured" => super::wire::cap_checkpoint(&mut payload),
            "context-handoff.updated" => super::wire::cap_handoff(&mut payload),
            "provider-session.attached" | "provider-session.updated" => {
                super::wire::provider_session_defaults(&mut payload);
            }
            "provider-thread.updated" => super::wire::provider_thread_defaults(&mut payload),
            "thread.visit-recorded" => {
                if payload.get("lastVisitedAt").is_none() {
                    payload["lastVisitedAt"] = Value::Null;
                }
                if let Some(opens) = payload.get_mut("opens")
                    && !opens.is_null()
                    && !valid_thread_opens(opens)
                {
                    *opens = Value::Null;
                }
            }
            _ => {}
        }
        let event_id = row.get_ref("event_id")?.as_str()?;
        let occurred_at = row.get_ref("occurred_at")?.as_str()?;
        if !valid_id(event_id) || chrono::DateTime::parse_from_rfc3339(occurred_at).is_err() {
            return Err("Invalid persisted event header".into());
        }
        let mut event = json!({
            "id":event_id,"threadId":id,"type":event_type,"occurredAt":occurred_at,"payload":payload,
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
                    return Err(format!("Invalid persisted event {key}").into());
                }
                event[key] = value.clone();
            }
        }
        events.push(json!({"kind":"event","sequence":last,"event":event}));
    }
    if last != through {
        return Ok(None);
    }
    coalesce(&mut events);
    let mut bytes = 0;
    for event in &events {
        bytes += event.to_string().len();
        if bytes > MAX_BYTES {
            return Ok(None);
        }
    }
    Ok(Some(events))
}

fn coalesce(events: &mut Vec<Value>) {
    fn update_key(event: &Value) -> Option<(usize, &Value, &Value, &Value)> {
        let event = &event["event"];
        let payload = &event["payload"];
        let family = match event["type"].as_str()? {
            "message.updated" if payload["role"] == "assistant" && payload["streaming"] == true => {
                0
            }
            "turn-item.updated" if payload["status"] == "running" => {
                match payload["type"].as_str()? {
                    "assistant_message" | "reasoning" if payload["streaming"] == true => 1,
                    "command_execution" | "file_change" | "file_search" | "web_search"
                    | "dynamic_tool" => 1,
                    _ => return None,
                }
            }
            _ => return None,
        };
        Some((family, &event["runId"], &payload["type"], &payload["id"]))
    }

    let mut latest = HashMap::new();
    let mut pending = [None, None];
    let mut keep = vec![true; events.len()];
    for (index, event) in events.iter().enumerate() {
        let Some(key) = update_key(event) else {
            latest.clear();
            pending = [None, None];
            continue;
        };
        let current = &mut pending[key.0];
        // An identity change within either family must preserve insertion order.
        if current.is_some_and(|previous| previous != key) {
            latest.clear();
        }
        *current = Some(key);
        if let Some(previous) = latest.insert(key, index) {
            keep[previous] = false;
        }
    }
    let mut keep = keep.into_iter();
    events.retain(|_| keep.next().unwrap());
}

fn validate_turn_item(payload: &Value, thread_id: &str) -> Option<()> {
    let fields = payload.as_object()?;
    let kind = fields.get("type")?.as_str()?;
    let valid = id(&payload["id"])
        && fields.get("threadId")?.as_str() == Some(thread_id)
        && fields.get("ordinal")?.as_u64().is_some()
        && date(fields.get("updatedAt")?)
        && ["runId", "nodeId", "providerTurnId", "parentItemId"]
            .iter()
            .all(|key| {
                fields
                    .get(*key)
                    .is_some_and(|value| value.is_null() || value.as_str().is_some_and(valid_id))
            })
        && if kind == "fork" {
            fields.get("providerThreadId").is_none_or(id)
        } else {
            fields
                .get("providerThreadId")
                .is_some_and(|value| value.is_null() || id(value))
        }
        && ["startedAt", "completedAt"].iter().all(|key| {
            fields
                .get(*key)
                .is_some_and(|value| value.is_null() || date(value))
        })
        && fields
            .get("title")
            .is_some_and(|value| value.is_null() || value.is_string())
        && fields
            .get("nativeItemRef")
            .is_some_and(|value| value.is_null() || value.is_object())
        && matches!(
            fields.get("status")?.as_str()?,
            "idle"
                | "pending"
                | "running"
                | "waiting"
                | "completed"
                | "failed"
                | "cancelled"
                | "interrupted"
        )
        && match kind {
            "user_message" => {
                id(&payload["messageId"])
                    && payload["text"].is_string()
                    && attachments(&payload["attachments"])
                    && creation(payload)
                    && matches!(
                        payload["inputIntent"].as_str(),
                        Some("turn_start" | "queued_turn" | "steer" | "promoted_queued_to_steer")
                    )
            }
            "assistant_message" => {
                id(&payload["messageId"])
                    && payload["text"].is_string()
                    && payload["streaming"].is_boolean()
                    && payload.get("attachments").is_none_or(attachments)
            }
            "reasoning" => payload["text"].is_string() && payload["streaming"].is_boolean(),
            "proposed_plan" => {
                id(&payload["planId"])
                    && payload["markdown"].is_string()
                    && payload["streaming"].is_boolean()
            }
            "todo_list" => id(&payload["planId"]) && payload["steps"].is_array(),
            "notification" => {
                id(&payload["source"]["kind"]) && id(&payload["outcome"]) && id(&payload["summary"])
            }
            "user_input_request" => id(&payload["requestId"]) && payload["questions"].is_array(),
            "approval_request" => id(&payload["requestId"]) && id(&payload["requestKind"]),
            "command_execution" => {
                fields.get("input")?.is_string()
                    && fields.get("output").is_none_or(Value::is_string)
                    && fields
                        .get("exitCode")
                        .is_none_or(|value| value.as_i64().is_some())
            }
            "dynamic_tool" => {
                fields.contains_key("input")
                    && fields
                        .get("toolName")
                        .is_some_and(|value| value.is_null() || id(value))
            }
            "file_change" => {
                id(&payload["fileName"])
                    && ["diffStr", "oldStr", "newStr"]
                        .iter()
                        .all(|key| fields.get(*key).is_none_or(Value::is_string))
            }
            "file_search" | "web_search" => fields.get("results").is_none_or(Value::is_array),
            "checkpoint" => {
                id(&payload["checkpointId"])
                    && id(&payload["scopeId"])
                    && checkpoint_files(&payload["files"])
            }
            "run_interrupt_request" | "run_interrupt_result" | "system_notice" => {
                payload["message"].is_string()
            }
            "error" => payload["failure"].is_object(),
            "compaction" => fields
                .get("driver")
                .is_some_and(|value| value.is_null() || slug(value)),
            "handoff" => {
                id(&payload["contextHandoffId"])
                    && id(&payload["toProviderThreadId"])
                    && ids(&payload["fromProviderThreadIds"])
                    && ids(&payload["fromProviderInstanceIds"])
                    && slug(&payload["toProviderInstanceId"])
                    && id(&payload["strategy"])
            }
            "fork" => id(&payload["source"]["type"]) && id(&payload["targetThreadId"]),
            "thread_created" => {
                id(&payload["targetThreadId"])
                    && fields
                        .get("targetRunId")
                        .is_some_and(|value| value.is_null() || id(value))
                    && slug(&payload["targetProviderInstanceId"])
                    && id(&payload["targetModel"])
            }
            "subagent" => {
                id(&payload["subagentId"])
                    && slug(&payload["driver"])
                    && slug(&payload["providerInstanceId"])
                    && subagent_body(payload)
            }
            "secret_request" => {
                id(&payload["label"])
                    && payload["reason"].is_string()
                    && id(&payload["secretStatus"])
            }
            "link_request" => payload["reason"].is_string() && id(&payload["linkStatus"]),
            "handoff_request" => id(&payload["handoffStatus"]),
            "feedback_request" => payload["preview"].is_object() && id(&payload["feedbackStatus"]),
            _ => false,
        };
    valid.then_some(())
}

fn payload_validator(kind: &str) -> Option<fn(&Value, &str) -> bool> {
    Some(match kind {
        "turn-item.updated" => |p, thread| validate_turn_item(p, thread).is_some(),
        "message.updated" => |p, thread| message(p, thread).is_some(),
        "thread.created"
        | "thread.archived"
        | "thread.unarchived"
        | "thread.deleted"
        | "thread.settled"
        | "thread.unsettled"
        | "thread.snoozed"
        | "thread.unsnoozed"
        | "thread.pinned"
        | "thread.auto-settle-set"
        | "thread.unpinned"
        | "thread.pin-reordered"
        | "thread.active-reordered"
        | "thread.tags-updated"
        | "thread.tool-overrides-updated"
        | "thread.visited"
        | "thread.marked-unread"
        | "thread.pull-request-synced"
        | "thread.issue-synced"
        | "thread.metadata-updated"
        | "thread.runtime-mode-updated"
        | "thread.interaction-mode-updated"
        | "thread.model-selection-updated"
        | "thread.provider-switched"
        | "thread.guest-share-updated" => |p, thread| {
            p["id"] == thread
                && id(&p["projectId"])
                && p["title"].is_string()
                && p["modelSelection"].is_object()
                && date(&p["updatedAt"])
                && date(&p["createdAt"])
        },
        "thread.pull-request-link-updated" => |p, _| {
            id(&p["host"])
                && id(&p["repository"])
                && id(&p["url"])
                && p["number"].as_u64().is_some_and(|number| number > 0)
                && p["linkedAt"].is_string()
        },
        "thread.visit-recorded" => |p, _| {
            p.get("lastVisitedAt")
                .is_none_or(|value| value.is_null() || date(value))
        },
        "run.created" | "run.updated" => |p, thread| {
            p["threadId"] == thread
                && id(&p["id"])
                && id(&p["status"])
                && id(&p["userMessageId"])
                && p["modelSelection"].is_object()
                && date(&p["requestedAt"])
        },
        "run.background-work-cancelled" => {
            |p, _| id(&p["runId"]) && p["restartCancelledBackgroundWork"].is_array()
        }
        "run.output-submitted" => |p, _| id(&p["runId"]) && p["output"].is_object(),
        "run-attempt.created" | "run-attempt.updated" => |p, _| {
            id(&p["id"])
                && id(&p["runId"])
                && id(&p["status"])
                && id(&p["rootNodeId"])
                && p["attemptOrdinal"].as_u64().is_some()
        },
        "node.updated" => |p, thread| {
            p["threadId"] == thread
                && id(&p["id"])
                && id(&p["rootNodeId"])
                && id(&p["status"])
                && id(&p["kind"])
        },
        "subagent.updated" => |p, thread| {
            p["threadId"] == thread
                && id(&p["id"])
                && id(&p["status"])
                && date(&p["updatedAt"])
                && subagent_body(p)
        },
        "provider-session.attached" | "provider-session.updated" => |p, _| {
            id(&p["id"])
                && slug(&p["driver"])
                && slug(&p["providerInstanceId"])
                && id(&p["status"])
                && p["capabilities"].is_object()
                && date(&p["updatedAt"])
        },
        "provider-session.detached" => |p, _| id(&p["providerSessionId"]) && date(&p["detachedAt"]),
        "provider-thread.updated" => |p, _| {
            id(&p["id"])
                && slug(&p["driver"])
                && slug(&p["providerInstanceId"])
                && id(&p["status"])
                && ids(&p["handoffIds"])
        },
        "provider-turn.updated" => |p, _| {
            id(&p["id"])
                && id(&p["providerThreadId"])
                && id(&p["nodeId"])
                && p["ordinal"].as_u64().is_some()
                && id(&p["status"])
        },
        "runtime-request.updated" => |p, _| {
            id(&p["id"])
                && id(&p["nodeId"])
                && id(&p["kind"])
                && id(&p["status"])
                && id(&p["responseCapability"]["type"])
                && date(&p["createdAt"])
        },
        "plan.updated" => |p, thread| {
            p["threadId"] == thread
                && id(&p["id"])
                && id(&p["nodeId"])
                && id(&p["status"])
                && match p["kind"].as_str() {
                    Some("proposed_plan") => p["markdown"].is_string(),
                    Some("todo_list") => p["steps"].is_array(),
                    _ => false,
                }
        },
        "checkpoint-scope.created" => |p, thread| {
            p["threadId"] == thread
                && id(&p["id"])
                && id(&p["nodeId"])
                && id(&p["kind"])
                && date(&p["createdAt"])
        },
        "checkpoint.captured" => |p, thread| {
            p["threadId"] == thread
                && id(&p["id"])
                && id(&p["scopeId"])
                && id(&p["nodeId"])
                && id(&p["status"])
                && date(&p["capturedAt"])
                && checkpoint_files(&p["files"])
        },
        "checkpoint.rollback-requested" => {
            |p, _| id(&p["scopeId"]) && id(&p["checkpointId"]) && date(&p["requestedAt"])
        }
        "context-handoff.updated" => |p, thread| {
            p["threadId"] == thread
                && id(&p["id"])
                && id(&p["targetRunId"])
                && id(&p["toProviderThreadId"])
                && id(&p["status"])
                && p["summaryText"].is_string()
                && date(&p["updatedAt"])
        },
        "context-transfer.created" | "context-transfer.updated" => |p, thread| {
            (p["sourceThreadId"] == thread || p["targetThreadId"] == thread)
                && id(&p["sourceThreadId"])
                && id(&p["targetThreadId"])
                && id(&p["id"])
                && id(&p["type"])
                && id(&p["status"])
                && p["sourcePoint"].is_object()
                && date(&p["updatedAt"])
        },
        _ => return None,
    })
}

fn id(value: &Value) -> bool {
    value.as_str().is_some_and(valid_id)
}

fn slug(value: &Value) -> bool {
    value.as_str().is_some_and(provider_slug)
}

fn ids(value: &Value) -> bool {
    value.as_array().is_some_and(|values| values.iter().all(id))
}

fn valid_thread_opens(value: &Value) -> bool {
    value["openedAt"].is_number()
        && value.get("scoredAt").is_none_or(Value::is_number)
        && value["score"].as_f64().is_some_and(|score| score >= 0.0)
        && value["picks"].as_array().is_some_and(|picks| {
            picks.len() <= 3
                && picks.iter().all(|pick| {
                    pick["at"].is_number()
                        && pick["query"]
                            .as_str()
                            .is_some_and(|query| query.encode_utf16().count() <= 32)
                })
        })
}

fn checkpoint_files(value: &Value) -> bool {
    value.as_array().is_some_and(|files| {
        files.iter().all(|file| {
            file["path"].as_str().is_some_and(|path| !path.is_empty())
                && id(&file["kind"])
                && file["additions"].as_u64().is_some()
                && file["deletions"].as_u64().is_some()
        })
    })
}

fn subagent_body(value: &Value) -> bool {
    value["prompt"].is_string()
        && value
            .get("result")
            .is_some_and(|result| result.is_null() || result.is_string())
}

fn date(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|value| chrono::DateTime::parse_from_rfc3339(value).is_ok())
}

fn message(payload: &Value, thread_id: &str) -> Option<()> {
    let fields = payload.as_object()?;
    let valid = fields.keys().all(|key| {
        matches!(
            key.as_str(),
            "id" | "threadId"
                | "runId"
                | "nodeId"
                | "role"
                | "text"
                | "attachments"
                | "streaming"
                | "createdBy"
                | "creationSource"
                | "createdAt"
                | "updatedAt"
                | "scheduledTaskId"
                | "senderThreadId"
                | "followsThreadSelection"
                | "workflowScript"
                | "notification"
                | "context"
                | "linkedSender"
                | "idleCompaction"
                | "delegatedCompletion"
        )
    }) && id(&payload["id"])
        && payload["threadId"] == thread_id
        && ["runId", "nodeId"].iter().all(|key| {
            fields
                .get(*key)
                .is_some_and(|value| value.is_null() || id(value))
        })
        && matches!(payload["role"].as_str()?, "user" | "assistant" | "system")
        && payload["text"].is_string()
        && attachments(&payload["attachments"])
        && fields.get("notification").is_none_or(Value::is_object)
        && fields.get("context").is_none_or(Value::is_object)
        && fields.get("linkedSender").is_none_or(Value::is_object)
        && fields
            .get("idleCompaction")
            .is_none_or(|value| matches!(value.as_str(), Some("beforeCacheExpires" | "onReturn")))
        && fields.get("delegatedCompletion").is_none_or(|value| {
            id(&value["parentRunId"])
                && ids(&value["taskIds"])
                && value["generation"]
                    .as_u64()
                    .is_some_and(|generation| generation > 0)
        })
        && ["scheduledTaskId", "senderThreadId"].iter().all(|key| {
            fields
                .get(*key)
                .is_none_or(|value| value.as_str().is_some_and(valid_id))
        })
        && fields
            .get("followsThreadSelection")
            .is_none_or(|v| v == true)
        && fields.get("workflowScript").is_none_or(Value::is_boolean)
        && fields.get("streaming")?.is_boolean()
        && creation(payload)
        && date(&payload["createdAt"])
        && date(&payload["updatedAt"]);
    valid.then_some(())
}

fn creation(payload: &Value) -> bool {
    matches!(
        payload["createdBy"].as_str(),
        Some("user" | "agent" | "system")
    ) && matches!(
        payload["creationSource"].as_str(),
        Some("web" | "mobile" | "mcp" | "provider" | "server")
    )
}

fn attachments(value: &Value) -> bool {
    value.as_array().is_some_and(|attachments| {
        attachments.iter().all(|attachment| {
            let valid = attachment.as_object().is_some_and(|fields| {
                fields.keys().all(|key| {
                    matches!(
                        key.as_str(),
                        "type" | "id" | "name" | "mimeType" | "sizeBytes" | "source"
                    )
                })
            }) && bounded_id(&attachment["id"], 128)
                && bounded_id(&attachment["name"], 255)
                && bounded_id(&attachment["mimeType"], 100);
            let Some(size) = attachment["sizeBytes"].as_u64() else {
                return false;
            };
            valid
                && match attachment["type"].as_str() {
                    Some("image") => {
                        size <= 10 * 1024 * 1024
                            && attachment["mimeType"]
                                .as_str()
                                .and_then(|mime| mime.get(..6))
                                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("image/"))
                            && attachment.get("source").is_none_or(|source| {
                                source["kind"] == "snap-shot"
                                    && date(&source["capturedAt"])
                                    && id(&source["appName"])
                                    && source["windowTitle"].is_string()
                            })
                    }
                    Some("file") => {
                        (1..=50 * 1024 * 1024).contains(&size)
                            && attachment
                                .get("source")
                                .is_none_or(|source| source["_tag"] == "pasted-text")
                    }
                    _ => bounded_id(&attachment["type"], 50) && attachment.get("source").is_none(),
                }
        })
    })
}

fn bounded_id(value: &Value, max: usize) -> bool {
    value
        .as_str()
        .is_some_and(|text| valid_id(text) && text.encode_utf16().count() <= max)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_legacy_pull_request_link_timestamps() {
        let validate = payload_validator("thread.pull-request-link-updated").unwrap();
        assert!(validate(
            &json!({
                "host":"github.com","repository":"owner/repo","number":4,
                "url":"https://github.com/owner/repo/pull/4","linkedAt":"legacy","source":"manual",
                "snapshot":null,"stack":null,
            }),
            "thread"
        ));
    }

    #[test]
    fn accepts_visits_with_optional_open_statistics() {
        let validate = payload_validator("thread.visit-recorded").unwrap();
        let timestamp = "2026-12-05T01:02:03.000Z";
        assert!(validate(&json!({"lastVisitedAt":timestamp}), "thread"));
        let opens = json!({"openedAt":1,"score":2.5,"picks":[{"query":"fix","at":1}]});
        assert!(validate(
            &json!({"lastVisitedAt":null,"opens":opens}),
            "thread"
        ));
        assert!(valid_thread_opens(&opens));
        assert!(!valid_thread_opens(&json!(42)));
    }

    #[test]
    fn accepts_fork_turn_item_without_a_provider_thread() {
        let payload = json!({
            "id":"fork-item","threadId":"source","runId":null,"nodeId":null,
            "providerTurnId":null,"nativeItemRef":null,"parentItemId":null,
            "ordinal":1,"status":"completed","title":null,"startedAt":null,
            "completedAt":null,"updatedAt":"2026-12-05T01:02:03.000Z",
            "type":"fork","source":{"type":"run","threadId":"source","runId":"run"},
            "targetThreadId":"target",
        });
        assert!(validate_turn_item(&payload, "source").is_some());
    }

    #[test]
    fn coalesces_streaming_replacements_without_crossing_identity_changes() {
        let streaming = |sequence, kind, item_type, id| {
            json!({
                "sequence":sequence,"event":{"type":kind,"runId":"run",
                    "payload":{"type":item_type,"id":id,"status":"running","role":"assistant","streaming":true}},
            })
        };
        let message = |sequence, id| streaming(sequence, "message.updated", "", id);
        let item = |sequence| streaming(sequence, "turn-item.updated", "assistant_message", "item");
        let mut events = vec![
            message(1, "m"),
            item(2),
            message(3, "m"),
            item(4),
            message(5, "new"),
            item(6),
            json!({"sequence":7,"event":{"type":"checkpoint.captured"}}),
            item(8),
        ];
        coalesce(&mut events);
        let sequences: Vec<_> = events
            .iter()
            .map(|event| event["sequence"].as_u64().unwrap())
            .collect();
        assert_eq!(sequences, [3, 4, 5, 6, 7, 8]);
    }
}
