//! ACP Registry agent management, as Node's `ws.acpRegistry.*` handlers and the driver's
//! `acpSessionManagement`: `server.listAcpRegistrySessions`, `server.deleteAcpRegistrySession`,
//! `server.listAcpRegistryProviders`, `server.setAcpRegistryProvider`,
//! `server.disableAcpRegistryProvider` and `server.logoutAcpRegistry`. Each call starts the
//! instance's agent, as Node's management runtime does, and stops it when done.
use super::{Reply, error};
use crate::provider_run::{AcpAgent, acp::Failure};
use regex::Regex;
use rusqlite::OptionalExtension;
use serde_json::{Map, Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

const MAX_LISTED_SESSIONS: usize = 256;
const MAX_CONTINUATIONS: usize = 16;
const CONTINUATION_TTL: Duration = Duration::from_secs(10 * 60);
const CONTINUATION_PREFIX: &str = "t3-sessions-";
const CURSOR_MAX: usize = 65_536;
const LEGACY_CURSOR_MAX: usize = 2_048;

pub(crate) static AUTHENTICATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:authenticat(?:e|ed|es|ing|ion)|credentials?|log(?:[\s-]+)?in)\b")
        .unwrap()
});

struct Continuation {
    instance: String,
    cwd: PathBuf,
    listed: Value,
    expires: Instant,
}

/// The rest of an agent page longer than one list result, behind a short-lived cursor, as
/// Node's `AcpRegistrySessionPages`.
static CONTINUATIONS: LazyLock<Mutex<Vec<(String, Continuation)>>> =
    LazyLock::new(Default::default);

#[derive(Clone, Copy, PartialEq)]
enum Operation {
    List,
    Delete,
    ProvidersList,
    ProvidersSet,
    ProvidersDisable,
    Logout,
    Import,
}

impl Operation {
    fn unsupported(self) -> Value {
        match self {
            Self::List => error(
                "session_list_unsupported",
                "The ACP agent does not advertise session listing.",
            ),
            Self::Delete => error(
                "session_delete_unsupported",
                "The ACP agent does not advertise session deletion.",
            ),
            Self::ProvidersList | Self::ProvidersSet | Self::ProvidersDisable => error(
                "providers_unsupported",
                "The ACP agent does not advertise provider configuration.",
            ),
            Self::Logout => error("logout_unsupported", "The ACP agent does not advertise logout."),
            Self::Import => error(
                "session_resume_unsupported",
                "The ACP agent cannot load or resume native sessions.",
            ),
        }
    }

    fn timed_out(self) -> Value {
        match self {
            Self::List => error("probe_failed", "The ACP session list request timed out."),
            Self::Delete => error(
                "session_delete_failed",
                "The ACP session delete request timed out.",
            ),
            Self::ProvidersList => error(
                "providers_list_failed",
                "The ACP provider list request timed out.",
            ),
            Self::ProvidersSet => error(
                "provider_configuration_failed",
                "The ACP provider configuration request timed out.",
            ),
            Self::ProvidersDisable => error(
                "provider_configuration_failed",
                "The ACP provider disable request timed out.",
            ),
            Self::Logout => error("probe_failed", "The ACP logout request timed out."),
            Self::Import => import_failed(),
        }
    }

    /// Node's `managementFailure`.
    fn failure(self, failure: Failure) -> Value {
        let detail = match failure {
            Failure::Error(error) if error["code"] == -32601 => return self.unsupported(),
            Failure::Error(error) if error["code"] == -32000 => return authentication(),
            Failure::Error(error) => error["message"].as_str().unwrap_or_default().to_owned(),
            Failure::TimedOut => return self.timed_out(),
            Failure::Closed => "The ACP agent closed its connection.".to_owned(),
            Failure::Stopped(reason) => reason,
        };
        if AUTHENTICATION.is_match(&detail) {
            return authentication();
        }
        match self {
            Self::Delete => error("session_delete_failed", "Could not delete the ACP session."),
            Self::ProvidersList => error("providers_list_failed", "Could not list ACP providers."),
            Self::ProvidersSet | Self::ProvidersDisable => error(
                "provider_configuration_failed",
                "Could not update the ACP provider configuration.",
            ),
            Self::Import => import_failed(),
            Self::List | Self::Logout => error(
                "probe_failed",
                "The ACP agent could not create a test session.",
            ),
        }
    }
}

fn import_failed() -> Value {
    error("session_import_failed", "Could not import the ACP session history.")
}

fn authentication() -> Value {
    error(
        "authentication_failed",
        "The ACP agent could not complete authentication.",
    )
}

fn trimmed(value: &Value, max: usize) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty() && value.len() <= max)
}

fn instance_id(payload: &Value) -> Option<&str> {
    payload["instanceId"]
        .as_str()
        .filter(|id| crate::provider_jobs::valid_instance_id(id))
}

