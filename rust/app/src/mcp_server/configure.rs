//! Node's `t3_thread_configure`: read a thread's model and modes, or switch its model.
use super::{
    access::{Failure, unavailable},
    link_origin,
};
use crate::serve::auth::McpPrincipal;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::{Value, json};
use std::path::Path;

/// ACP's synthetic permission-mode option, which Node treats as a mode whatever the probe lists.
const SESSION_MODE_OPTION: &str = "_t3/session-mode";

struct Thread {
    project: String,
    runtime: String,
    interaction: String,
    instance: String,
    archived: bool,
    selection: Value,
}

fn load(db: &Connection, id: &str) -> Result<Option<Thread>, Failure> {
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
    // Authentication already requires a running job; the thread must still be this provider's.
    if requested.is_some()
        && let (Some(id), Some(caller)) = (caller_id, &caller)
    {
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
    }
    let (runtime, interaction) = match &caller {
        Some(caller) => (caller.runtime.as_str(), caller.interaction.as_str()),
        None => (
            principal.runtime_mode_ceiling.as_str(),
            if principal.plan_only {
                "plan"
            } else {
                "default"
            },
        ),
    };
    let id = match args.get("threadId").filter(|value| !value.is_null()) {
        Some(value) => value
            .as_str()
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| invalid("Invalid threadId"))?,
        None => caller_id.ok_or_else(|| {
            (
                "target_required",
                "Pass threadId: this MCP client is not running inside a T3 thread.".to_owned(),
            )
        })?,
    };
    let Some(target) = load(&db, id)? else {
        let linked = principal.peer_link
            || !crate::environment_cli::enabled(dir)
            || link_origin::fencing(&db, principal)
                .map_err(|_| unavailable())?
                .is_some();
        let hint = if linked {
            ""
        } else {
            " Thread ids belong to one environment: for a thread on a linked one, find it with `t3_environment_links` and pass its `environmentId` to a tool that takes one."
        };
        return Err((
            "thread_not_found",
            format!("The thread was not found.{hint}"),
        ));
    };
    let Some(requested) = requested else {
        return Ok(json!({
            "threadId": id,
            "modelSelection": target.selection,
            "runtimeMode": target.runtime,
            "interactionMode": target.interaction,
        }));
    };
    let rank = |mode: &str| crate::provider_jobs::rank(mode).map_err(|_| unavailable());
    if caller_id != Some(id) {
        let above = if rank(&target.runtime)? > rank(runtime)? {
            Some("runtime_mode_escalation_denied")
        } else if interaction == "plan" && target.interaction != "plan" {
            Some("interaction_mode_escalation_denied")
        } else {
            None
        };
        if let Some(code) = above {
            return Err((
                code,
                format!(
                    "Thread \"{id}\" runs in {}/{}, above this caller's {runtime}/{interaction} limit. For linked calls, this limit is also capped by the link's approved access. This call does not create an approval request. Have the user act directly in the target thread through an authorized client.",
                    target.runtime, target.interaction
                ),
            ));
        }
        link_origin::assert_same_link(&db, principal, id).map_err(|refusal| {
            let refusal: Value = serde_json::from_str(&refusal).unwrap_or_default();
            match refusal["message"].as_str() {
                Some(message) => ("capability_denied", message.to_owned()),
                None => unavailable(),
            }
        })?;
    }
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
