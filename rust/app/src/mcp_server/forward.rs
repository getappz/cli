//! Node's `PeerForwarding`: a thread tool that names a linked environment runs there. The caller
//! is checked here first; the linked environment then holds the call to the link's access,
//! narrowed to the caller's own modes, which every forwarded call carries.

use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::Path;

use crate::environment_cli::{PeerRefusal, enabled, peer_tool};
use crate::serve::auth::McpPrincipal;
use crate::serve::scheduled_tasks::mcp::{caller, limits};

/// The tools Node forwards whose local versions this server serves.
pub(crate) const FORWARDED: &[&str] = &[
    "t3_thread_list",
    "t3_thread_read",
    "t3_thread_wait",
    "t3_thread_launch",
    "t3_thread_send",
    "t3_thread_interrupt",
    "orchestrator_capabilities",
];
const RUNTIME_MODES: [&str; 4] = [
    "approval-required",
    "auto-accept-edits",
    "auto",
    "full-access",
];
// Match local waits: return before MCP client timeouts and T3 Connect's ~100 s idle drop.
const DEFAULT_WAIT_TIMEOUT_MS: u64 = 30_000;
const MAX_WAIT_TIMEOUT_MS: u64 = 45_000;
const SENDER_TITLE_MAX_LENGTH: usize = 200;
const LINKED_ENVIRONMENTS_OFF: &str = "Linked environments is off on this machine, so no tool can act on another machine. Leave out environmentId to work here; the user can turn it on in Settings → Labs.";
const READ_ONLY: &str =
    "This tool changes the environment, and this MCP client was approved for read-only access.";

fn fail((code, message): PeerRefusal) -> String {
    json!({"code":code,"message":message}).to_string()
}

fn rank(mode: &str) -> Option<usize> {
    RUNTIME_MODES.iter().position(|known| *known == mode)
}

/// The linked environment a call names, or `None` when it names none or this one.
pub(crate) fn target(dir: &Path, args: &Value) -> Result<Option<String>, String> {
    let Some(target) = args.get("environmentId").filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let target = target
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or("Invalid environmentId")?;
    let local = crate::environment_id::load(&dir.join("environment-id"))
        .map_err(|error| error.to_string())?;
    Ok((target != local).then(|| target.to_owned()))
}