/// Node's `AcpRegistrySessions.project`.
fn project(dir: &Path, payload: &Value) -> Result<PathBuf, Value> {
    let id = trimmed(&payload["projectId"], usize::MAX).ok_or(Value::Null)?;
    let root: Option<String> = crate::serve::shell::open(dir)
        .ok()
        .and_then(|db| {
            db.query_row(
                "SELECT workspace_root FROM projection_projects WHERE project_id=?1 AND deleted_at IS NULL",
                [id],
                |row| row.get(0),
            )
            .optional()
            .ok()
        })
        .flatten();
    root.map(PathBuf::from).ok_or_else(|| {
        error("project_not_found", format!("Project {id} was not found."))
    })
}

/// Node's `AcpRegistrySessions.sessionManager` plus the management runtime's agent start.
fn start(
    dir: &Path,
    instance: &str,
    cwd: &Path,
    operation: Operation,
    active: &impl Fn() -> bool,
) -> Result<AcpAgent, Value> {
    let settings = crate::serve::rpc_config::get_settings(dir);
    let entry = &settings["providerInstances"][instance];
    if !entry.is_object() {
        return Err(error(
            "instance_not_found",
            format!("Provider instance {instance} was not found."),
        ));
    }
    if entry["driver"] != "acpRegistry" {
        return Err(error(
            "session_list_unsupported",
            format!("Provider instance {instance} does not expose ACP session management."),
        ));
    }
    let (executable, environment, options) = crate::provider_jobs::acp_launch(dir, instance)
        .map_err(|cause| error("probe_failed", cause.to_string()))?;
    AcpAgent::start(&options, &executable, &environment, cwd, active)
        .map_err(|failure| operation.failure(failure))
}

/// The thread a native session was imported into, as Node's `findOwner` or else the derived
/// `importedThreadId`.
struct Imported {
    thread: String,
    /// Node's `isNativeHistoryPending`.
    pending: bool,
    /// Found through `findOwner`, not only by the derived id.
    owned: bool,
    project: String,
}

fn imported(dir: &Path, instance: &str, session: &str) -> Result<Option<Imported>, Value> {
    let failed = || {
        error(
            "session_import_failed",
            "Could not inspect existing imported ACP sessions.",
        )
    };
    let db = crate::serve::shell::open(dir).map_err(|_| failed())?;
    let owner: Option<String> = db
        .query_row(
            "SELECT provider.thread_id
             FROM orchestration_v2_projection_provider_threads AS provider
             JOIN orchestration_v2_projection_threads AS thread ON thread.thread_id = provider.thread_id
             WHERE json_extract(provider.payload_json,'$.driver') = 'acpRegistry'
               AND json_extract(provider.payload_json,'$.providerInstanceId') = ?1
               AND json_extract(provider.payload_json,'$.nativeThreadRef.nativeId') = ?2
               AND thread.deleted_at IS NULL
             ORDER BY thread.updated_at DESC LIMIT 1",
            [instance, session],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| failed())?;
    let owned = owner.is_some();
    let thread = owner.unwrap_or_else(|| imported_thread_id(instance, session));
    let Some(pending) =
        crate::provider_jobs::native_history_pending(&db, &thread).map_err(|_| failed())?
    else {
        return Ok(None);
    };
    let project = db
        .query_row(
            "SELECT project_id FROM orchestration_v2_projection_threads WHERE thread_id=?1",
            [&thread],
            |row| row.get(0),
        )
        .map_err(|_| failed())?;
    Ok(Some(Imported { thread, pending, owned, project }))
}

/// Node's `IdAllocator.deriveThreadFromProviderThread` for an ACP Registry instance.
fn imported_thread_id(instance: &str, session: &str) -> String {
    let part = |value: &str| {
        percent_encoding::utf8_percent_encode(value, COMPONENT).to_string()
    };
    format!(
        "thread:provider:acpRegistry:provider-instance:{}:native-thread:{}",
        part(instance),
        part(session)
    )
}

/// The characters `encodeURIComponent` escapes.
const COMPONENT: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

pub(crate) fn opaque(value: &Value, max: usize) -> Option<&str> {
    value
        .as_str()
        .filter(|value| !value.is_empty() && value.trim() == *value && value.len() <= max)
}

fn path(value: &Value, max: usize) -> Option<&str> {
    value
        .as_str()
        .filter(|value| value.len() <= max && !value.trim().is_empty())
}

/// Node's `boundedText`, null when nothing is left.
pub(crate) fn text(value: &Value, max: usize) -> Value {
    value.as_str().map_or(Value::Null, |text| {
        let text: String = text.trim().chars().take(max).collect();
        if text.is_empty() { Value::Null } else { text.into() }
    })
}

