//! Node's `create_threads`: new top-level threads in the caller's checkout, each recorded in the
//! caller's timeline. Each thread commits on its own, so a failure keeps the earlier ones, and a
//! retry with the same `clientRequestId` returns what was committed.
use super::*;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};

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

type Failure = (&'static str, String);
type Outcome<T> = std::result::Result<T, Failure>;

fn invalid(message: impl Into<String>) -> Failure {
    ("invalid_request", message.into())
}

fn broken(error: impl std::fmt::Display) -> Failure {
    ("orchestration_error", error.to_string())
}

struct Request<'a> {
    prompt: Option<&'a str>,
    title: Option<&'a str>,
    target: &'a Value,
    runtime: Option<&'a str>,
    interaction: Option<&'a str>,
}

struct Caller {
    thread: String,
    record: Value,
    run: String,
    run_record: Value,
}

/// A trimmed, non-empty string bounded in UTF-16 units, as Node's schemas are.
fn text<'a>(value: &'a Value, field: &str, max: usize) -> Outcome<Option<&'a str>> {
    if value.is_null() {
        return Ok(None);
    }
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty() && text.encode_utf16().count() <= max)
        .map(Some)
        .ok_or_else(|| invalid(format!("Invalid {field}")))
}

fn only(value: &Value, allowed: &[&str], what: &str) -> Outcome<()> {
    let object = value
        .as_object()
        .ok_or_else(|| invalid(format!("Expected {what} to be an object")))?;
    match object.keys().find(|key| !allowed.contains(&key.as_str())) {
        Some(unknown) => Err(invalid(format!("Unknown argument \"{unknown}\""))),
        None => Ok(()),
    }
}

fn requests(args: &Value) -> Outcome<Vec<Request<'_>>> {
    only(args, &["threads", "clientRequestId"], "the arguments")?;
    let threads = args["threads"]
        .as_array()
        .filter(|threads| (1..=20).contains(&threads.len()))
        .ok_or_else(|| invalid("threads needs between 1 and 20 entries"))?;
    threads
        .iter()
        .map(|entry| {
            only(
                entry,
                &[
                    "prompt",
                    "title",
                    "target",
                    "runtimeMode",
                    "interactionMode",
                ],
                "a thread",
            )?;
            let target = &entry["target"];
            if !target.is_null() {
                only(
                    target,
                    &[
                        "providerInstanceId",
                        "driverKind",
                        "model",
                        "options",
                        "environmentId",
                        "projectId",
                    ],
                    "a target",
                )?;
            }
            Ok(Request {
                prompt: text(&entry["prompt"], "prompt", 120_000)?,
                title: text(&entry["title"], "title", 512)?,
                target,
                runtime: text(&entry["runtimeMode"], "runtimeMode", 64)?
                    .filter(|mode| *mode != "inherit"),
                interaction: text(&entry["interactionMode"], "interactionMode", 64)?
                    .filter(|mode| *mode != "inherit"),
            })
        })
        .collect()
}

fn record(db: &Connection, thread: &str) -> Result<Option<Value>> {
    db.query_row(
        "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?1",
        [thread],
        |row| row.get::<_, String>(0),
    )
    .optional()?
    .map(|raw| Ok(serde_json::from_str(&raw)?))
    .transpose()
}

