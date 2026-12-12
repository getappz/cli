//! Node's `t3_thread_configure` (read a thread's model and modes, or switch its model),
//! `t3_thread_update` (rename a thread) and `send_to_user`.
use super::{
    access::{Failure, unavailable},
    link_origin,
};
use crate::serve::auth::McpPrincipal;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::{Value, json};
use std::path::Path;

/// ACP's synthetic permission-mode option, which Node treats as a mode whatever the probe lists.
const SESSION_MODE_OPTION: &str = "_t3/session-mode";

/// What JavaScript's `encodeURIComponent` leaves alone.
const COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

pub(super) struct Thread {
    project: String,
    runtime: String,
    interaction: String,
    instance: String,
    archived: bool,
    selection: Value,
}

pub(super) fn load(db: &Connection, id: &str) -> Result<Option<Thread>, Failure> {
    db.query_row(
        "SELECT project_id,runtime_mode,interaction_mode,provider_instance_id,archived_at IS NOT NULL,
                json_extract(payload_json,'$.modelSelection')
         FROM orchestration_v2_projection_threads WHERE thread_id=?1 AND deleted_at IS NULL",
        [id],
        |row| {
            let selection: Option<String> = row.get(5)?;
            Ok(Thread {
                project: row.get(0)?,
                runtime: row.get(1)?,
                interaction: row.get(2)?,
                instance: row.get(3)?,
                archived: row.get(4)?,
                selection: selection
                    .and_then(|raw| serde_json::from_str(&raw).ok())
                    .unwrap_or(Value::Null),
            })
        },
    )
    .optional()
    .map_err(|_| unavailable())
}

/// Authentication already requires a running job; the thread must still be this provider's.
pub(super) fn owns_run(
    db: &Connection,
    principal: &McpPrincipal,
    caller: &Thread,
) -> Result<(), Failure> {
    let Some(id) = principal.thread_id.as_deref() else {
        return Ok(());
    };
    let owns: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM native_agent_mcp_sessions a
             JOIN native_provider_jobs j ON j.run_id=a.run_id AND j.thread_id=a.thread_id
             WHERE a.session_id=?1 AND a.thread_id=?2 AND j.state='running'
               AND json_extract(j.selection,'$.instanceId')=?3)",
            [&principal.session_id, id, &caller.instance],
            |row| row.get(0),
        )
        .map_err(|_| unavailable())?;
    if caller.archived || !owns {
        return Err((
            "parent_not_active",
            "The calling provider no longer owns an active thread run.".into(),
        ));
    }
    Ok(())
}

/// The runtime and interaction modes a caller may act within.
pub(super) fn limits<'a>(
    principal: &'a McpPrincipal,
    caller: Option<&'a Thread>,
) -> (&'a str, &'a str) {
    match caller {
        Some(caller) => (&caller.runtime, &caller.interaction),
        None => (
            &principal.runtime_mode_ceiling,
            if principal.plan_only {
                "plan"
            } else {
                "default"
            },
        ),
    }
}

/// The thread `threadId` names, or the calling one. `missing` is the tool's own not-found sentence.
pub(super) fn target<'a>(
    db: &Connection,
    dir: &Path,
    principal: &'a McpPrincipal,
    args: &'a Value,
    missing: impl FnOnce(&str) -> String,
) -> Result<(&'a str, Thread), Failure> {
    let id = match args.get("threadId").filter(|value| !value.is_null()) {
        Some(value) => value
            .as_str()
            .filter(|id| !id.trim().is_empty())
            .ok_or(("invalid_params", "Invalid threadId".to_owned()))?,
        None => principal.thread_id.as_deref().ok_or_else(|| {
            (
                "target_required",
                "Pass threadId: this MCP client is not running inside a T3 thread.".to_owned(),
            )
        })?,
    };
    if let Some(target) = load(db, id)? {
        return Ok((id, target));
    }
    let linked = principal.peer_link
        || !crate::environment_cli::enabled(dir)
        || link_origin::fencing(db, principal)
            .map_err(|_| unavailable())?
            .is_some();
    let hint = if linked {
        ""
    } else {
        " Thread ids belong to one environment: for a thread on a linked one, find it with `t3_environment_links` and pass its `environmentId` to a tool that takes one."
    };
    Err(("thread_not_found", format!("{}{hint}", missing(id))))
}