/// `server.listAcpRegistrySessions`.
pub(in crate::serve) fn list_sessions(dir: &Path, payload: &Value, active: &impl Fn() -> bool) -> Reply {
    let instance = instance_id(payload).ok_or(Value::Null)?;
    let cursor = match payload.get("cursor") {
        None => None,
        Some(cursor) => Some(
            cursor
                .as_str()
                .filter(|cursor| cursor.len() <= CURSOR_MAX)
                .ok_or(Value::Null)?,
        ),
    };
    let cwd = project(dir, payload)?;
    let stored = cursor.and_then(|cursor| {
        let continuations = CONTINUATIONS.lock().unwrap_or_else(|e| e.into_inner());
        // Only membership marks a continuation: agent cursors are opaque and may look like ours.
        let (_, entry) = continuations
            .iter()
            .find(|(token, entry)| token == cursor && entry.instance == instance)?;
        Some((entry.cwd.clone(), entry.expires, entry.listed.clone()))
    });
    let mut listed = match stored {
        Some((stored_cwd, expires, _)) if stored_cwd != cwd || expires <= Instant::now() => {
            return Err(error(
                "probe_failed",
                "The ACP session list expired. List sessions again.",
            ));
        }
        Some((_, _, listed)) => listed,
        None => fetch_sessions(dir, instance, &cwd, cursor, active)?,
    };
    let sessions = listed["sessions"].as_array_mut().map(std::mem::take).unwrap_or_default();
    if sessions.len() <= MAX_LISTED_SESSIONS {
        listed["sessions"] = sessions.into();
        annotate(dir, instance, &mut listed)?;
        return Ok(listed);
    }
    let token = format!("{CONTINUATION_PREFIX}{}", uuid::Uuid::new_v4());
    let (head, rest) = sessions.split_at(MAX_LISTED_SESSIONS);
    let mut remaining = listed.clone();
    remaining["sessions"] = rest.into();
    {
        let mut continuations = CONTINUATIONS.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        continuations.retain(|(_, entry)| entry.expires > now);
        let excess = (continuations.len() + 1).saturating_sub(MAX_CONTINUATIONS);
        continuations.drain(..excess);
        continuations.push((
            token.clone(),
            Continuation {
                instance: instance.to_owned(),
                cwd,
                listed: remaining,
                expires: now + CONTINUATION_TTL,
            },
        ));
    }
    if let Some(object) = listed.as_object_mut() {
        object.remove("longNextCursor");
    }
    listed["sessions"] = head.into();
    listed["nextCursor"] = token.into();
    annotate(dir, instance, &mut listed)?;
    Ok(listed)
}

/// Node's `listAcpRegistrySessions` probe: one agent page, bounded like Node.
fn fetch_sessions(
    dir: &Path,
    instance: &str,
    cwd: &Path,
    cursor: Option<&str>,
    active: &impl Fn() -> bool,
) -> Result<Value, Value> {
    let operation = Operation::List;
    let mut agent = start(dir, instance, cwd, operation, active)?;
    if !agent.supports("/sessionCapabilities/list") {
        return Err(operation.unsupported());
    }
    let mut params = json!({"cwd":cwd});
    if let Some(cursor) = cursor {
        params["cursor"] = cursor.into();
    }
    let answer = agent
        .call("session/list", params, active)
        .map_err(|failure| operation.failure(failure))?;
    let next = match &answer["nextCursor"] {
        Value::String(next) if next.len() > CURSOR_MAX => {
            return Err(error(
                "probe_failed",
                "The ACP agent returned a session page cursor that is too long.",
            ));
        }
        Value::String(next) => Some(next.clone()),
        _ => None,
    };
    let sessions: Vec<Value> = answer["sessions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|session| {
            let id = opaque(&session["sessionId"], 1_024)?;
            let cwd = path(&session["cwd"], 4_096)?;
            let directories: Vec<&str> = session["additionalDirectories"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|directory| path(directory, 4_096))
                .take(32)
                .collect();
            Some(json!({
                "sessionId":id,
                "cwd":cwd,
                "additionalDirectories":directories,
                "title":text(&session["title"], 1_024),
                "updatedAt":text(&session["updatedAt"], 128),
                "importedThreadId":null,
            }))
        })
        .collect();
    let capabilities = &agent.initialized["agentCapabilities"];
    let mut result = json!({
        "sessions":sessions,
        "nextCursor":null,
        "canLoad":capabilities["loadSession"] == true,
        "canResume":agent.supports("/sessionCapabilities/resume"),
        "canDelete":agent.supports("/sessionCapabilities/delete"),
    });
    match next {
        Some(next) if next.len() > LEGACY_CURSOR_MAX => result["longNextCursor"] = next.into(),
        Some(next) => result["nextCursor"] = next.into(),
        None => {}
    }
    Ok(result)
}

/// Marks sessions already imported into a T3 thread, as Node's `listAcpRegistrySessions`.
fn annotate(dir: &Path, instance: &str, listed: &mut Value) -> Result<(), Value> {
    for session in listed["sessions"].as_array_mut().into_iter().flatten() {
        let id = session["sessionId"].as_str().unwrap_or_default().to_owned();
        if let Some(Imported { thread, pending, .. }) = imported(dir, instance, &id)? {
            session["importedThreadId"] = thread.into();
            if pending {
                session["nativeHistoryPending"] = true.into();
            }
        }
    }
    Ok(())
}

