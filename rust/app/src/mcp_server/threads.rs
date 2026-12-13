use super::*;
use rusqlite::OptionalExtension;
use std::sync::LazyLock;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
pub(super) static WEBHOOK: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r#"(/(?:v1/hooks/[0-9a-f]{16}|api/hooks)/[^/\s"'\\]+/)[A-Za-z0-9_-]+"#)
        .unwrap()
});

fn n(args: &Value, key: &str, default: i64, min: i64, max: i64) -> Result<i64> {
    match args.get(key) {
        None => Ok(default),
        Some(v) => Ok(v
            .as_i64()
            .filter(|n| *n >= min)
            .ok_or_else(|| format!("Invalid {key}"))?
            .min(max)),
    }
}
pub(super) fn read(dir: &Path, tool: &str, args: &Value) -> Result<Value> {
    let db =
        Connection::open_with_flags(dir.join("statev2.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::from_secs(5))?;
    let env = fs::read_to_string(dir.join("environment-id"))?;
    let env = env.trim();
    if tool == "t3_thread_list" {
        let tx = db.unchecked_transaction()?;
        return list(&tx, env, args);
    }
    let id = args["threadId"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or("Missing thread id.")?;
    crate::legacy_history::ensure_transcript(dir, &db, id)?;
    let tx = db.unchecked_transaction()?;
    let mut thread =
        summary(&tx, env, id, true)?.ok_or_else(|| format!("Thread {id} was not found."))?;
    let mut query = tx.prepare(
        "SELECT r.run_id,r.ordinal,r.status,r.provider_instance_id,r.requested_at,r.completed_at,r.payload_json,
          (SELECT json_extract(t.payload_json,'$.model') FROM orchestration_v2_projection_provider_turns t
           WHERE t.thread_id=r.thread_id AND t.run_attempt_id=json_extract(r.payload_json,'$.activeAttemptId')
           ORDER BY t.ordinal DESC,t.provider_thread_id LIMIT 1)
         FROM orchestration_v2_projection_runs r WHERE r.thread_id=?1 ORDER BY r.ordinal DESC LIMIT ?2",
    )?;
    let runs=query.query_map(params![id,n(args,"runLimit",10,1,50)?],|r|{
        let payload:String=r.get(6)?;let v:Value=serde_json::from_str(&payload).map_err(|_|rusqlite::Error::InvalidQuery)?;
        Ok(json!({"runId":r.get::<_,String>(0)?,"ordinal":r.get::<_,i64>(1)?,"status":r.get::<_,String>(2)?,"providerInstanceId":r.get::<_,String>(3)?,"model":v["modelSelection"]["model"],"executedModel":r.get::<_,Option<String>>(7)?,"requestedAt":r.get::<_,String>(4)?,"startedAt":v["startedAt"],"completedAt":r.get::<_,Option<String>>(5)?}))
    })?.collect::<rusqlite::Result<Vec<_>>>()?;
    let limit = n(args, "limit", 10, 1, 100)? as usize;
    let after = n(args, "afterPosition", -1, -1, i64::MAX)?;
    let before = n(args, "beforePosition", i64::MAX, 0, i64::MAX)?;
    let offset = n(args, "textOffset", 0, 0, i64::MAX)? as usize;
    let max_chars = n(args, "maxCharsPerItem", 500, 1, 20000)? as usize;
    let item_id = args["itemId"].as_str();
    let offset = if item_id.is_some() { offset } else { 0 };
    let newest = args.get("afterPosition").is_none() || args.get("beforePosition").is_some();
    let timeline = crate::thread_history::visible(&tx, id)?;
    let in_view: Vec<_> = timeline
        .iter()
        .enumerate()
        .filter(|(_, entry)| {
            item_id.map_or_else(
                || {
                    args["view"] == "activity"
                        || matches!(
                            entry.kind.as_str(),
                            "user_message" | "assistant_message" | "proposed_plan"
                        )
                },
                |id| id == entry.id,
            )
        })
        .collect();
    let mut selected: Vec<_> = in_view
        .iter()
        .copied()
        .filter(|(position, _)| {
            item_id.is_some() || (*position as i64 > after && (*position as i64) < before)
        })
        .collect();
    let has_more = if newest {
        in_view
            .last()
            .is_some_and(|(position, _)| *position as i64 >= before)
    } else {
        selected.len() > limit
    };
    if newest && selected.len() > limit {
        selected.drain(..selected.len() - limit);
    } else {
        selected.truncate(limit);
    }
    let page_start = selected
        .first()
        .map_or(after.saturating_add(1), |(position, _)| *position as i64);
    let has_earlier = in_view
        .first()
        .is_some_and(|(position, _)| (*position as i64) < page_start);

    let mut messages = tx.prepare_cached(
        "SELECT payload_json FROM orchestration_v2_projection_messages WHERE thread_id=?1 AND message_id=?2"
    )?;
    thread["itemCount"] = timeline.len().into();
    let mut envelope = json!({
        "thread":thread,"recentRuns":runs,"nextPosition":null,"hasMore":false,
        "earlierPosition":null,"items":[],"note":TRUNCATED_NOTE,
    });
    let budget = 30_000usize
        .saturating_sub(envelope.to_string().len())
        .max(15_000);
    let mut bytes = 0;
    let page_size = selected.len();
    if newest {
        selected.reverse();
    }
    let mut items = Vec::new();
    for (position, entry) in selected {
        let kind = entry.kind.as_str();
        let payload = entry.item(&tx)?;
        let message: Value = messages
            .query_row(
                params![entry.source, payload["messageId"].as_str()],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .map(|raw| serde_json::from_str(&raw))
            .transpose()?
            .unwrap_or(Value::Null);
        let body = activity_text(kind, &payload)?;
        let safe = body
            .as_deref()
            .map(|text| WEBHOOK.replace_all(text, "${1}[withheld]"));
        let created_by = if message["role"] == "user"
            && message["attachments"].as_array().is_none_or(Vec::is_empty)
            && message["text"]
                .as_str()
                .is_some_and(|text| text.trim().eq_ignore_ascii_case("/compact"))
            && (message.get("idleCompaction").is_some()
                || (message["createdBy"] == "agent" && message["creationSource"] == "server"))
        {
            json!("system")
        } else {
            message["createdBy"].clone()
        };
        let mut item = json!({"position":position,"visibility":entry.visibility,"sourceThreadId":entry.source,
            "itemId":entry.id,"runId":payload["runId"],"messageId":payload["messageId"],
            "createdBy":created_by,"creationSource":message["creationSource"],"type":kind,
            "status":payload["status"],"title":payload["title"],"updatedAt":payload["updatedAt"]});
        if let Some(sender) = message.get("senderThreadId") {
            item["senderThreadId"] = sender.clone();
        }
        if kind == "subagent"
            && let Some(subagent) = payload.get("subagentId")
        {
            item["subagentId"] = subagent.clone();
        }
        set_text_page(&mut item, safe.as_deref(), offset, max_chars);
        let size = item.to_string().len() + usize::from(!items.is_empty());
        if bytes + size > budget {
            if items.is_empty() {
                fit_text_page(&mut item, safe.as_deref(), offset, max_chars, budget);
                items.push(item);
            }
            break;
        }
        bytes += size;
        items.push(item);
    }
    let reduced = items.len() < page_size;
    if newest {
        items.reverse();
    }
    envelope["nextPosition"] = json!(items.last().map(|item| &item["position"]));
    envelope["hasMore"] = json!(has_more || (!newest && reduced));
    if has_earlier || (newest && reduced) {
        envelope["earlierPosition"] = json!(items.first().map(|item| &item["position"]));
    }
    if !items.iter().any(|item| item["textTruncated"] == true) {
        envelope.as_object_mut().unwrap().remove("note");
    }
    envelope["items"] = json!(items);
    Ok(envelope)
}

const TRUNCATED_NOTE: &str = "Some items are cut off (`textTruncated`). For the rest, raise `maxCharsPerItem`, or read again with that `itemId` and `textOffset=nextTextOffset`.";

pub(crate) fn text_boundary(text: &str, offset: usize, forward: bool) -> (usize, usize) {
    let mut units = 0;
    for (index, character) in text.char_indices() {
        let next = units + character.len_utf16();
        if offset < next {
            return if forward && offset > units {
                (index + character.len_utf8(), next)
            } else {
                (index, units)
            };
        }
        units = next;
    }
    (text.len(), units)
}

fn set_text_page(item: &mut Value, text: Option<&str>, offset: usize, max_chars: usize) {
    let (text, next) = text.map_or((None, None), |text| {
        let (start, offset) = text_boundary(text, offset, false);
        let limit = offset.saturating_add(max_chars);
        let (end, next) = text_boundary(text, limit, false);
        let (end, next) = if end == start && start < text.len() {
            text_boundary(text, limit, true)
        } else {
            (end, next)
        };
        (Some(&text[start..end]), (end < text.len()).then_some(next))
    });
    item["text"] = json!(text);
    item["textTruncated"] = json!(next.is_some());
    item["nextTextOffset"] = json!(next);
}

fn fit_text_page(item: &mut Value, text: Option<&str>, offset: usize, chars: usize, budget: usize) {
    fn fitting(mut high: usize, mut fits: impl FnMut(usize) -> bool) -> usize {
        let mut low = 0;
        while low < high {
            let mid = low + (high - low).div_ceil(2);
            if fits(mid) {
                low = mid;
            } else {
                high = mid - 1;
            }
        }
        low
    }
    let fit_text = |item: &mut Value| {
        let limit = fitting(chars.saturating_sub(1), |limit| {
            set_text_page(item, text, offset, limit.max(1));
            item.to_string().len() <= budget
        });
        set_text_page(item, text, offset, limit.max(1));
    };
    fit_text(item);
    if item.to_string().len() > budget
        && let Some(title) = item["title"].as_str().map(str::to_owned)
    {
        let preview = |units| &title[..text_boundary(&title, units, true).0];
        let units = fitting(title.encode_utf16().count().saturating_sub(1), |units| {
            item["title"] = json!(preview(units));
            item.to_string().len() <= budget / 2
        });
        item["title"] = json!(preview(units));
        fit_text(item);
    }
}

fn activity_text(kind: &str, payload: &Value) -> Result<Option<String>> {
    fn text(value: &Value) -> &str {
        value.as_str().unwrap_or_default()
    }
    fn lines<const N: usize>(lines: [Option<&str>; N]) -> String {
        lines.into_iter().flatten().collect::<Vec<_>>().join("\n")
    }
    let body = match kind {
        "dynamic_tool" => {
            let mut input = payload["input"].clone();
            if input["schedule"]["signature"]["secret"].is_string() {
                input["schedule"]["signature"]["secret"] = "[withheld]".into();
            }
            let mut body = json!({"toolName":payload["toolName"],"input":input});
            if let Some(output) = payload.get("output") {
                body["output"] = output.clone();
            }
            Some(serde_json::to_string_pretty(&body)?)
        }
        "command_execution" => Some(lines([
            Some(&format!("$ {}", text(&payload["input"]))),
            payload["output"].as_str(),
        ])),
        "file_change" => {
            let additions = payload["additions"].as_u64();
            let deletions = payload["deletions"].as_u64();
            let counts = (additions.is_some() || deletions.is_some())
                .then(|| format!("+{} -{}", additions.unwrap_or(0), deletions.unwrap_or(0)));
            Some(lines([
                payload["fileName"].as_str(),
                counts.as_deref(),
                payload["diffStr"]
                    .as_str()
                    .or_else(|| payload["newStr"].as_str()),
            ]))
        }
        "web_search" | "file_search" => {
            let mut output = serde_json::Map::new();
            for key in ["pattern", "patterns", "results"] {
                if let Some(value) = payload.get(key) {
                    output.insert(key.to_owned(), value.clone());
                }
            }
            Some(serde_json::to_string_pretty(&output)?)
        }
        "checkpoint" => payload
            .get("files")
            .map(serde_json::to_string_pretty)
            .transpose()?,
        "notification" => Some(lines([
            payload["summary"].as_str(),
            payload["detail"].as_str(),
        ])),
        "subagent" => ["result", "progress", "prompt"]
            .iter()
            .find_map(|key| payload[*key].as_str().map(str::to_owned)),
        "compaction" => payload["summary"].as_str().map(str::to_owned),
        "fork" => Some(format!(
            "Forked to thread {}.",
            text(&payload["targetThreadId"])
        )),
        "error" => payload["failure"]["message"].as_str().map(str::to_owned),
        "proposed_plan" => payload["markdown"].as_str().map(str::to_owned),
        "todo_list" => {
            let mut rows: Vec<_> = payload["explanation"]
                .as_str()
                .map(str::to_owned)
                .into_iter()
                .collect();
            for step in payload["steps"].as_array().into_iter().flatten() {
                rows.push(format!(
                    "[{}] {}",
                    text(&step["status"]),
                    text(&step["text"])
                ));
            }
            Some(rows.join("\n"))
        }
        "user_input_request" => {
            let answer = &payload["questionAnswer"];
            let body =
                if answer.is_null() {
                    payload["questions"].clone()
                } else {
                    let mut body = json!({"answers":answer["answers"]});
                    let mut attachments = serde_json::Map::new();
                    for (question, values) in answer["attachmentsByQuestionId"]
                        .as_object()
                        .into_iter()
                        .flatten()
                    {
                        if let Some(values) = values.as_array().filter(|values| !values.is_empty())
                        {
                            let summaries: Vec<_> = values.iter().map(|value| {
                            json!({
                                "type":value["type"], "id":value["id"], "name":value["name"],
                                "mimeType":value["mimeType"], "sizeBytes":value["sizeBytes"],
                            })
                        }).collect();
                            attachments.insert(question.clone(), json!(summaries));
                        }
                    }
                    if !attachments.is_empty() {
                        body["attachmentsByQuestionId"] = json!(attachments);
                    }
                    body["questions"] = payload["questions"].clone();
                    body
                };
            Some(serde_json::to_string_pretty(&body)?)
        }
        "approval_request" => Some(lines([
            payload["prompt"]
                .as_str()
                .or_else(|| payload["requestKind"].as_str()),
            payload["reason"].as_str(),
        ])),
        "handoff" => Some(
            payload["summary"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    format!(
                        "{} handoff to {}",
                        text(&payload["strategy"]),
                        text(&payload["toProviderInstanceId"])
                    )
                }),
        ),
        "thread_created" => Some(format!(
            "Created thread {} with {} ({}).",
            text(&payload["targetThreadId"]),
            text(&payload["targetProviderInstanceId"]),
            text(&payload["targetModel"])
        )),
        "secret_request" => Some(format!(
            "Asked the user for {}: {}.",
            text(&payload["label"]),
            text(&payload["secretStatus"])
        )),
        "feedback_request" => Some(format!(
            "Asked the user to approve a {} report about {} for the T3 team: {}.",
            text(&payload["preview"]["kind"]),
            text(&payload["preview"]["subject"]),
            text(&payload["feedbackStatus"])
        )),
        "handoff_request" => {
            let to = payload["label"]
                .as_str()
                .map(|label| format!(" to {label}"))
                .unwrap_or_default();
            Some(format!(
                "Asked the user to move this thread{to}: {}.",
                text(&payload["handoffStatus"])
            ))
        }
        "link_request" => Some(if payload["linkStatus"] == "linked" {
            format!(
                "Linked {} ({}).",
                payload["linkedLabel"]
                    .as_str()
                    .or_else(|| payload["url"].as_str())
                    .unwrap_or("an environment"),
                text(&payload["linkedAccess"])
            )
        } else {
            format!(
                "Asked the user to link {}: {}.",
                payload["url"].as_str().unwrap_or("an environment"),
                text(&payload["linkStatus"])
            )
        }),
        "system_notice" | "run_interrupt_request" | "run_interrupt_result" => {
            payload["message"].as_str().map(str::to_owned)
        }
        _ => payload["text"].as_str().map(str::to_owned),
    };
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_surrogate_pairs_and_offsets_under_the_byte_limit() {
        let mut item = json!({"title":null});
        set_text_page(&mut item, Some("a\u{1f980}b"), 2, 2);
        assert_eq!(item["text"], "\u{1f980}");
        assert_eq!(item["nextTextOffset"], 3);
        let text = "\u{7a93}".repeat(20_000);
        fit_text_page(&mut item, Some(&text), 0, 20_000, 30_000);
        assert!(item.to_string().len() <= 30_000);
        assert!(item["nextTextOffset"].as_u64().unwrap() > 9_000);
    }

    #[test]
    fn renders_activity_bodies_from_todo_and_approval_items() {
        let todo =
            json!({"explanation":"Migration","steps":[{"status":"completed","text":"Build"}]});
        let approval = json!({"requestKind":"command_execution","reason":"Needs confirmation"});
        assert_eq!(
            activity_text("todo_list", &todo).unwrap().as_deref(),
            Some("Migration\n[completed] Build")
        );
        assert_eq!(
            activity_text("approval_request", &approval)
                .unwrap()
                .as_deref(),
            Some("command_execution\nNeeds confirmation")
        );
    }

    #[test]
    fn renders_request_activity_and_keeps_attachment_bodies_out_of_answers() {
        let questions = json!([{"id":"q","question":"Which file?"}]);
        let answer = json!({
            "questions": questions,
            "questionAnswer": {
                "answers":{"q":["Report"]},
                "attachmentsByQuestionId":{
                    "q":[{"type":"file","id":"file","name":"report.txt","mimeType":"text/plain",
                        "sizeBytes":5,"source":{"type":"pasted-text"}}],
                    "empty":[],
                },
            },
        });
        assert_eq!(
            activity_text("user_input_request", &json!({"questions":questions})).unwrap(),
            Some(serde_json::to_string_pretty(&questions).unwrap()),
        );
        let body = activity_text("user_input_request", &answer)
            .unwrap()
            .unwrap();
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            body,
            json!({
                "answers":{"q":["Report"]},
                "attachmentsByQuestionId":{
                    "q":[{"type":"file","id":"file","name":"report.txt","mimeType":"text/plain","sizeBytes":5}],
                },
                "questions":questions,
            })
        );
        for (kind, payload, expected) in [
            (
                "handoff",
                json!({"strategy":"fresh_context","toProviderInstanceId":"codex"}),
                "fresh_context handoff to codex",
            ),
            (
                "secret_request",
                json!({"label":"API key","secretStatus":"pending"}),
                "Asked the user for API key: pending.",
            ),
            (
                "feedback_request",
                json!({"preview":{"kind":"bug","subject":"a crash"},"feedbackStatus":"denied"}),
                "Asked the user to approve a bug report about a crash for the T3 team: denied.",
            ),
            (
                "handoff_request",
                json!({"label":"Laptop","handoffStatus":"pending"}),
                "Asked the user to move this thread to Laptop: pending.",
            ),
            (
                "link_request",
                json!({"linkStatus":"linked","linkedLabel":"Laptop","linkedAccess":"read"}),
                "Linked Laptop (read).",
            ),
        ] {
            assert_eq!(
                activity_text(kind, &payload).unwrap().as_deref(),
                Some(expected),
                "{kind}"
            );
        }
    }
}

pub(super) fn wait(dir: &Path, user: &McpPrincipal, args: &Value) -> Result<Value> {
    let id = args["threadId"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or("Missing thread id.")?;
    let requested = args["runId"].as_str();
    let deadline = std::time::Instant::now()
        + Duration::from_millis(n(args, "timeoutMs", 30000, 1, 45000)? as u64);
    let db =
        Connection::open_with_flags(dir.join("statev2.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut selected = requested.map(str::to_owned);
    let mut epoch = crate::provider_jobs::settled_epoch();
    loop {
        let tx = db.unchecked_transaction()?;
        if !tx.query_row("SELECT EXISTS(SELECT 1 FROM auth_sessions WHERE session_id=? AND revoked_at IS NULL AND julianday(expires_at)>julianday('now') AND EXISTS(SELECT 1 FROM json_each(scopes) WHERE value='orchestration:read'))",[&user.session_id],|r|r.get::<_,bool>(0))?{return Err("Access denied.".into())}
        if !tx.query_row("SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_threads WHERE thread_id=? AND deleted_at IS NULL)",[id],|r|r.get::<_,bool>(0))?{return Err(format!("Thread {id} was not found.").into())}
        let latest:Option<(String,String,String)>=tx.query_row("SELECT run_id,status,payload_json FROM orchestration_v2_projection_runs WHERE thread_id=? ORDER BY ordinal DESC LIMIT 1",[id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
        if selected.is_none() {
            selected = latest.as_ref().map(|x| x.0.clone())
        }
        let Some(run) = selected.as_deref() else {
            return Ok(json!({"threadId":id,"runId":null,"status":"idle","timedOut":false}));
        };
        let (status,raw):(String,String)=tx.query_row("SELECT status,payload_json FROM orchestration_v2_projection_runs WHERE thread_id=?1 AND run_id=?2",params![id,run],|r|Ok((r.get(0)?,r.get(1)?))).optional()?.ok_or_else(||format!("Run {run} was not found."))?;
        let value: Value = serde_json::from_str(&raw)?;
        let terminal = |status: &str| {
            matches!(
                status,
                "completed" | "failed" | "cancelled" | "interrupted" | "rolled_back"
            )
        };
        let mut settled = terminal(&status)
            && !(args["untilOutput"] == true
                && status == "completed"
                && !value["outputSchema"].is_null()
                && value.get("output").is_none());
        let mut result = json!({"threadId":id,"runId":run,"status":status,"timedOut":false});
        if let Some(output) = value["output"].get("value") {
            result["output"] = output.clone()
        }
        if settled && args["untilDelegatedWorkSettled"] == true {
            settled=!tx.query_row("SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runs WHERE thread_id=? AND status NOT IN ('completed','failed','cancelled','interrupted','rolled_back'))",[id],|r|r.get::<_,bool>(0))?;
            if settled && let Some((run, status, _)) = latest {
                result["resultRun"] = json!({"runId":run,"status":status});
            }
        }
        drop(tx);
        if settled {
            return Ok(result);
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            result["timedOut"] = true.into();
            return Ok(result);
        }
        crate::provider_jobs::wait_settled(&mut epoch, remaining.min(Duration::from_millis(100)));
    }
}
fn list(db: &Connection, env: &str, args: &Value) -> Result<Value> {
    let project = if args["allProjects"] == true {
        None
    } else {
        Some(args["projectId"].as_str().ok_or("Pass projectId, or allProjects: true for every project. This MCP client is not running inside a T3 thread.")?)
    };
    if let Some(id)=project && !db.query_row("SELECT EXISTS(SELECT 1 FROM projection_projects WHERE project_id=? AND deleted_at IS NULL)",[id],|r|r.get::<_,bool>(0))?{return Err(format!("Project {id} was not found.").into())}
    let mut query=db.prepare("SELECT thread_id FROM orchestration_v2_projection_threads WHERE deleted_at IS NULL AND archived_at IS NULL AND (?1 IS NULL OR project_id=?1) ORDER BY updated_at DESC,thread_id ASC")?;
    let mut rows = query.query([project])?;
    let mut selected = Vec::new();
    let limit = n(args, "limit", 20, 1, 100)? as usize;
    let cursor = n(args, "cursor", 0, 0, i64::MAX)? as usize;
    let mut total = 0;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let Some(mut v) = summary(db, env, &id, false)? else {
            continue;
        };
        if args["includeSubagents"] == false && v["relationshipToParent"] == "subagent"
            || ["settled", "snoozed"]
                .iter()
                .any(|k| args.get(*k).is_some_and(|a| a != &v[*k]))
            || args["titleContains"].as_str().is_some_and(|needle| {
                !v["title"]
                    .as_str()
                    .unwrap_or("")
                    .to_lowercase()
                    .contains(&needle.to_lowercase())
            })
            || args["statuses"]
                .as_array()
                .is_some_and(|a| !a.is_empty() && !a.contains(&v["status"]))
        {
            continue;
        }
        if total >= cursor && selected.len() < limit {
            v["itemCount"] = json!(crate::thread_history::visible(db, &id)?.len());
            selected.push(v)
        }
        total += 1;
    }
    Ok(
        json!({"projectId":project,"currentThreadId":null,"threads":selected,"nextCursor":(cursor.saturating_add(limit)<total).then(||cursor+limit),"total":total}),
    )
}
fn summary(db: &Connection, env: &str, id: &str, detail: bool) -> Result<Option<Value>> {
    let Some(raw)=db.query_row("SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?1 AND deleted_at IS NULL",[id],|r|r.get::<_,String>(0)).optional()? else{return Ok(None)};
    let t: Value = serde_json::from_str(&raw)?;
    let run = db
        .query_row(
            &format!(
                "SELECT latest.run_id,latest.status FROM orchestration_v2_projection_threads t
                 JOIN orchestration_v2_projection_runs latest ON latest.run_id={}
                 WHERE t.thread_id=?1",
                crate::serve::shell::latest::run_id()
            ),
            [id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?;
    let active = db
        .query_row(
            &format!(
                "SELECT run_id,status FROM orchestration_v2_projection_runs AS runs
                 WHERE thread_id=?1 AND status IN ('preparing','starting','running','waiting')
                   AND NOT {} ORDER BY ordinal DESC LIMIT 1",
                crate::serve::shell::latest::silent("runs")
            ),
            [id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?;
    let count:i64=db.query_row("SELECT COALESCE((SELECT item_count FROM orchestration_v2_projection_thread_item_counts WHERE thread_id=?1),0)",[id],|r|r.get(0))?;
    let settled = t["settledOverride"] == "settled";
    let snoozed = t["snoozedUntil"]
        .as_str()
        .and_then(|v| chrono::DateTime::parse_from_rfc3339(v).ok())
        .is_some_and(|d| {
            d.timestamp_millis()
                > chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now())
                    .timestamp_millis()
        });
    let link = hosted_link(env, id);
    let (status, tasks) = status_and_background_work(db, id, &t, run.as_ref(), active.as_ref())?;
    let blocked = match &active {
        Some((run, _)) => crate::serve::shell::latest::blocked_on_thread_wait(db, id, run)?,
        None => false,
    };
    let mut v = json!({"threadId":id,"projectId":t["projectId"],"title":t["title"],"link":link.as_str(),"createdBy":t["createdBy"],"creationSource":t["creationSource"],"status":status,"latestRunId":run.as_ref().map(|r|&r.0),"providerInstanceId":t["modelSelection"]["instanceId"],"model":t["modelSelection"]["model"],"runtimeMode":t["runtimeMode"],"interactionMode":t["interactionMode"],"linkedPullRequest":t["linkedPullRequest"],"pullRequests":[],"pullRequestCount":0,"openPullRequestCount":0,"settled":settled,"settledAt":if settled{&t["settledAt"]}else{&Value::Null},"snoozed":snoozed,"snoozedUntil":if snoozed{&t["snoozedUntil"]}else{&Value::Null},"pinned":!t["pinnedAt"].is_null(),"blockedOnThreadWait":blocked,"pendingBackgroundTasks":tasks,"parentThreadId":t["lineage"]["parentThreadId"],"relationshipToParent":t["lineage"]["relationshipToParent"],"itemCount":count,"createdAt":t["createdAt"],"updatedAt":t["updatedAt"]});
    if !t["delegatedFrom"].is_null() {
        v["delegatedFrom"] = t["delegatedFrom"].clone()
    }
    if detail {
        for k in [
            "titleRegeneration",
            "lastTitleRegeneration",
            "branch",
            "worktreePath",
        ] {
            v[k] = t[k].clone()
        }
        v["activeRunId"] = json!(active.map(|r| r.0));
        v["archived"] = (!t["archivedAt"].is_null()).into();
        v["runCount"] = db
            .query_row(
                "SELECT count(*) FROM orchestration_v2_projection_runs WHERE thread_id=?1",
                [id],
                |r| r.get::<_, i64>(0),
            )?
            .into();
        v["pendingRequestCount"]=db.query_row("SELECT count(*) FROM orchestration_v2_projection_runtime_requests WHERE thread_id=?1 AND status='pending'",[id],|r|r.get::<_,i64>(0))?.into();
    }
    Ok(Some(v))
}

/// Node's `threadStatus`: awaited background work keeps a thread `waiting` after its turn ends.
fn status_and_background_work(
    db: &Connection,
    id: &str,
    thread: &Value,
    latest: Option<&(String, String)>,
    activity: Option<&(String, String)>,
) -> Result<(String, Vec<Value>)> {
    let latest = latest.map_or("idle", |run| run.1.as_str());
    let mut tasks = crate::serve::shell::pending_work(
        db,
        &json!({"id":id,"status":latest,
            "activeRunId":activity.filter(|run| run.1 != "waiting").map(|run| &run.0),
            "activeProviderThreadId":thread["activeProviderThreadId"],
            "pullRequests":thread["pullRequests"]}),
    )
    .map_err(|error| error.to_string())?;
    for task in &mut tasks {
        if let Some(fields) = task.as_object_mut() {
            fields.remove("providerInstanceId");
        }
    }
    let held = tasks.iter().any(|task| {
        task["awaited"] == true
            || matches!(task["kind"].as_str(), Some("subagent" | "background_task"))
    });
    let status = match activity {
        Some(run) => run.1.as_str(),
        None if held && latest != "failed" => "waiting",
        None => latest,
    };
    Ok((status.to_owned(), tasks))
}

pub(super) fn hosted_link(env: &str, id: &str) -> String {
    const SEGMENT: &percent_encoding::AsciiSet =
        &percent_encoding::NON_ALPHANUMERIC.remove(b'-').remove(b'_');
    format!(
        "https://app.t3.codes/threads/{}/{}",
        percent_encoding::utf8_percent_encode(env, SEGMENT),
        percent_encoding::utf8_percent_encode(id, SEGMENT)
    )
}