/// Runs `tool` in the linked environment `environment` and returns its result.
pub(crate) fn call(
    dir: &Path,
    principal: &McpPrincipal,
    tool: &str,
    environment: &str,
    args: &Value,
) -> Result<Value, String> {
    if !enabled(dir) {
        return Err(fail(("capability_denied", LINKED_ENVIRONMENTS_OFF.into())));
    }
    let writes = matches!(
        tool,
        "t3_thread_launch" | "t3_thread_send" | "t3_thread_interrupt"
    );
    if writes
        && !principal
            .scopes
            .iter()
            .any(|scope| scope == "orchestration:operate")
    {
        return Err(fail(("capability_denied", READ_ONLY.into())));
    }
    let db =
        Connection::open_with_flags(dir.join("statev2.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|error| error.to_string())?;
    let parent = caller(&db, &principal.session_id)?;
    let (ceiling, plan) = limits(principal, parent.as_ref())?;
    let ceiling = if ceiling == "read-only" {
        "approval-required"
    } else {
        ceiling
    };
    if tool == "t3_thread_launch" {
        let requested = args["runtimeMode"]
            .as_str()
            .filter(|mode| *mode != "inherit")
            .unwrap_or(ceiling);
        if rank(requested) > rank(ceiling) {
            return Err(fail((
                "runtime_mode_escalation_denied",
                format!("Child runtime mode {requested} is broader than parent mode {ceiling}."),
            )));
        }
        if plan && args["interactionMode"] == "default" {
            return Err(fail((
                "interaction_mode_escalation_denied",
                "Child interaction mode default is broader than parent mode plan.".into(),
            )));
        }
    }
    // Work a link started never uses this environment's links: the peer would see this
    // environment's session instead of that link, and its fence could not hold.
    if let Some(origin) =
        super::link_origin::fencing(&db, principal).map_err(|error| error.to_string())?
    {
        return Err(fail((
            "capability_denied",
            format!(
                "This work was started from {} through a linked environment, so it cannot use this environment's links. A link paired with full access is not limited this way.",
                origin["label"].as_str().unwrap_or_default()
            ),
        )));
    }
    let mut args = args.clone();
    let fields = args.as_object_mut().ok_or("Invalid arguments")?;
    fields.remove("environmentId");
    // A pending upload lives here, so it cannot go with the call.
    if fields
        .get("attachments")
        .and_then(Value::as_array)
        .is_some_and(|list| !list.is_empty())
    {
        return Err(fail((
            "invalid_request",
            "A launch in a linked environment cannot carry attachments yet.".into(),
        )));
    }
    // Every caller here reaches the peer as the one link session, so a retry key is scoped
    // to its caller: two agents here never collide there, and one retrying gets its first result.
    if let Some(key) = fields.get("clientRequestId").and_then(Value::as_str) {
        let hash = Sha256::digest(format!("{}\n{key}", principal.session_id));
        fields.insert("clientRequestId".into(), format!("fwd:{hash:x}").into());
    }
    if tool == "t3_thread_wait" {
        let asked = fields
            .get("timeoutMs")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_WAIT_TIMEOUT_MS);
        fields.insert(
            "timeoutMs".into(),
            asked.clamp(1, MAX_WAIT_TIMEOUT_MS).into(),
        );
    }
    let sender = parent.as_ref().map(|parent| {
        let thread = parent["threadId"].as_str().unwrap_or_default();
        let title: String = db
            .query_row(
                "SELECT title FROM orchestration_v2_projection_threads WHERE thread_id=?1",
                [thread],
                |row| row.get(0),
            )
            .optional()
            .ok()
            .flatten()
            .unwrap_or_default();
        let local = crate::environment_id::load(&dir.join("environment-id")).unwrap_or_default();
        let title: String = title.chars().take(SENDER_TITLE_MAX_LENGTH).collect();
        [local.as_str(), thread, title.as_str()]
            .map(|part| utf8_percent_encode(part, ENCODE_URI_COMPONENT).to_string())
            .join("/")
    });
    let limit = format!("{ceiling}/{}", if plan { "plan" } else { "default" });
    let requested = fields
        .get("runtimeMode")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let forward = |args: &Value| {
        let within =
            |access: &str, label: &str| within_link_access(access, label, requested.as_deref());
        peer_tool(
            dir,
            environment,
            tool,
            args,
            &limit,
            sender.as_deref(),
            within,
        )
        .and_then(decode)
    };
    // Older peers page some cursorless reads forward; ask for the newest page, as a read here gets.
    let newest = tool == "t3_thread_read"
        && args.get("afterPosition").is_none_or(Value::is_null)
        && args.get("beforePosition").is_none_or(Value::is_null);
    if newest {
        let mut page = args.clone();
        page["beforePosition"] = 9_007_199_254_740_991_u64.into();
        match forward(&page) {
            Err(refusal) if refuses_before_position(&refusal) => {}
            done => return done.map_err(fail),
        }
    }
    forward(&args).map_err(fail)
}

/// The linked environment refuses a mode above the link's access too, but as "broader than
/// parent mode", which misleads when the caller here is broader.
fn within_link_access(
    access: &str,
    label: &str,
    requested: Option<&str>,
) -> Result<(), PeerRefusal> {
    let Some(requested) = requested.filter(|mode| rank(mode).is_some()) else {
        return Ok(());
    };
    if access == "read-only" || rank(requested) <= rank(access) {
        return Ok(());
    }
    Err((
        "runtime_mode_escalation_denied",
        format!(
            "Linked environment \"{label}\" was linked with {access} access, so work there cannot run in {requested}. Omit runtimeMode to run it at a mode up to {access}, or link it again with broader access."
        ),
    ))
}

/// Older peers reject `beforePosition` during parameter validation.
fn refuses_before_position((code, message): &PeerRefusal) -> bool {
    *code == "invalid_request"
        && message.starts_with("Invalid parameters for tool 't3_thread_read': Unknown argument")
        && message.contains("\"beforePosition\"")
}

/// The tool's answer there: its value, or its refusal with the peer's own code.
pub(crate) fn decode(result: Value) -> Result<Value, PeerRefusal> {
    let text: String = result["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| part["text"].as_str())
        .collect();
    if result["isError"] == true {
        let refused = serde_json::from_str::<Value>(&text)
            .ok()
            .filter(|v| v["code"].is_string() && v["message"].is_string());
        return Err(match refused {
            Some(refused) => (
                code(refused["code"].as_str().unwrap_or_default()),
                refused["message"].as_str().unwrap_or_default().to_owned(),
            ),
            None if text.is_empty() => (
                "orchestration_error",
                "The linked environment refused the call.".into(),
            ),
            None => ("orchestration_error", text),
        });
    }
    serde_json::from_str(&text).map_err(|_| {
        (
            "orchestration_error",
            "The linked environment's answer did not match this version. Update both environments."
                .into(),
        )
    })
}

/// A peer's failure code, kept when it is one this version knows.
pub(crate) fn code(code: &str) -> &'static str {
    const CODES: &[&str] = &[
        "invalid_request",
        "capability_denied",
        "orchestration_error",
        "thread_not_found",
        "project_not_found",
        "run_not_found",
        "no_active_run",
        "thread_not_interruptible",
        "runtime_mode_escalation_denied",
        "interaction_mode_escalation_denied",
        "task_not_found",
    ];
    CODES
        .iter()
        .copied()
        .find(|known| *known == code)
        .unwrap_or("orchestration_error")
}

/// `encodeURIComponent`: everything but `A-Z a-z 0-9 - _ . ! ~ * ' ( )`.
const ENCODE_URI_COMPONENT: &percent_encoding::AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_keeps_the_peers_code_and_an_answer_is_its_text() {
        let refused = json!({"isError":true,"content":[{"type":"text","text":"{\"code\":\"thread_not_found\",\"message\":\"Thread x not found.\"}"}]});
        assert_eq!(
            decode(refused).unwrap_err(),
            ("thread_not_found", "Thread x not found.".into())
        );
        let plain = json!({"isError":true,"content":[{"type":"text","text":"Access denied."}]});
        assert_eq!(
            decode(plain).unwrap_err(),
            ("orchestration_error", "Access denied.".into())
        );
        let answered = json!({"content":[{"type":"text","text":"{\"threadId\":\"t\"}"}]});
        assert_eq!(decode(answered).unwrap(), json!({"threadId":"t"}));
        assert_eq!(
            decode(json!({"content":[{"type":"text","text":"nope"}]}))
                .unwrap_err()
                .0,
            "orchestration_error"
        );
    }

    #[test]
    fn a_mode_above_the_links_access_is_refused_here() {
        assert!(within_link_access("auto", "Desk", Some("full-access")).is_err());
        assert!(within_link_access("auto", "Desk", Some("auto")).is_ok());
        assert!(within_link_access("read-only", "Desk", Some("full-access")).is_ok());
        assert!(within_link_access("auto", "Desk", Some("inherit")).is_ok());
        assert!(within_link_access("auto", "Desk", None).is_ok());
    }

    #[test]
    fn only_an_older_peers_cursor_refusal_is_retried_without_it() {
        let older = (
            "invalid_request",
            "Invalid parameters for tool 't3_thread_read': Unknown argument \"beforePosition\". Accepted arguments: threadId".to_owned(),
        );
        assert!(refuses_before_position(&older));
        assert!(!refuses_before_position(&(
            "invalid_request",
            "Thread not found.".into()
        )));
    }

    #[test]
    fn a_sender_part_is_encoded_as_encode_uri_component_does() {
        let encoded = utf8_percent_encode("Fix it (now)! é/x", ENCODE_URI_COMPONENT).to_string();
        assert_eq!(encoded, "Fix%20it%20(now)!%20%C3%A9%2Fx");
    }
}
