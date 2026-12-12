//! The `mcpApps.*` RPCs, as `apps/server/src/mcpApps/McpAppRequests.ts` serves them.
//!
//! Node answers `toolInfo`, `callTool` and `readResource` through the provider's live session.
//! This server keeps no such session between runs, so those three resolve the app the same way
//! and then report `session-stopped`, which is what Node reports for a stopped thread.

use super::{Connection, Path, Value, json};
use crate::sqlite_writer::SqliteWriter;
use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{OptionalExtension, params};
use std::{collections::HashSet, time::SystemTime};

const MODEL_CONTEXT_MAX_BYTES: usize = 16 * 1024;

fn error(thread_id: &str, reason: &str) -> Value {
    json!({"_tag":"McpAppRequestError","threadId":thread_id,"reason":reason})
}

fn text<'a>(payload: &'a Value, key: &str) -> Result<&'a str, Value> {
    payload[key]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or(Value::Null)
}

/// The app an item opened, and nothing for an item that is not one.
fn app_of(db: &Connection, thread: &str, item: &str) -> Result<Value, Value> {
    let failed = || error(thread, "request-failed");
    let payload: Option<String> = db
        .query_row(
            "SELECT payload_json FROM orchestration_v2_projection_turn_items
             WHERE turn_item_id=?1 AND thread_id=?2",
            params![item, thread],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| failed())?;
    let item: Value = payload
        .map(|raw| serde_json::from_str(&raw))
        .transpose()
        .map_err(|_| failed())?
        .unwrap_or(Value::Null);
    let not_an_app = || error(thread, "not-an-app");
    if item["type"] != "dynamic_tool" || item["providerThreadId"].is_null() {
        return Err(not_an_app());
    }
    let app = crate::serve::compact_tool_output(item["output"].clone(), None)
        .map(|compact| compact["t3McpApp"].clone())
        .filter(|app| !app.is_null())
        .ok_or_else(not_an_app)?;
    let (server, tool) = (
        app["server"].as_str().unwrap_or(""),
        app["tool"].as_str().unwrap_or(""),
    );
    let name = item["toolName"].as_str();
    (name == Some(&format!("{server}.{tool}")) || name == Some(&claude_tool_name(server, tool)))
        .then_some(app)
        .ok_or_else(not_an_app)
}

fn claude_name_part(name: &str) -> String {
    name.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

/// Claude Code's `mcp__<server>__<tool>`; a `claude.ai ` connector's `_` runs collapse and trim.
fn claude_tool_name(server: &str, tool: &str) -> String {
    let mut part = claude_name_part(server);
    if server.starts_with("claude.ai ") {
        let mut collapsed = String::new();
        for ch in part.chars() {
            if ch != '_' || !collapsed.ends_with('_') {
                collapsed.push(ch);
            }
        }
        part = collapsed.trim_matches('_').to_owned();
    }
    format!("mcp__{part}__{}", claude_name_part(tool))
}

/// Context belongs only to the app's thread and the forks beneath it.
fn descends_from(db: &Connection, thread: &str, ancestor: &str) -> Result<bool, Value> {
    let mut seen = HashSet::new();
    let mut current = Some(thread.to_owned());
    while let Some(id) = current {
        if id == ancestor {
            return Ok(true);
        }
        if !seen.insert(id.clone()) {
            break;
        }
        let lineage: Option<(Option<String>, Option<String>)> = db
            .query_row(
                "SELECT json_extract(payload_json,'$.lineage.relationshipToParent'),
                        json_extract(payload_json,'$.lineage.parentThreadId')
                 FROM orchestration_v2_projection_threads WHERE thread_id=?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|_| error(ancestor, "request-failed"))?;
        let Some((relationship, parent)) = lineage else {
            return Err(error(ancestor, "request-failed"));
        };
        current = parent.filter(|_| relationship.as_deref() == Some("fork"));
    }
    Ok(false)
}

fn model_context(payload: &Value) -> Result<String, &'static str> {
    let mut texts = Vec::new();
    for block in payload["content"].as_array().into_iter().flatten() {
        match (block["type"].as_str(), block["text"].as_str()) {
            (Some("text"), Some(text)) => texts.push(text.to_owned()),
            _ => return Err("unsupported-content"),
        }
    }
    if let Some(structured) = payload
        .get("structuredContent")
        .filter(|value| !value.is_null())
    {
        texts.push(serde_json::to_string(structured).map_err(|_| "request-failed")?);
    }
    Ok(texts.join("\n"))
}

fn update_model_context(dir: &Path, db: &Connection, payload: &Value) -> Result<Value, Value> {
    let (thread, item) = (text(payload, "threadId")?, text(payload, "itemId")?);
    let conversation = text(payload, "conversationThreadId")?;
    let app = app_of(db, thread, item)?;
    if !descends_from(db, conversation, thread)? {
        return Err(error(thread, "not-an-app"));
    }
    let context = model_context(payload).map_err(|reason| error(thread, reason))?;
    if context.len() > MODEL_CONTEXT_MAX_BYTES {
        return Err(error(thread, "request-failed"));
    }
    let (conversation, item) = (conversation.to_owned(), item.to_owned());
    let (server, tool) = (
        app["server"].as_str().unwrap_or_default().to_owned(),
        app["tool"].as_str().unwrap_or_default().to_owned(),
    );
    let at = DateTime::<Utc>::from(SystemTime::now()).to_rfc3339_opts(SecondsFormat::Millis, true);
    SqliteWriter::for_dir(dir)
        .and_then(|writer| {
            writer.write(move |tx| {
                // Empty text removes the app's context.
                if context.trim().is_empty() {
                    tx.execute(
                        "DELETE FROM mcp_app_model_context WHERE thread_id=?1 AND item_id=?2",
                        params![conversation, item],
                    )?;
                } else {
                    tx.execute(
                        "INSERT INTO mcp_app_model_context(thread_id,item_id,server,tool,text,updated_at)
                         VALUES(?1,?2,?3,?4,?5,?6)
                         ON CONFLICT(thread_id,item_id) DO UPDATE SET text=excluded.text,updated_at=excluded.updated_at",
                        params![conversation, item, server, tool, context, at],
                    )?;
                }
                Ok(())
            })
        })
        .map_err(|_| error(thread, "request-failed"))?;
    Ok(Value::Null)
}

/// `Err(Value::Null)` is a payload that does not decode.
pub(super) fn handle(dir: &Path, tag: &str, payload: &Value) -> Result<Value, Value> {
    let db = super::shell::open(dir)
        .map_err(|_| error(payload["threadId"].as_str().unwrap_or(""), "request-failed"))?;
    match tag {
        "mcpApps.updateModelContext" => update_model_context(dir, &db, payload),
        "mcpApps.toolInfo" | "mcpApps.callTool" | "mcpApps.readResource" => {
            let (thread, item) = (text(payload, "threadId")?, text(payload, "itemId")?);
            app_of(&db, thread, item)?;
            Err(error(thread, "session-stopped"))
        }
        _ => Err(Value::Null),
    }
}

#[cfg(test)]
#[path = "mcp_apps_tests.rs"]
mod tests;