/// `server.deleteAcpRegistrySession`.
pub(in crate::serve) fn delete_session(dir: &Path, payload: &Value, active: &impl Fn() -> bool) -> Reply {
    let instance = instance_id(payload).ok_or(Value::Null)?;
    let session = trimmed(&payload["sessionId"], 1_024).ok_or(Value::Null)?;
    let cwd = project(dir, payload)?;
    let operation = Operation::Delete;
    let mut agent = start(dir, instance, &cwd, operation, active)?;
    if !agent.supports("/sessionCapabilities/delete") {
        return Err(operation.unsupported());
    }
    let mapping = imported(dir, instance, session).map_err(|_| {
        error(
            "session_delete_failed",
            "Could not inspect the imported ACP session mapping.",
        )
    })?;
    if mapping.is_some() {
        return Err(error(
            "session_delete_failed",
            "Delete the imported T3 thread before deleting its native ACP session.",
        ));
    }
    agent
        .call("session/delete", json!({"sessionId":session}), active)
        .map_err(|failure| operation.failure(failure))?;
    drop(agent);
    let mut continuations = CONTINUATIONS.lock().unwrap_or_else(|e| e.into_inner());
    for (_, entry) in continuations.iter_mut().filter(|(_, entry)| entry.instance == instance) {
        if let Some(sessions) = entry.listed["sessions"].as_array_mut() {
            sessions.retain(|listed| listed["sessionId"] != session);
        }
    }
    Ok(json!({"deleted":true}))
}

/// Node's `withSessionMutation` around an import, so two imports of one session cannot both
/// create a thread.
static IMPORTS: Mutex<()> = Mutex::new(());

/// The instance's default model, else its first, else `default`, as Node picks an import's model.
fn default_model(dir: &Path, instance: &str) -> String {
    let mut providers = crate::provider_jobs::catalog(dir, "");
    crate::provider_status::overlay(dir, &mut providers);
    let models = providers
        .iter()
        .find(|provider| provider["instanceId"] == instance)
        .and_then(|provider| provider["models"].as_array());
    models
        .and_then(|models| models.iter().find(|model| model["isDefault"] == true).or(models.first()))
        .and_then(|model| model["slug"].as_str())
        .unwrap_or("default")
        .to_owned()
}

/// `server.importAcpRegistrySession`, as Node's `AcpRegistrySessions.importSession`.
pub(in crate::serve) fn import_session(dir: &Path, payload: &Value, active: &impl Fn() -> bool) -> Reply {
    let instance = instance_id(payload).ok_or(Value::Null)?;
    let session = trimmed(&payload["sessionId"], 1_024).ok_or(Value::Null)?;
    let optional = |key: &str, max: usize| match payload.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => trimmed(value, max).map(Some).ok_or(Value::Null),
    };
    let title = optional("title", 1_024)?;
    let updated_at = optional("updatedAt", 128)?;
    let project_id = trimmed(&payload["projectId"], usize::MAX).ok_or(Value::Null)?;
    let cwd = project(dir, payload)?;
    let operation = Operation::Import;
    let mut agent = start(dir, instance, &cwd, operation, active)?;
    if agent.initialized["agentCapabilities"]["loadSession"] != true
        && !agent.supports("/sessionCapabilities/resume")
    {
        return Err(operation.unsupported());
    }
    let _serialized = IMPORTS.lock().unwrap_or_else(|e| e.into_inner());
    let thread = match imported(dir, instance, session)? {
        // A derived id alone does not verify the native session binding for a cross-project repair.
        Some(found) if !found.pending || (!found.owned && found.project != project_id) => {
            return Ok(json!({"threadId":found.thread,"imported":false}));
        }
        Some(found) => found.thread,
        None => crate::provider_jobs::create_imported_thread(
            dir, project_id, instance, session, title, updated_at, &default_model(dir, instance),
        )
        .map_err(|_| {
            error(
                "session_import_failed",
                "Could not create a T3 thread for the ACP session.",
            )
        })?,
    };
    let failed = || {
        let mut failed = import_failed();
        failed["threadId"] = thread.clone().into();
        failed
    };
    let history = agent.load_history(session, &cwd, active).map_err(|_| failed())?;
    drop(agent);
    crate::provider_jobs::write_native_history(dir, &thread, history).map_err(|_| failed())?;
    Ok(json!({"threadId":thread,"imported":true}))
}

/// Node's `listAcpRegistryProviders`; set and disable list first and fail as this list does.
fn providers(agent: &mut AcpAgent, active: &impl Fn() -> bool) -> Reply {
    let operation = Operation::ProvidersList;
    if !agent.supports("/providers") {
        return Err(operation.unsupported());
    }
    let answer = agent
        .call("providers/list", json!({}), active)
        .map_err(|failure| operation.failure(failure))?;
    let providers: Vec<Value> = answer["providers"]
        .as_array()
        .into_iter()
        .flatten()
        .take(64)
        .filter_map(|provider| {
            let id = opaque(&provider["providerId"], 256)?;
            let supported: Vec<&str> = provider["supported"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|protocol| opaque(protocol, 64))
                .take(16)
                .collect();
            let current = &provider["current"];
            let current = match (opaque(&current["apiType"], 64), web_url(&current["baseUrl"])) {
                (Some(api), Some(url)) => json!({"apiType":api,"baseUrl":url}),
                _ => Value::Null,
            };
            Some(json!({
                "providerId":id,
                "supported":supported,
                "required":provider["required"] == true,
                "current":current,
            }))
        })
        .collect();
    Ok(json!({"providers":providers}))
}