/// Another thread must run within the caller's modes and belong to the same link.
pub(super) fn assert_within(
    db: &Connection,
    principal: &McpPrincipal,
    id: &str,
    target: &Thread,
    (runtime, interaction): (&str, &str),
) -> Result<(), Failure> {
    if principal.thread_id.as_deref() == Some(id) {
        return Ok(());
    }
    let rank = |mode: &str| crate::provider_jobs::rank(mode).map_err(|_| unavailable());
    let code = if rank(&target.runtime)? > rank(runtime)? {
        "runtime_mode_escalation_denied"
    } else if interaction == "plan" && target.interaction != "plan" {
        "interaction_mode_escalation_denied"
    } else {
        return link_origin::assert_same_link(db, principal, id).map_err(|refusal| {
            let refusal: Value = serde_json::from_str(&refusal).unwrap_or_default();
            match refusal["message"].as_str() {
                Some(message) => ("capability_denied", message.to_owned()),
                None => unavailable(),
            }
        });
    };
    Err((
        code,
        format!(
            "Thread \"{id}\" runs in {}/{}, above this caller's {runtime}/{interaction} limit. For linked calls, this limit is also capped by the link's approved access. This call does not create an approval request. Have the user act directly in the target thread through an authorized client.",
            target.runtime, target.interaction
        ),
    ))
}

/// `t3_thread_update`.
pub(super) fn update(dir: &Path, principal: &McpPrincipal, args: &Value) -> Result<Value, Failure> {
    let invalid = |message: &str| ("invalid_params", message.to_owned());
    let object = args
        .as_object()
        .ok_or_else(|| invalid("Expected a tool argument object"))?;
    if let Some(unknown) = object.keys().find(|key| {
        !matches!(
            key.as_str(),
            "environmentId" | "threadId" | "action" | "title" | "clientRequestId"
        )
    }) {
        return Err(("invalid_params", format!("Unknown argument \"{unknown}\"")));
    }
    let action = args["action"]
        .as_str()
        .filter(|action| matches!(*action, "rename" | "regenerate_title"))
        .ok_or_else(|| invalid("Unknown action"))?;
    // Node bounds both strings in UTF-16 units, after trimming.
    let text = |field: &str, max: usize| match args.get(field).filter(|value| !value.is_null()) {
        None => Ok(None),
        Some(value) => value
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty() && text.encode_utf16().count() <= max)
            .map(Some)
            .ok_or_else(|| invalid(&format!("Invalid {field}"))),
    };
    let title = text("title", 512)?;
    let key = text("clientRequestId", 256)?;
    if (action == "rename") != title.is_some() {
        return Err(invalid(
            "rename requires title; regenerate_title does not accept one.",
        ));
    }
    if !principal
        .scopes
        .iter()
        .any(|s| s == "orchestration:operate")
    {
        return Err(("capability_denied", super::READ_ONLY_ATTACHMENT.into()));
    }
    let open = || {
        Connection::open_with_flags(dir.join("statev2.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|_| unavailable())
    };
    let db = open()?;
    let caller = match principal.thread_id.as_deref() {
        Some(id) => Some(load(&db, id)?.ok_or((
            "thread_not_found",
            "The calling thread was not found.".to_owned(),
        ))?),
        None => None,
    };
    if let Some(caller) = &caller {
        owns_run(&db, principal, caller)?;
    }
    let (id, target) = target(&db, dir, principal, args, |id| {
        format!("Thread {id} was not found.")
    })?;
    assert_within(
        &db,
        principal,
        id,
        &target,
        limits(principal, caller.as_ref()),
    )?;
    drop(db);
    let part = |value: &str| utf8_percent_encode(value, COMPONENT).to_string();
    let command_id = format!(
        "command:mcp:{}:thread-update:{}:{action}:{}",
        part(&principal.session_id),
        part(id),
        part(&key.map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_owned)),
    );
    let mut command = json!({"type":"thread.metadata.update","commandId":command_id,"threadId":id});
    match title {
        // Node keeps the first line that says something.
        Some(title) => {
            command["title"] = title
                .split(['\r', '\n', '\u{2028}', '\u{2029}'])
                .map(str::trim)
                .find(|line| !line.is_empty())
                .unwrap_or(title)
                .into();
        }
        None => command["regenerateTitle"] = true.into(),
    }
    let result = crate::provider_jobs::dispatch_browser_command(dir, &command, || true).map_err(
        |error| {
            (
                "orchestration_error",
                format!("Unable to {action} for thread {id}: {error}"),
            )
        },
    )?;
    let raw: String = open()?
        .query_row(
            "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?1",
            [id],
            |row| row.get(0),
        )
        .map_err(|_| unavailable())?;
    let thread: Value = serde_json::from_str(&raw).map_err(|_| unavailable())?;
    Ok(json!({
        "threadId": id,
        "action": action,
        "commandId": command_id,
        "sequence": result["sequence"],
        "title": thread["title"],
        "titleRegeneration": thread["titleRegeneration"],
        "linkedPullRequest": thread["linkedPullRequest"],
        "updatedAt": thread["updatedAt"],
    }))
}

