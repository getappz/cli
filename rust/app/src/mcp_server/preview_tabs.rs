//! `t3_preview_list` and `t3_preview_close`, as `apps/server/src/mcp/toolkits/previewControls`.
use crate::serve::auth::{Authority, McpPrincipal};
use serde_json::{Value, json};

pub(super) const TOOLS: &[(&str, &str)] = &[
    // Node says `runtime:'server'` tabs can be automated; Rust's `preview_*` cannot drive any.
    (
        "t3_preview_list",
        "List this thread's preview panel tabs. `preview_*` tools cannot reach them, only tabs from `preview_open`, so never pass one of these `tabId`s to a `preview_*` tool.",
    ),
    (
        "t3_preview_close",
        "Close one preview panel tab this thread owns.",
    ),
];

const UNAVAILABLE: &str = "MCP credential does not grant the preview capability: browser preview tools are off for this thread. Do not retry them. To check a page, use a headless browser from the shell, such as Playwright, or curl. The user can turn on \"Agent browser access\" in Settings; it applies when the agent session next starts.";

pub(super) fn serves(name: &str) -> bool {
    TOOLS.iter().any(|(tool, _)| *tool == name)
}

pub(super) fn schema(name: &str) -> Value {
    if name == "t3_preview_close" {
        json!({"type":"object","properties":{"tabId":{"type":"string","minLength":1,"maxLength":128}},"required":["tabId"]})
    } else {
        json!({"type":"object","properties":{
            "cursor":{"type":"integer","minimum":0},
            "limit":{"type":"integer","exclusiveMinimum":0,"maximum":50},
        }})
    }
}

pub(super) fn call(
    authority: &Authority,
    principal: &McpPrincipal,
    tool: &str,
    args: &Value,
) -> Result<Value, String> {
    let refuse = |code: &str, message: &str| json!({"code":code,"message":message}).to_string();
    let invalid = || refuse("invalid_params", &format!("Invalid arguments for {tool}"));
    let thread = principal
        .thread_id
        .as_deref()
        .ok_or_else(|| refuse("capability_denied", "Access denied."))?;
    if !authority.agent_browser_access(thread)? {
        return Err(refuse("capability_denied", UNAVAILABLE));
    }
    let integer = |key: &str, default: u64| match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => value.as_u64().ok_or_else(invalid),
    };
    if tool == "t3_preview_close" {
        let tab = args["tabId"]
            .as_str()
            .map(str::trim)
            .filter(|tab| !tab.is_empty() && tab.encode_utf16().count() <= 128)
            .ok_or_else(invalid)?;
        if !principal
            .scopes
            .iter()
            .any(|s| s == "orchestration:operate")
        {
            return Err(refuse("capability_denied", super::READ_ONLY_ATTACHMENT));
        }
        // Refuses a run that is no longer active.
        crate::serve::scheduled_tasks::mcp::plan_caller(authority.dir(), &principal.session_id)?;
        authority.close_preview_tab(thread, tab);
        return Ok(json!({}));
    }
    let cursor = integer("cursor", 0)? as usize;
    let limit = match integer("limit", 20)? {
        0 => return Err(invalid()),
        limit => limit.min(50) as usize,
    };
    let mut result = authority.preview_tabs(thread);
    let sessions = result["sessions"]
        .as_array_mut()
        .ok_or("Preview tabs are unavailable.")?;
    let end = cursor.saturating_add(limit);
    let next = (end < sessions.len()).then_some(end);
    *sessions = std::mem::take(sessions)
        .into_iter()
        .skip(cursor)
        .take(limit)
        .collect();
    result["nextCursor"] = next.into();
    Ok(result)
}