/// Node's `normalizeAcpRegistryWebUrl`.
pub(crate) fn web_url(value: &Value) -> Option<String> {
    let value = value.as_str().filter(|value| value.len() <= 2_048)?;
    let url = url::Url::parse(value).ok()?;
    matches!(url.scheme(), "http" | "https").then(|| url.to_string())
}

/// `server.listAcpRegistryProviders`.
pub(in crate::serve) fn list_providers(dir: &Path, payload: &Value, active: &impl Fn() -> bool) -> Reply {
    let instance = instance_id(payload).ok_or(Value::Null)?;
    let cwd = project(dir, payload)?;
    let operation = Operation::ProvidersList;
    let mut agent = start(dir, instance, &cwd, operation, active)?;
    providers(&mut agent, active)
}

/// `server.setAcpRegistryProvider` and `server.disableAcpRegistryProvider`; `stop_sessions`
/// ends the instance's live sessions first, as Node's `closeInstance`.
pub(in crate::serve) fn configure_provider(
    dir: &Path,
    payload: &Value,
    disable: bool,
    stop_sessions: impl FnOnce() -> bool,
    active: &impl Fn() -> bool,
) -> Reply {
    let instance = instance_id(payload).ok_or(Value::Null)?;
    let provider_id = trimmed(&payload["providerId"], 256).ok_or(Value::Null)?;
    let mut request = json!({"providerId":provider_id});
    if !disable {
        let api_type = trimmed(&payload["apiType"], 64).ok_or(Value::Null)?;
        let base_url = payload["baseUrl"].as_str().ok_or(Value::Null)?;
        web_url(&payload["baseUrl"]).ok_or(Value::Null)?;
        request["apiType"] = api_type.into();
        request["baseUrl"] = base_url.into();
        if let Some(headers) = payload.get("headers") {
            let headers = headers.as_object().ok_or(Value::Null)?;
            let mut valid = Map::new();
            for (name, value) in headers {
                let name = name.trim();
                let value = value.as_str().filter(|value| value.len() <= 8_192);
                match value {
                    Some(value) if !name.is_empty() && name.len() <= 128 => {
                        valid.insert(name.to_owned(), value.into());
                    }
                    _ => return Err(Value::Null),
                }
            }
            if valid.len() > 32 {
                return Err(error(
                    "provider_configuration_failed",
                    "ACP provider configuration accepts at most 32 headers.",
                ));
            }
            request["headers"] = valid.into();
        }
    }
    let cwd = project(dir, payload)?;
    let operation = if disable {
        Operation::ProvidersDisable
    } else {
        Operation::ProvidersSet
    };
    let mut agent = start(dir, instance, &cwd, operation, active)?;
    let listed = providers(&mut agent, active)?;
    let advertised = listed["providers"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|provider| provider["providerId"] == provider_id);
    if disable {
        match advertised {
            None => {
                return Err(error(
                    "provider_configuration_failed",
                    format!("Provider {provider_id} was not advertised by the ACP agent."),
                ));
            }
            Some(provider) if provider["required"] == true => {
                return Err(error(
                    "provider_configuration_failed",
                    format!("Provider {provider_id} is required and cannot be disabled."),
                ));
            }
            Some(_) => {}
        }
    } else if !advertised.is_some_and(|provider| {
        provider["supported"]
            .as_array()
            .is_some_and(|supported| supported.iter().any(|api| *api == request["apiType"]))
    }) {
        return Err(error(
            "provider_configuration_failed",
            format!(
                "Provider {provider_id} does not support {}.",
                request["apiType"].as_str().unwrap_or_default()
            ),
        ));
    }
    if !stop_sessions() {
        let action = if disable { "disabling" } else { "updating" };
        return Err(error(
            "provider_configuration_failed",
            format!("Could not stop live sessions before {action} the ACP provider."),
        ));
    }
    let method = if disable { "providers/disable" } else { "providers/set" };
    agent
        .call(method, request, active)
        .map_err(|failure| operation.failure(failure))?;
    Ok(if disable {
        json!({"disabled":true})
    } else {
        json!({"configured":true})
    })
}