/// The caller's thread and the run its provider session owns.
fn caller(db: &Connection, session: &str, thread: &str) -> Outcome<Caller> {
    let not_active = || {
        (
            "parent_not_active",
            "Thread creation requires an active run owned by this MCP provider session.".to_owned(),
        )
    };
    let record = record(db, thread).map_err(broken)?.ok_or((
        "thread_not_found",
        "The calling thread was not found.".to_owned(),
    ))?;
    let (run, raw): (String, String) = db
        .query_row(
            "SELECT r.run_id,r.payload_json FROM native_agent_mcp_sessions a
             JOIN native_provider_jobs j ON j.run_id=a.run_id AND j.thread_id=a.thread_id
             JOIN orchestration_v2_projection_runs r ON r.run_id=j.run_id
             WHERE a.session_id=?1 AND a.thread_id=?2 AND j.state='running'
               AND json_extract(j.selection,'$.instanceId')=?3",
            params![session, thread, record["providerInstanceId"].as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(broken)?
        .ok_or_else(not_active)?;
    let run_record: Value = serde_json::from_str(&raw).map_err(broken)?;
    if !record["archivedAt"].is_null() || !run_record["rootNodeId"].is_string() {
        return Err(not_active());
    }
    Ok(Caller {
        thread: thread.to_owned(),
        record,
        run,
        run_record,
    })
}

/// The model selection a new thread runs with, and the runtime modes its provider offers.
fn target(
    dir: &Path,
    caller: &Caller,
    providers: &[Value],
    settings: &Value,
    request: &Value,
) -> Outcome<(Value, Vec<String>)> {
    let local = fs::read_to_string(dir.join("environment-id")).unwrap_or_default();
    if request["environmentId"]
        .as_str()
        .is_some_and(|id| id != "local" && id != local.trim())
    {
        return Err(invalid(
            "Linked environment routing is unavailable in the native server.",
        ));
    }
    let inherited = &caller.record["modelSelection"];
    let project = caller.record["projectId"].as_str().unwrap_or_default();
    let enabled_here = |instance: &str| {
        settings["projectSettingsOverrides"][project]["providerInstances"][instance]["enabled"]
            != false
    };
    let unavailable = |message: String| ("provider_unavailable", message);
    let driver = request["driverKind"].as_str();
    let instance = match (request["providerInstanceId"].as_str(), driver) {
        (Some(instance), _) => instance.to_owned(),
        (None, Some(driver)) => {
            let mut candidates: Vec<&str> = providers
                .iter()
                .filter(|p| p["driver"] == driver && p["enabled"] == true)
                .filter_map(|p| p["instanceId"].as_str())
                .collect();
            candidates.sort_by_key(|id| inherited["instanceId"] != *id);
            candidates
                .into_iter()
                .find(|id| enabled_here(id))
                .ok_or_else(|| {
                    unavailable(format!(
                        "No available V2 provider instance for driver {driver}."
                    ))
                })?
                .to_owned()
        }
        (None, None) => inherited["instanceId"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
    };
    let provider = providers
        .iter()
        .find(|p| p["instanceId"] == instance.as_str())
        .ok_or_else(|| unavailable(format!("Provider instance {instance} is not registered.")))?;
    if let Some(driver) = driver.filter(|driver| provider["driver"] != *driver) {
        return Err(invalid(format!(
            "Provider instance {instance} uses driver {}, not {driver}.",
            provider["driver"].as_str().unwrap_or_default()
        )));
    }
    let constraint = if provider["enabled"] != true {
        Some("Provider instance is disabled.")
    } else if provider["auth"]["status"] == "unauthenticated" {
        Some("Provider is not authenticated.")
    } else {
        None
    };
    if let Some(constraint) = constraint {
        return Err(unavailable(format!(
            "Provider {instance} cannot run a child task: {constraint}"
        )));
    }
    if !enabled_here(&instance) {
        return Err(invalid(format!(
            "Provider instance \"{instance}\" is disabled for project {project}."
        )));
    }
    let same_instance = inherited["instanceId"] == instance.as_str();
    let models = provider["models"].as_array().map_or(&[][..], Vec::as_slice);
    let requested = request["model"].as_str();
    let model = requested
        .or_else(|| inherited["model"].as_str().filter(|_| same_instance))
        .or_else(|| models.first().and_then(|m| m["slug"].as_str()))
        .ok_or_else(|| {
            (
                "model_unavailable",
                format!("Provider {instance} has no model available for inheritance."),
            )
        })?;
    if let Some(requested) = requested
        && !models.is_empty()
        && !models.iter().any(|m| {
            m["slug"] == requested
                || m["aliases"]
                    .as_array()
                    .is_some_and(|aliases| aliases.iter().any(|alias| alias == requested))
        })
    {
        return Err((
            "model_unavailable",
            format!("Model {requested} is not advertised by provider {instance}."),
        ));
    }
    // Given options override inherited ones; `[]` or `{}` clears them.
    let mut options = (same_instance && inherited["model"] == model)
        .then(|| inherited["options"].as_array().cloned())
        .flatten();
    let picked: Option<Vec<Value>> = match &request["options"] {
        Value::Null => None,
        Value::Array(entries) => Some(entries.clone()),
        Value::Object(entries) => Some(
            entries
                .iter()
                .map(|(id, value)| json!({"id":id,"value":value}))
                .collect(),
        ),
        _ => return Err(invalid("Invalid options")),
    };
    if let Some(picked) = picked {
        if picked.iter().any(|option| !option["id"].is_string()) {
            return Err(invalid("Invalid options"));
        }
        let held = |option: &Value| {
            same_instance
                && inherited["options"]
                    .as_array()
                    .is_some_and(|held| held.contains(option))
        };
        if caller.record["runtimeMode"] != "full-access"
            && picked
                .iter()
                .any(|option| option["id"] == "_t3/session-mode" && !held(option))
        {
            return Err((
                "runtime_mode_escalation_denied",
                "Option _t3/session-mode sets the agent's own mode. Only a full-access caller may set it; leave it out.".into(),
            ));
        }
        let mut merged = if picked.is_empty() {
            Vec::new()
        } else {
            options.unwrap_or_default()
        };
        for option in picked {
            merged.retain(|held| held["id"] != option["id"]);
            merged.push(option);
        }
        options = Some(merged);
    }
    let mut selection = json!({"instanceId":instance,"model":model});
    if let Some(options) = options {
        selection["options"] = options.into();
    }
    let supported = provider["supportedRuntimeModes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|mode| mode.as_str().map(str::to_owned))
        .collect();
    Ok((selection, supported))
}

/// The child's runtime mode: never broader than its parent's.
fn runtime_mode(
    parent: &str,
    requested: Option<&str>,
    supported: &[String],
    instance: &str,
) -> Outcome<String> {
    let resolved = requested.unwrap_or(parent);
    let rank = |mode: &str| super::rank(mode).map_err(|error| invalid(error.to_string()));
    if rank(resolved)? > rank(parent)? {
        return Err((
            "runtime_mode_escalation_denied",
            format!("Child runtime mode {resolved} is broader than parent mode {parent}."),
        ));
    }
    if supported.is_empty() || supported.iter().any(|mode| mode == resolved) {
        return Ok(resolved.to_owned());
    }
    if requested.is_some() {
        return Err(invalid(format!(
            "Provider {instance} does not offer runtime mode {resolved}, so it would run as approval-required. Use one of: {}.",
            supported.join(", ")
        )));
    }
    let ceiling = rank(resolved)?;
    Ok(supported
        .iter()
        .filter_map(|mode| Some((super::rank(mode).ok()?, mode)))
        .filter(|(rank, _)| *rank <= ceiling)
        .max_by_key(|(rank, _)| *rank)
        .map_or_else(|| "approval-required".to_owned(), |(_, mode)| mode.clone()))
}

fn title(parent: &str, request: &Request, index: usize) -> String {
    let first_line = |text: &str| {
        text.split(['\r', '\n', '\u{2028}', '\u{2029}'])
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(str::to_owned)
    };
    let Some(detail) = request
        .title
        .and_then(first_line)
        .or_else(|| request.prompt.and_then(first_line))
    else {
        return format!("{parent} thread {}", index + 1);
    };
    // Node counts UTF-16 units and never cuts a surrogate pair.
    if detail.encode_utf16().count() <= 80 {
        return detail;
    }
    let mut units = 0;
    let head: String = detail
        .chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= 77
        })
        .collect();
    format!("{head}...")
}

/// Node's `thread.created.record`: the parent's timeline shows the thread it created.
fn record_created(
    tx: &Transaction,
    item: &str,
    caller: &Caller,
    child: &Value,
    run: &Value,
    at: &str,
) -> Result<()> {
    let root = caller.run_record["rootNodeId"]
        .as_str()
        .ok_or("Missing root node")?;
    let ordinal: i64 = tx.query_row(
        "SELECT coalesce(max(ordinal),0)+1 FROM orchestration_v2_projection_turn_items WHERE thread_id=?1",
        [&caller.thread],
        |row| row.get(0),
    )?;
    let provider_turn: Option<String> = tx
        .query_row(
            "SELECT json_extract(payload_json,'$.providerTurnId') FROM orchestration_v2_projection_turn_items
             WHERE thread_id=?1 AND run_id=?2 AND json_extract(payload_json,'$.providerTurnId') IS NOT NULL
             ORDER BY ordinal DESC LIMIT 1",
            params![caller.thread, caller.run],
            |row| row.get(0),
        )
        .optional()?;
    let payload = json!({"id":item,"threadId":caller.thread,"runId":caller.run,"nodeId":root,
        "providerThreadId":caller.run_record["providerThreadId"],"providerTurnId":provider_turn,
        "nativeItemRef":null,"parentItemId":null,"ordinal":ordinal,"status":"completed",
        "title":child["title"],"startedAt":at,"completedAt":at,"updatedAt":at,"type":"thread_created",
        "targetThreadId":child["id"],"targetRunId":run,
        "targetProviderInstanceId":child["modelSelection"]["instanceId"],
        "targetModel":child["modelSelection"]["model"]});
    let added = tx.execute(
        "INSERT OR IGNORE INTO orchestration_v2_projection_turn_items
         (turn_item_id,thread_id,run_id,node_id,ordinal,type,status,updated_at,payload_json)
         VALUES (?1,?2,?3,?4,?5,'thread_created','completed',?6,?7)",
        params![
            item,
            caller.thread,
            caller.run,
            root,
            ordinal,
            at,
            payload.to_string()
        ],
    )?;
    if added > 0 {
        projection::event(
            tx,
            &caller.thread,
            Some(&caller.run),
            "turn-item.updated",
            &payload,
            at,
        )?;
    }
    Ok(())
}

pub(crate) fn create_threads(dir: &Path, principal: &McpPrincipal, args: &Value) -> Outcome<Value> {
    let requests = requests(args)?;
    let key =
        text(&args["clientRequestId"], "clientRequestId", 256)?.map_or_else(id, str::to_owned);
    if !principal
        .scopes
        .iter()
        .any(|s| s == "orchestration:operate")
    {
        return Err((
            "capability_denied",
            crate::mcp_server::READ_ONLY_ATTACHMENT.into(),
        ));
    }
    let Some(thread) = principal.thread_id.as_deref() else {
        return Err((
            "thread_credential_required",
            "create_threads acts as the calling T3 thread, so it needs an agent running inside T3 Code. This MCP client signed in from outside a thread.".into(),
        ));
    };
    let part = |value: &str| utf8_percent_encode(value, COMPONENT).to_string();
    let (namespace, key) = (part(&principal.session_id), part(&key));
    let mut db = open(dir).map_err(broken)?;
    let caller = caller(&db, &principal.session_id, thread)?;
    let settings = settings(dir).map_err(broken)?;
    let mut providers = catalog(dir, &now());
    crate::provider_status::overlay(dir, &mut providers);
    let environment = fs::read_to_string(dir.join("environment-id")).map_err(broken)?;
    let parent_runtime = caller.record["runtimeMode"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let parent_interaction = caller.record["interactionMode"]
        .as_str()
        .unwrap_or("default");
    // The caller's own mode and its credential both bound what it can start.
    let ceiling = if super::rank(&parent_runtime).map_err(broken)?
        < super::rank(&principal.runtime_mode_ceiling).map_err(broken)?
    {
        parent_runtime.as_str()
    } else {
        principal.runtime_mode_ceiling.as_str()
    };
    let project = caller.record["projectId"].as_str().unwrap_or_default();
    let mut created = Vec::new();
    for (index, request) in requests.iter().enumerate() {
        let tid = format!("thread:mcp:{namespace}:{key}:{index}");
        let mid = format!("message:mcp:{namespace}:{key}:{index}");
        let item = format!("turn-item:mcp:{namespace}:{key}:{index}:created");
        let failed = |error: Box<dyn std::error::Error + Send + Sync>| {
            (
                "orchestration_error",
                format!("Unable to create thread {}: {error}", index + 1),
            )
        };
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(broken)?;
        let at = now();
        let child = match record(&tx, &tid).map_err(failed)? {
            Some(committed) => committed,
            None => {
                let (mut selection, supported) =
                    target(dir, &caller, &providers, &settings, request.target)?;
                let instance = selection["instanceId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                let mode = runtime_mode(&parent_runtime, request.runtime, &supported, &instance)?;
                let interaction = request.interaction.unwrap_or(parent_interaction);
                if interaction == "default" && parent_interaction == "plan" {
                    return Err((
                        "interaction_mode_escalation_denied",
                        "Child interaction mode default is broader than parent mode plan.".into(),
                    ));
                }
                let title = title(
                    caller.record["title"].as_str().unwrap_or_default(),
                    request,
                    index,
                );
                let mut launch = json!({"projectId":project,"title":title,"modelSelection":selection,
                    "runtimeMode":mode,"interactionMode":interaction});
                if let Some(prompt) = request.prompt {
                    launch["message"] = prompt.into();
                }
                let PreparedSubmission::New(plan) = prepare_submission(
                    &tx,
                    dir,
                    "t3_thread_launch",
                    &launch,
                    &principal.scopes,
                    ceiling,
                    None,
                    false,
                )
                .map_err(failed)?
                else {
                    return Err(broken("Unexpected replay"));
                };
                selection = plan.selection;
                let branch = &caller.record["branch"];
                let worktree = &caller.record["worktreePath"];
                let mut child = json!({"id":tid,"projectId":project,"title":title,
                    "providerInstanceId":selection["instanceId"],"modelSelection":selection,
                    "runtimeMode":plan.mode,"interactionMode":interaction,"createdBy":"agent",
                    "creationSource":"mcp","branch":branch,"worktreePath":worktree,
                    "activeProviderThreadId":null,
                    "lineage":{"parentThreadId":null,"relationshipToParent":null,"rootThreadId":tid},
                    "forkedFrom":null,"createdAt":at,"updatedAt":at,"archivedAt":null,
                    "settledOverride":null,"settledAt":null,"lastVisitedAt":null,"deletedAt":null});
                if request.title.is_some() {
                    child["titleRenamed"] = true.into();
                }
                for inherited in ["toolOverrides", "linkOrigin"] {
                    if !caller.record[inherited].is_null() {
                        child[inherited] = caller.record[inherited].clone();
                    }
                }
                projection::insert_thread(&tx, &child, plan.provider, &at).map_err(failed)?;
                if let Some(origin) = crate::mcp_server::link_origin::caller(&tx, principal)
                    .map_err(|error| broken(error.to_string()))?
                {
                    stamp_link_origin(&tx, &tid, &origin).map_err(failed)?;
                }
                if let Some(prompt) = request.prompt {
                    let status = if worker::is_load_gated() {
                        "queued"
                    } else {
                        "preparing"
                    };
                    let rid = id();
                    (|| -> Result<()> {
                        tx.execute(
                            "INSERT OR IGNORE INTO native_provider_threads(thread_id) VALUES (?1)",
                            [&tid],
                        )?;
                        projection::create_run(
                            &tx, &tid, &rid, &mid, &selection, plan.provider, status, false, None, &at,
                        )?;
                        projection::message(
                            &tx, &tid, &rid, &mid, "user", "mcp", prompt, &[], None, None,
                            Some(Some(caller.thread.as_str())), &at,
                        )?;
                        tx.execute(
                            "INSERT INTO native_provider_jobs(run_id,thread_id,project_id,selection,mode,prompt,state)
                             VALUES (?1,?2,?3,?4,?5,?6,'queued')",
                            params![rid, tid, project, selection.to_string(), plan.mode,
                                context::provider_text(prompt, &[])],
                        )?;
                        Ok(())
                    })()
                    .map_err(failed)?;
                }
                child
            }
        };
        let (run, status): (Value, String) = tx
            .query_row(
                "SELECT run_id,status FROM orchestration_v2_projection_runs
                 WHERE thread_id=?1 ORDER BY ordinal DESC LIMIT 1",
                [&tid],
                |row| Ok((Value::String(row.get(0)?), row.get(1)?)),
            )
            .optional()
            .map_err(broken)?
            .unwrap_or((Value::Null, "idle".to_owned()));
        record_created(&tx, &item, &caller, &child, &run, &at).map_err(failed)?;
        tx.commit().map_err(broken)?;
        worker::notify();
        publish_projection(&tid);
        publish_projection(&caller.thread);
        let name = child["title"].as_str().unwrap_or_default();
        let label = name
            .replace(['[', ']', '\\', '\r', '\n'], " ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let href = format!("t3-thread://v2/{}/{tid}", environment.trim());
        let destination = if href.contains(['(', ')']) {
            format!("<{href}>")
        } else {
            href.clone()
        };
        created.push(json!({
            "threadId": tid,
            "link": if label.is_empty() { format!("<{href}>") } else { format!("[{label}]({destination})") },
            "runId": run,
            "status": status,
            "title": name,
            "createdBy": child["createdBy"],
            "creationSource": child["creationSource"],
            "providerInstanceId": child["modelSelection"]["instanceId"],
            "model": child["modelSelection"]["model"],
        }));
    }
    Ok(json!({ "threads": created }))
}