/// `send_to_user`. Nothing is stored here: clients show the message from the provider's tool call.
pub(super) fn send_to_user(
    dir: &Path,
    principal: &McpPrincipal,
    args: &Value,
) -> Result<Value, Failure> {
    let message = args["message"]
        .as_str()
        .filter(|text| (1..=4000).contains(&text.encode_utf16().count()))
        .ok_or(("invalid_params", "Invalid message".to_owned()))?;
    if !principal
        .scopes
        .iter()
        .any(|s| s == "orchestration:operate")
    {
        return Err(("capability_denied", super::READ_ONLY_ATTACHMENT.into()));
    }
    let db =
        Connection::open_with_flags(dir.join("statev2.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|_| unavailable())?;
    let id = principal.thread_id.as_deref().unwrap_or_default();
    let caller = load(&db, id)?.ok_or((
        "thread_not_found",
        "The calling thread was not found.".to_owned(),
    ))?;
    owns_run(&db, principal, &caller)?;
    Ok(json!({"sentMessage": message, "message": "Shown to the user. Don't repeat it."}))
}

pub(super) fn call(dir: &Path, principal: &McpPrincipal, args: &Value) -> Result<Value, Failure> {
    let invalid = |message: &str| ("invalid_params", message.to_owned());
    let object = args
        .as_object()
        .ok_or_else(|| invalid("Expected a tool argument object"))?;
    if let Some(unknown) = object.keys().find(|key| {
        !matches!(
            key.as_str(),
            "environmentId" | "threadId" | "modelSelection"
        )
    }) {
        return Err(("invalid_params", format!("Unknown argument \"{unknown}\"")));
    }
    let requested = args.get("modelSelection").filter(|value| !value.is_null());
    if requested.is_some_and(|selection| {
        !selection["instanceId"].is_string() || !selection["model"].is_string()
    }) {
        return Err(invalid("Invalid modelSelection"));
    }
    if requested.is_some()
        && !principal
            .scopes
            .iter()
            .any(|s| s == "orchestration:operate")
    {
        return Err(("capability_denied", super::READ_ONLY_ATTACHMENT.into()));
    }
    let db =
        Connection::open_with_flags(dir.join("statev2.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|_| unavailable())?;
    let caller_id = principal.thread_id.as_deref();
    let caller = match caller_id {
        Some(id) => Some(load(&db, id)?.ok_or((
            "thread_not_found",
            "The calling thread was not found.".to_owned(),
        ))?),
        None => None,
    };
    if requested.is_some()
        && let Some(caller) = &caller
    {
        owns_run(&db, principal, caller)?;
    }
    let (runtime, interaction) = limits(principal, caller.as_ref());
    let (id, target) = target(&db, dir, principal, args, |_| {
        "The thread was not found.".to_owned()
    })?;
    let Some(requested) = requested else {
        return Ok(json!({
            "threadId": id,
            "modelSelection": target.selection,
            "runtimeMode": target.runtime,
            "interactionMode": target.interaction,
        }));
    };
    assert_within(&db, principal, id, &target, (runtime, interaction))?;
    let instance = requested["instanceId"].as_str().unwrap_or_default();
    if runtime != "full-access" {
        let held = |option: &Value| {
            target.instance == instance
                && target.selection["options"]
                    .as_array()
                    .is_some_and(|held| held.contains(option))
        };
        if requested["options"].as_array().is_some_and(|picked| {
            picked
                .iter()
                .any(|option| option["id"] == SESSION_MODE_OPTION && !held(option))
        }) {
            return Err((
                "runtime_mode_escalation_denied",
                format!(
                    "Option {SESSION_MODE_OPTION} sets the agent's own mode, which T3 cannot hold to {runtime}. Only a full-access caller may set it; leave it out."
                ),
            ));
        }
    }
    let settings = crate::provider_jobs::settings(dir).map_err(|_| unavailable())?;
    if settings["projectSettingsOverrides"][&target.project]["providerInstances"][instance]["enabled"]
        == false
    {
        return Err((
            "invalid_request",
            format!(
                "Provider instance \"{instance}\" is disabled for project {}.",
                target.project
            ),
        ));
    }
    drop(db);
    let kind = if target.instance == instance {
        "thread.model-selection.set"
    } else {
        "provider.switch"
    };
    let command = json!({
        "type": kind,
        "commandId": format!("mcp:{}", uuid::Uuid::new_v4()),
        "threadId": id,
        "modelSelection": requested,
    });
    let result = crate::provider_jobs::dispatch_browser_command(dir, &command, || true).map_err(
        |error| {
            let message = error.to_string();
            if message.contains("has an active turn") {
                ("invalid_request", message)
            } else {
                ("orchestration_error", message)
            }
        },
    )?;
    Ok(json!({"sequence": result["sequence"]}))
}