/// `server.logoutAcpRegistry`, in the server's working directory as Node's.
pub(in crate::serve) fn logout(
    dir: &Path,
    payload: &Value,
    stop_sessions: impl FnOnce() -> bool,
    active: &impl Fn() -> bool,
) -> Reply {
    let instance = instance_id(payload).ok_or(Value::Null)?;
    let cwd = std::env::current_dir().map_err(|_| Operation::Logout.failure(Failure::Closed))?;
    let operation = Operation::Logout;
    let mut agent = start(dir, instance, &cwd, operation, active)?;
    if !agent.supports("/auth/logout") {
        return Err(operation.unsupported());
    }
    if !stop_sessions() {
        return Err(error(
            "logout_failed",
            "Could not stop live sessions before ACP logout.",
        ));
    }
    agent
        .call("logout", json!({}), active)
        .map_err(|failure| operation.failure(failure))?;
    Ok(json!({"loggedOut":true}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imported_thread_ids_encode_like_node() {
        assert_eq!(
            imported_thread_id("grok-acp", "a b/c:d!'()*~"),
            "thread:provider:acpRegistry:provider-instance:grok-acp:native-thread:a%20b%2Fc%3Ad!'()*~"
        );
    }

    #[test]
    fn failures_classify_like_node_management() {
        let reason = |operation: Operation, failure| operation.failure(failure)["reason"].clone();
        let code = |code: i64, message: &str| Failure::Error(json!({"code":code,"message":message}));
        assert_eq!(reason(Operation::List, code(-32601, "nope")), "session_list_unsupported");
        assert_eq!(reason(Operation::ProvidersSet, code(-32601, "nope")), "providers_unsupported");
        assert_eq!(reason(Operation::Logout, code(-32601, "nope")), "logout_unsupported");
        assert_eq!(reason(Operation::Delete, code(-32000, "x")), "authentication_failed");
        assert_eq!(reason(Operation::Delete, code(-1, "please log in first")), "authentication_failed");
        assert_eq!(reason(Operation::Delete, code(-1, "boom")), "session_delete_failed");
        assert_eq!(reason(Operation::ProvidersList, code(-1, "boom")), "providers_list_failed");
        assert_eq!(reason(Operation::ProvidersDisable, code(-1, "boom")), "provider_configuration_failed");
        assert_eq!(reason(Operation::List, code(-1, "boom")), "probe_failed");
        assert_eq!(
            Operation::List.failure(Failure::TimedOut)["message"],
            "The ACP session list request timed out."
        );
    }

    /// A fake ACP agent that logs each request method and answers the management calls.
    const FAKE_AGENT: &str = r#"
const fs = require("fs");
const log = process.argv[2];
const resumeOnly = process.argv[3] === "resume-only";
require("readline").createInterface({ input: process.stdin }).on("line", (line) => {
  const { id, method, params } = JSON.parse(line);
  if (id === undefined) return;
  const prompted = method === "session/resume" || method === "session/prompt";
  fs.appendFileSync(log, method + (prompted ? " " + params.sessionId : "") + "\n");
  if (method === "session/prompt") process.stdout.write(JSON.stringify({
    jsonrpc: "2.0", method: "session/update", params: { sessionId: params.sessionId,
      update: { sessionUpdate: "agent_message_chunk", content: { type: "text", text: "Resumed" } } } }) + "\n");
  if (method === "session/load") {
    const update = (sessionId, sessionUpdate, text, messageId) => process.stdout.write(JSON.stringify({
      jsonrpc: "2.0", method: "session/update",
      params: { sessionId, update: { sessionUpdate, content: { type: "text", text }, messageId } } }) + "\n");
    update(params.sessionId, "user_message_chunk", "Fix it");
    update(params.sessionId, "agent_thought_chunk", "Looking");
    update(params.sessionId, "agent_message_chunk", "Done", "a1");
    update(params.sessionId, "agent_message_chunk", ".", "a1");
    update(params.sessionId, "agent_message_chunk", "Again", "a2");
    update("other", "agent_message_chunk", "Not this session");
  }
  const results = {
    initialize: { protocolVersion: 1, agentCapabilities: resumeOnly
      ? { sessionCapabilities: { list: {}, resume: {} } }
      : { loadSession: true, sessionCapabilities: { list: {}, delete: {} }, providers: {}, auth: { logout: {} } } },
    "session/list": { sessions: [
      { sessionId: "s1", cwd: params && params.cwd, title: " One ", updatedAt: "2026-01-01" },
      { sessionId: " untrimmed", cwd: "/x" } ], nextCursor: "next" },
    "session/delete": {},
    "providers/list": { providers: [
      { providerId: "main", supported: ["openai"], required: true,
        current: { apiType: "openai", baseUrl: "https://api.test" } },
      { providerId: "extra", supported: ["anthropic"] } ] },
    "providers/set": {}, "providers/disable": {}, logout: {}, "session/load": {}, "session/resume": {},
    "session/prompt": { stopReason: "end_turn" },
  };
  const result = results[method];
  process.stdout.write(JSON.stringify(result === undefined
    ? { jsonrpc: "2.0", id, error: { code: -32601, message: "Method not found" } }
    : { jsonrpc: "2.0", id, result }) + "\n");
});
"#;

    #[test]
    fn management_calls_reach_the_agent_as_node_sends_them() {
        let dir = tempfile::tempdir().unwrap();
        let (state, workspace, log) = fixture(dir.path());
        let active = || true;
        let payload = json!({"instanceId":"fake","projectId":"p"});

        let listed = list_sessions(&state, &payload, &active).unwrap();
        assert_eq!(
            listed,
            json!({"sessions":[{"sessionId":"s1","cwd":workspace,"additionalDirectories":[],
                "title":"One","updatedAt":"2026-01-01","importedThreadId":null}],
                "nextCursor":"next","canLoad":true,"canResume":false,"canDelete":true})
        );
        let deleted = json!({"instanceId":"fake","projectId":"p","sessionId":"s1"});
        assert_eq!(delete_session(&state, &deleted, &active).unwrap(), json!({"deleted":true}));
        assert_eq!(
            list_providers(&state, &payload, &active).unwrap()["providers"][0],
            json!({"providerId":"main","supported":["openai"],"required":true,
                "current":{"apiType":"openai","baseUrl":"https://api.test/"}})
        );

        let required = json!({"instanceId":"fake","projectId":"p","providerId":"main"});
        let refused = configure_provider(&state, &required, true, || unreachable!(), &active);
        assert_eq!(refused.unwrap_err()["message"], "Provider main is required and cannot be disabled.");
        let set = json!({"instanceId":"fake","projectId":"p","providerId":"extra",
            "apiType":"anthropic","baseUrl":"https://x.test"});
        let stopped = std::cell::Cell::new(0);
        let stop = || {
            stopped.set(stopped.get() + 1);
            true
        };
        assert_eq!(configure_provider(&state, &set, false, stop, &active).unwrap(), json!({"configured":true}));
        assert_eq!(
            configure_provider(&state, &set, false, || false, &active).unwrap_err()["message"],
            "Could not stop live sessions before updating the ACP provider."
        );
        assert_eq!(logout(&state, &payload, stop, &active).unwrap(), json!({"loggedOut":true}));
        assert_eq!(stopped.get(), 2);

        let calls = std::fs::read_to_string(&log).unwrap();
        let calls: Vec<&str> = calls.lines().filter(|method| *method != "initialize").collect();
        assert_eq!(
            calls,
            ["session/list", "session/delete", "providers/list", "providers/list",
                "providers/list", "providers/set", "providers/list", "logout"]
        );
    }

    /// The fake agent as instance `fake` and project `p`: the state dir, workspace and call log.
    fn fixture(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
        fixture_args(dir, &[])
    }

    fn fixture_args(dir: &Path, args: &[&str]) -> (PathBuf, PathBuf, PathBuf) {
        let state = dir.join("userdata");
        let workspace = dir.join("workspace");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        let script = dir.join("agent.cjs");
        let log = dir.join("calls.log");
        std::fs::write(&script, FAKE_AGENT).unwrap();
        let mut command_args = vec![script.to_str().unwrap(), log.to_str().unwrap()];
        command_args.extend(args);
        std::fs::write(
            state.join("settings.json"),
            json!({"providerInstances":{"fake":{"driver":"acpRegistry","config":{
                "source":"local","commandPath":"node","customModels":["fake-model"],
                "commandArgs":command_args}}}})
            .to_string(),
        )
        .unwrap();
        crate::migrations::startup::standalone(&state.join("statev2.sqlite"), |_| Ok(())).unwrap();
        rusqlite::Connection::open(state.join("statev2.sqlite"))
            .unwrap()
            .execute(
                "INSERT INTO projection_projects(project_id,title,workspace_root,scripts_json,created_at,updated_at,tracked_folders_json)
                 VALUES('p','P',?1,'[]','2026-01-01','2026-01-01','[]')",
                [workspace.to_str().unwrap()],
            )
            .unwrap();
        (state, workspace, log)
    }

    #[test]
    fn importing_a_session_copies_its_replayed_history_into_one_thread() {
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = fixture(dir.path());
        let _workers = crate::provider_jobs::prepare(&state, None).unwrap();
        let active = || true;
        let payload = json!({"instanceId":"fake","projectId":"p","sessionId":"s1",
            "title":" One ","updatedAt":"2026-01-01"});

        let first = import_session(&state, &payload, &active).unwrap();
        assert_eq!(first["imported"], true);
        let thread = first["threadId"].as_str().unwrap().to_owned();
        let db = rusqlite::Connection::open(state.join("statev2.sqlite")).unwrap();
        let (title, origin, instance, model): (String, String, String, String) = db
            .query_row(
                "SELECT title,json_extract(payload_json,'$.historyOrigin'),
                    json_extract(payload_json,'$.modelSelection.instanceId'),
                    json_extract(payload_json,'$.modelSelection.model')
                 FROM orchestration_v2_projection_threads WHERE thread_id=?1",
                [&thread],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            (title.as_str(), origin.as_str(), instance.as_str(), model.as_str()),
            ("One", "v1_import", "fake", "fake-model")
        );
        let items: Vec<(String, String)> = db
            .prepare(
                "SELECT type,json_extract(payload_json,'$.text') FROM orchestration_v2_projection_turn_items
                 WHERE thread_id=?1 ORDER BY ordinal",
            )
            .unwrap()
            .query_map([&thread], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let expected = [("user_message", "Fix it"), ("reasoning", "Looking"),
            ("assistant_message", "Done."), ("assistant_message", "Again")];
        assert_eq!(items, expected.map(|(kind, text)| (kind.to_owned(), text.to_owned())));
        let messages: i64 = db
            .query_row(
                "SELECT count(*) FROM orchestration_v2_projection_messages WHERE thread_id=?1",
                [&thread],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(messages, 3);
        let (native, metadata): (String, String) = db
            .query_row(
                "SELECT n.native_session,json_extract(p.payload_json,'$.nativeMetadata')
                 FROM native_provider_threads n JOIN orchestration_v2_projection_provider_threads p
                   ON p.thread_id=n.thread_id WHERE n.thread_id=?1",
                [&thread],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(native, "s1");
        assert_eq!(
            serde_json::from_str::<Value>(&metadata).unwrap(),
            json!({"itemIdentityVersion":2,"title":"One","updatedAt":"2026-01-01"})
        );

        let again = import_session(&state, &payload, &active).unwrap();
        assert_eq!(again, json!({"threadId":thread,"imported":false}));
        let listed = list_sessions(&state, &json!({"instanceId":"fake","projectId":"p"}), &active).unwrap();
        assert_eq!(listed["sessions"][0]["importedThreadId"], thread);
        assert!(listed["sessions"][0].get("nativeHistoryPending").is_none());
    }

    #[test]
    fn a_resume_only_agent_imports_its_session_through_session_resume() {
        let dir = tempfile::tempdir().unwrap();
        let (state, _, log) = fixture_args(dir.path(), &["resume-only"]);
        let _workers = crate::provider_jobs::prepare(&state, None).unwrap();
        let active = || true;
        let payload = json!({"instanceId":"fake","projectId":"p","sessionId":"s1"});

        let imported = import_session(&state, &payload, &active).unwrap();
        assert_eq!(imported["imported"], true);
        let origin: String = rusqlite::Connection::open(state.join("statev2.sqlite"))
            .unwrap()
            .query_row(
                "SELECT json_extract(payload_json,'$.historyOrigin') FROM orchestration_v2_projection_threads WHERE thread_id=?1",
                [imported["threadId"].as_str().unwrap()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(origin, "v1_import");
        let calls = std::fs::read_to_string(&log).unwrap();
        assert!(calls.contains("session/resume") && !calls.contains("session/load"), "{calls}");
    }

    #[test]
    fn a_turn_on_a_thread_imported_from_a_resume_only_agent_resumes_its_session() {
        let dir = tempfile::tempdir().unwrap();
        let (state, workspace, log) = fixture_args(dir.path(), &["resume-only"]);
        let _workers = crate::provider_jobs::prepare(&state, None).unwrap();
        let active = || true;
        let payload = json!({"instanceId":"fake","projectId":"p","sessionId":"s1"});
        let thread = import_session(&state, &payload, &active).unwrap()["threadId"].clone();
        std::fs::remove_file(&log).unwrap();

        // What the worker reads to start a turn on the thread.
        let (resume, selection): (String, String) = rusqlite::Connection::open(state.join("statev2.sqlite"))
            .unwrap()
            .query_row(
                "SELECT n.native_session,json_extract(t.payload_json,'$.modelSelection')
                 FROM native_provider_threads n JOIN orchestration_v2_projection_threads t USING(thread_id)
                 WHERE thread_id=?1",
                [thread.as_str().unwrap()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let selection: Value = serde_json::from_str(&selection).unwrap();
        let settings: Value =
            serde_json::from_str(&std::fs::read_to_string(state.join("settings.json")).unwrap()).unwrap();
        let config = &settings["providerInstances"]["fake"]["config"];
        let turn = crate::provider_run::Turn {
            provider: crate::provider_run::Provider::LocalAcp,
            executable: "node".into(),
            environment: Vec::new(),
            launch_args: Vec::new(),
            local_acp: Some(crate::provider_run::LocalAcpOptions::new(config, &selection).unwrap()),
            cursor: None,
            cwd: workspace,
            model: selection["model"].as_str().map(str::to_owned),
            effort: None,
            service_tier: None,
            runtime_mode: "approval-required".into(),
            plan: false,
            prompt: "Continue".into(),
            resume: Some(resume),
            fork_session: false,
            resume_cursor: None,
            images: Vec::new(),
            preview_thread_id: None,
            delivery_scope: None,
            preview: None,
            skill_state_dir: None, user_mcp_servers: Vec::new(),
            antigravity: None,
            instance: Some("fake".into()),
        };
        let completed = crate::provider_run::run_exec(&turn, || true, |_| Ok(())).unwrap();
        assert_eq!((completed.session_id.as_str(), completed.text.as_str()), ("s1", "Resumed"));
        let calls = std::fs::read_to_string(&log).unwrap();
        let calls: Vec<&str> = calls.lines().collect();
        assert_eq!(calls, ["initialize", "session/resume s1", "session/prompt s1"]);
    }

    #[test]
    fn bounded_values_match_node() {
        assert_eq!(opaque(&json!(" a"), 10), None);
        assert_eq!(opaque(&json!("a"), 10), Some("a"));
        assert_eq!(path(&json!(" /x "), 10), Some(" /x "));
        assert_eq!(path(&json!("  "), 10), None);
        assert_eq!(text(&json!("  "), 10), Value::Null);
        assert_eq!(text(&json!(" abc "), 2), json!("ab"));
        assert_eq!(web_url(&json!("ftp://x")), None);
        assert_eq!(web_url(&json!("https://x.test")), Some("https://x.test/".into()));
    }
}
