use super::*;
use axum::extract::{
    FromRequestParts, WebSocketUpgrade,
    ws::{Message, WebSocket},
};
mod guest_share;
mod provider_auth;
mod provider_install;
mod provider_session;
mod subscriptions;
pub(super) use subscriptions::repository_changed;
mod update;

#[derive(Clone, Eq, Ord, PartialEq, PartialOrd, serde::Serialize)]
#[serde(untagged)]
enum RpcId {
    Text(String),
    Unsigned(u64),
    Signed(i64),
}

impl RpcId {
    fn parse(value: &Value) -> Option<Self> {
        if let Some(text) = value.as_str() {
            Some(Self::Text(text.to_owned()))
        } else if let Some(number) = value.as_u64() {
            Some(Self::Unsigned(number))
        } else {
            value.as_i64().map(Self::Signed)
        }
    }
}

pub(super) async fn upgrade(
    authority: Arc<auth::Authority>,
    config: Arc<Value>,
    lifecycle: lifecycle::Lifecycle,
    codex: Arc<crate::provider_run::CodexPool>,
    connector: Arc<crate::connect_cli::reachability::ConnectorState>,
    request: Request,
) -> Response {
    let deny = rejection(&request);
    let connection = request.extensions().get::<Handoff>().cloned();
    let headers = request.headers();
    if request.method() != Method::GET || headers.contains_key(header::AUTHORIZATION) {
        return deny;
    }
    let http_sources =
        url::form_urlencoded::parse(request.uri().query().unwrap_or_default().as_bytes())
            .find(|(key, _)| key == "clientCapabilities")
            .is_some_and(|(_, capabilities)| {
                capabilities
                    .split(',')
                    .any(|capability| capability == "httpUsageLimitSources")
            });
    let mut values =
        url::form_urlencoded::parse(request.uri().query().unwrap_or_default().as_bytes())
            .filter(|(k, _)| k == "wsTicket");
    let ticket = values.next().map(|(_, ticket)| ticket.into_owned());
    if values.next().is_some() {
        return deny;
    }
    let mut query_proofs = url::form_urlencoded::parse(request.uri().query().unwrap_or_default().as_bytes())
        .filter_map(|(key, value)| (key == "dpop").then_some(value.into_owned()));
    let query_proof = query_proofs.next();
    if query_proofs.next().is_some() {
        return deny;
    }
    let proof = match headers.get("dpop") {
        Some(value) => match value.to_str() {
            Ok(value) => Some(value.to_owned()),
            Err(_) => return deny,
        },
        None => query_proof,
    };
    let local =
        same_origin(headers, &authority.origin) || super::tailnet_origin(headers).await;
    let url = auth::connect_exchange::proof_url(&request);
    let a = authority.clone();
    let session = match ticket {
        Some(ticket) => tokio::task::spawn_blocking(move || {
            a.rpc_session(&ticket, proof.as_deref(), url.as_ref(), local)
        }),
        // The web app on this origin sends its cookie and no ticket. Browsers attach cookies
        // to a socket any page opens, so another origin may not use one.
        None => {
            let Some(token) = cookie(headers, &authority.cookie)
                .filter(|_| local && proof.is_none())
                .map(str::to_owned)
            else {
                return deny;
            };
            tokio::task::spawn_blocking(move || {
                let session = a.session(&token).map_err(|_| "invalid_credential")?;
                session["sessionId"].as_str().map(str::to_owned).ok_or("invalid_credential")
            })
        }
    };
    let sid = match session.await {
        Ok(Ok(sid)) => sid,
        Ok(Err(reason)) => return auth_rejection(&request, Some(reason)),
        Err(_) => return deny,
    };
    let (mut parts, _) = request.into_parts();
    let Ok(ws) = WebSocketUpgrade::from_request_parts(&mut parts, &()).await else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    // The Node server inherits ws's 100 MiB message limit for inline image uploads.
    const MAX_PAYLOAD: usize = 100 * 1024 * 1024;
    // Counted before the client learns it is connected; a failed upgrade drops it.
    let open = authority.open_socket(&sid);
    // The `GET /ws` span lasts as long as the connection; a refused upgrade leaves it to `handle`.
    let span = connection.map_or_else(Span::none, |span| span.take());
    ws.max_message_size(MAX_PAYLOAD)
        .max_frame_size(MAX_PAYLOAD)
        .on_upgrade(move |socket| async move {
            let _open = open;
            process(
                authority,
                config,
                lifecycle,
                sid,
                socket,
                &span,
                http_sources,
                codex,
                connector,
            )
            .await;
            span.set_attribute("http.response.status_code", 101);
            span.finish(Exit::Success);
        })
}

fn exit(id: &RpcId, result: Option<Value>) -> Value {
    let exit = match result {
        Some(v) => json!({"_tag":"Success","value":v}),
        None => {
            json!({"_tag":"Failure","cause":[{"_tag":"Die","defect":"RPC unavailable or unauthorized"}]})
        }
    };
    json!({"_tag":"Exit","requestId":id,"exit":exit})
}

fn failure(id: &RpcId, error: Value) -> Value {
    json!({"_tag":"Exit","requestId":id,"exit":{"_tag":"Failure","cause":[{"_tag":"Fail","error":error}]}})
}

fn read_denied(id: &RpcId) -> Value {
    scope_denied(id, READ_SCOPE)
}

fn scope_denied(id: &RpcId, scope: &str) -> Value {
    let legacy_scope = match scope {
        "filesystem:read" | "diagnostics:read" => READ_SCOPE,
        "settings:write"
        | "providers:manage"
        | "preview:operate"
        | "environment:maintain"
        | "source-control:write"
        | "filesystem:write" => OPERATE_SCOPE,
        "terminal:read" => "terminal:operate",
        "relay:configure" => "relay:write",
        _ => scope,
    };
    failure(
        id,
        json!({
            "_tag":"EnvironmentAuthorizationError",
            "message":format!("The authenticated token is missing required scope: {scope}."),
            "requiredScope":legacy_scope, "requiredPermission":scope
        }),
    )
}

fn missing_thread(id: &RpcId, thread_id: &str) -> Value {
    failure(
        id,
        json!({"_tag":"OrchestrationV2GetThreadProjectionError","threadId":thread_id,
        "message":format!("Failed to load orchestration V2 thread {thread_id}")}),
    )
}

fn thread_id(input: &Value) -> Option<&str> {
    input["payload"]["threadId"]
        .as_str()
        .filter(|id| !id.is_empty() && *id == id.trim())
}

/// A linked environment's thread page or item, as the reply frame.
fn peer_thread_read(authority: &auth::Authority, session: &str, id: &RpcId, history: bool, payload: &Value) -> Value {
    if !authority.has_scope(session, READ_SCOPE) {
        return read_denied(id);
    }
    let reply = if history {
        crate::environment_cli::thread::history(authority.dir(), payload)
    } else {
        crate::environment_cli::thread::item(authority.dir(), payload)
    };
    match reply {
        Some(Ok(value)) => exit(id, Some(value)),
        Some(Err(error)) => failure(id, error),
        None => exit(id, None),
    }
}

fn launch_thread(authority: &auth::Authority, session: &str, id: &RpcId, payload: &Value) -> Value {
    for scope in [OPERATE_SCOPE, READ_SCOPE] {
        if !authority.has_scope(session, scope) {
            return scope_denied(id, scope);
        }
    }
    let (Some(command_id), Some(project_id)) =
        (payload["commandId"].as_str(), payload["projectId"].as_str())
    else {
        return exit(id, None);
    };
    // Node answers its clients with this text, whatever stopped the launch.
    if super::project_clones::refusal(authority.dir(), project_id).is_some() {
        return failure(
            id,
            json!({"_tag":"OrchestrationV2ThreadLaunchError","commandId":command_id,
                "projectId":project_id,"message":"Failed to launch thread"}),
        );
    }
    let launched = crate::provider_jobs::launch_browser(authority.dir(), payload, || {
        authority.has_scope(session, OPERATE_SCOPE) && authority.has_scope(session, READ_SCOPE)
    });
    let result = launched.and_then(|launched| {
        let thread_id = launched["threadId"]
            .as_str()
            .ok_or("Missing launched thread")?;
        let mut snapshot = thread_detail::snapshot(authority.dir(), thread_id, false)?
            .ok_or("Missing launched thread projection")?;
        Ok(
            json!({"threadId":thread_id,"projection":snapshot["projection"].take(),
            "resumed":false,"sequence":launched["sequence"]}),
        )
    });
    if !authority.has_scope(session, READ_SCOPE) {
        return read_denied(id);
    }
    match result {
        Ok(result) => exit(id, Some(result)),
        Err(error) => {
            let message = error.to_string();
            let taken = message == crate::provider_jobs::THREAD_ID_TAKEN;
            let mut cause = json!({"_tag":"OrchestrationV2ThreadLaunchError",
                "commandId":command_id,"projectId":project_id,"message":message});
            if taken {
                cause["threadIdTaken"] = true.into();
            }
            failure(id, cause)
        }
    }
}

/// `scheduledTasks.upsert`, `setEnabled`, `delete`, `runNow`, `rotateWebhookToken`,
/// `listWebhookDeliveries` and `getWebhookDelivery`: all need the operate scope.
fn edit_automation(
    authority: &auth::Authority,
    session: &str,
    id: &RpcId,
    tag: &str,
    payload: &Value,
) -> Value {
    if !authority.has_scope(session, OPERATE_SCOPE) {
        return scope_denied(id, OPERATE_SCOPE);
    }
    match scheduled_tasks::call(authority.dir(), tag, payload) {
        Some(Ok(value)) => exit(id, Some(value)),
        Some(Err(error)) => failure(id, error.wire()),
        None => exit(id, None),
    }
}

fn dispatch_command(
    authority: &auth::Authority,
    session: &str,
    id: &RpcId,
    payload: &Value,
) -> Value {
    if !authority.has_scope(session, OPERATE_SCOPE) {
        return scope_denied(id, OPERATE_SCOPE);
    }
    let (Some(command_id), Some(command_type)) =
        (payload["commandId"].as_str(), payload["type"].as_str())
    else {
        return exit(id, None);
    };
    let authorized = || authority.has_scope(session, OPERATE_SCOPE);
    let dispatched = if matches!(command_type, "thread.settle" | "thread.unsettle") {
        crate::provider_jobs::settlement::dispatch(authority.dir(), payload, authorized, |thread| {
            authority.terminals.close_on_settle(thread);
        })
    } else if command_type == "thread.delete" {
        crate::provider_jobs::delete::dispatch(authority.dir(), payload, authorized, |thread| {
            authority.release_deleted_thread(thread)
        })
    } else {
        crate::provider_jobs::dispatch_browser_command(authority.dir(), payload, authorized)
    };
    if !authority.has_scope(session, OPERATE_SCOPE) {
        return scope_denied(id, OPERATE_SCOPE);
    }
    match dispatched {
        Ok(value) => exit(id, Some(json!({"sequence":value["sequence"]}))),
        Err(error) => failure(
            id,
            json!({"_tag":"OrchestrationV2DispatchCommandError",
            "commandId":command_id,"commandType":command_type,"message":error.to_string()}),
        ),
    }
}

fn workflow_cancel(authority: &auth::Authority, session: &str, id: &RpcId, payload: &Value) -> Value {
    if !authority.has_scope(session, OPERATE_SCOPE) {
        return scope_denied(id, OPERATE_SCOPE);
    }
    let Some(run) = payload["runId"].as_str() else {
        return exit(id, None);
    };
    let reason = payload.get("reason").and_then(Value::as_str);
    if reason.is_none() && payload.get("reason").is_some() {
        return exit(id, None);
    }
    match crate::mcp_server::workflow_cancel(authority.dir(), run, reason, Some(&authority.workflows)) {
        Ok(()) => exit(id, Some(Value::Null)),
        Err(message) => failure(id, json!({"_tag":"WorkflowRequestError","message":message})),
    }
}

fn workflow_definitions(authority: &auth::Authority, session: &str, id: &RpcId, input: &Value) -> Value {
    use crate::workflow_host::definitions;
    let (dir, payload) = (authority.dir(), &input["payload"]);
    if input["tag"] == "workflows.getDefinition" {
        if !authority.has_scope(session, "filesystem:read") {
            return scope_denied(id, "filesystem:read");
        }
        return exit(id, Some(definitions::read(dir)));
    }
    if !authority.has_scope(session, "terminal:operate") {
        return scope_denied(id, "terminal:operate");
    }
    let Some(name) = payload["name"].as_str() else {
        return exit(id, None);
    };
    let result = if input["tag"] == "workflows.saveDefinition" {
        let Some(source) = payload["source"].as_str() else {
            return exit(id, None);
        };
        definitions::save(dir, &authority.workflows, name, source)
    } else {
        definitions::remove(dir, &authority.workflows, name)
    };
    exit(id, Some(result))
}

/// `workflows.answer` and `workflows.resume`, both handled by the workflow engine.
fn workflow_act(authority: &auth::Authority, session: &str, id: &RpcId, request: &Value) -> Value {
    if !authority.has_scope(session, OPERATE_SCOPE) {
        return scope_denied(id, OPERATE_SCOPE);
    }
    let payload = &request["payload"];
    let Some(run) = payload["runId"].as_str() else {
        return exit(id, None);
    };
    let call = if request["tag"] == "workflows.resume" {
        json!({"action": "resume", "runId": run})
    } else {
        let (Some(name), Some(choice)) = (payload["name"].as_str(), payload["choice"].as_str()) else {
            return exit(id, None);
        };
        let mut value = json!({"choice": choice});
        match payload.get("reason") {
            None => {}
            Some(Value::String(reason)) => value["reason"] = reason.as_str().into(),
            Some(_) => return exit(id, None),
        }
        json!({
            "action": "answer", "runId": run, "name": name, "value": value,
            "answeredBy": {"label": authority.client_session_label(session), "sessionId": session},
        })
    };
    let result = authority.workflows.call(authority.dir(), call).and_then(|done| {
        done.map(|_| ()).ok_or_else(|| {
            "This server defines no workflows yet. Add a file to the workflows folder of its T3 home.".into()
        })
    });
    match result {
        Ok(()) => exit(id, Some(Value::Null)),
        Err(message) => failure(id, json!({"_tag":"WorkflowRequestError","message":message})),
    }
}

fn force_stop_thread(
    authority: &auth::Authority,
    session: &str,
    id: &RpcId,
    payload: &Value,
    codex: &crate::provider_run::CodexPool,
) -> Value {
    let authorized = || authority.has_scope(session, OPERATE_SCOPE);
    if !authorized() {
        return scope_denied(id, OPERATE_SCOPE);
    }
    let result = crate::provider_jobs::force_stop(authority.dir(), payload, codex, authorized);
    if !authorized() {
        return scope_denied(id, OPERATE_SCOPE);
    }
    match result {
        Ok(Some(value)) => exit(id, Some(value)),
        result => {
            let mut error = json!({
                "_tag": "OrchestrationV2ForceStopThreadError",
                "threadId": payload["threadId"]
            });
            match result {
                Ok(None) => error["reason"] = "superseded".into(),
                Err(cause) => error["cause"] = cause.to_string().into(),
                Ok(Some(_)) => unreachable!(),
            }
            failure(id, error)
        }
    }
}

fn stop_workflow(authority: &auth::Authority, session: &str, id: &RpcId, payload: &Value) -> Value {
    if !authority.has_scope(session, OPERATE_SCOPE) {
        return scope_denied(id, OPERATE_SCOPE);
    }
    let (Some(thread), Some(subagent)) = (payload["threadId"].as_str(), payload["subagentId"].as_str()) else {
        return exit(id, None);
    };
    let reason = crate::provider_jobs::stop_workflow::stop_workflow(authority.dir(), thread, subagent);
    failure(
        id,
        json!({"_tag":"OrchestrationV2StopWorkflowError","threadId":thread,"subagentId":subagent,"reason":reason}),
    )
}

fn workflow_read(authority: &auth::Authority, sid: &str, id: &RpcId, input: &Value) -> Value {
    if !authority.has_scope(sid, READ_SCOPE) {
        return read_denied(id);
    }
    let payload = &input["payload"];
    let run = payload["runId"].as_str();
    let result = if input["tag"] == "workflows.about" {
        crate::mcp_server::workflows_about(authority.dir(), payload)
    } else if let Some(run) = run {
        crate::mcp_server::workflow_run_detail(authority.dir(), run)
    } else {
        return exit(id, None);
    };
    if !authority.has_scope(sid, READ_SCOPE) {
        return read_denied(id);
    }
    match result {
        Ok(value) => exit(id, Some(value)),
        Err(message) => {
            let message = if run
                .is_some_and(|run| message == format!("Workflow run {run} was not found."))
                || message == crate::mcp_server::WORKFLOWS_OFF
                || message == crate::mcp_server::INVALID_WORKFLOW_SUBJECT
            {
                message
            } else {
                "Unable to read workflows.".into()
            };
            failure(id, json!({"_tag":"WorkflowRequestError","message":message}))
        }
    }
}
/// `cloud.installRelayClient`: Node's progress events, then `complete` with the client.
fn install_relay_client(
    authority: &auth::Authority,
    session: &str,
    id: &RpcId,
    span: Span,
    frames: &tokio::sync::mpsc::UnboundedSender<(RpcId, Value, bool)>,
) {
    let chunk = |event| {
        let frame = json!({"_tag":"Chunk","requestId":id,"values":[event]});
        let _ = frames.send((id.clone(), frame, false));
    };
    let reply = if !authority.has_scope(session, "relay:write") {
        scope_denied(id, "relay:write")
    } else {
        let installed = crate::connect_cli::install_with_progress(authority.dir(), &mut |stage| {
            chunk(json!({"type":"progress","stage":stage}));
        });
        match installed {
            Ok(status) => {
                chunk(json!({"type":"complete","status":status}));
                exit(id, Some(Value::Null))
            }
            Err(error) => failure(
                id,
                json!({"_tag":"RelayClientInstallFailedError","reason":error.reason,"message":error.message}),
            ),
        }
    };
    span.finish(observability::reply_exit(&reply));
    let _ = frames.send((id.clone(), reply, true));
}
fn git_action(
    authority: &auth::Authority,
    session: &str,
    id: &RpcId,
    payload: &Value,
    span: Span,
    frames: &tokio::sync::mpsc::UnboundedSender<(RpcId, Value, bool)>,
) {
    let reply = if authority.has_scope(session, OPERATE_SCOPE) {
        let project = authority.project_of(payload);
        let result = super::git_stacked::run(
            authority.dir(),
            project.as_deref(),
            payload,
            &mut |event| {
                let frame = json!({"_tag":"Chunk","requestId":id,"values":[event]});
                let _ = frames.send((id.clone(), frame, false));
            },
        );
        authority.git_refs.invalidate();
        super::git_pr::forget(payload["cwd"].as_str().unwrap_or_default());
        subscriptions::repository_changed();
        match result {
            Ok(()) => exit(id, Some(Value::Null)),
            Err(cause) => failure(id, cause),
        }
    } else {
        scope_denied(id, OPERATE_SCOPE)
    };
    span.finish(observability::reply_exit(&reply));
    let _ = frames.send((id.clone(), reply, true));
}
struct Pending {
    id: RpcId,
    canceled: Arc<std::sync::atomic::AtomicBool>,
    /// The task's value is the whole reply frame rather than the success value.
    framed: bool,
    task: tokio::task::JoinHandle<Option<Value>>,
    /// Ends when the task answers, or as interrupted if the call is dropped first.
    span: Span,
}
impl Drop for Pending {
    fn drop(&mut self) {
        self.canceled
            .store(true, std::sync::atomic::Ordering::Release);
    }
}
static MODEL_REQUESTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);
fn reply_frame(reply: Value) -> Message {
    Message::Text(reply.to_string().into())
}

async fn process(
    authority: Arc<auth::Authority>,
    config: Arc<Value>,
    lifecycle: lifecycle::Lifecycle,
    sid: String,
    mut socket: WebSocket,
    connection: &Span,
    http_sources: bool,
    codex: Arc<crate::provider_run::CodexPool>,
    connector: Arc<crate::connect_cli::reachability::ConnectorState>,
) {
    let activity = authority.activity.connect();
    let profile_reporter = authority.previews.reporter();
    let mut pending: Option<Pending> = None;
    let mut updating: Option<update::Update> = None;
    let mut streams = subscriptions::Subscriptions::new(lifecycle, http_sources);
    let (find_frames, mut find_results) = tokio::sync::mpsc::unbounded_channel();
    let mut commits = crate::provider_jobs::projection_commits();
    let mut saves: Option<tokio::sync::watch::Receiver<std::time::Instant>> = None;
    // Frames of running git actions; the flag marks an action's last one.
    let (action_frames, mut action_results) = tokio::sync::mpsc::unbounded_channel();
    let mut actions = std::collections::BTreeSet::<RpcId>::new();
    let mut timer = tokio::time::interval(Duration::from_millis(500));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        if !streams.has_shell() {
            saves = None;
        } else if saves.is_none() {
            saves = Some(authority.database_commits());
        }
        if streams.needs_refresh() {
            if !streams
                .update(&authority, &config, &sid, &mut socket, true)
                .await
            {
                break;
            }
        }
        let message = tokio::select! {
            wake = streams.wake() => match wake {
                None => break,
                Some(None) => continue,
                Some(Some(frame)) => {
                    if socket.send(reply_frame(frame)).await.is_err() { break; }
                    continue;
                }
            },
            Ok(())=async{saves.as_mut().unwrap().changed().await}, if saves.is_some()=> {
                let seen = *saves.as_mut().unwrap().borrow_and_update();
                streams.mark_shell_dirty(seen);
                continue;
            }
            commit=commits.recv(), if streams.has_threads()=> {
                match commit {
                    Ok(thread) => streams.mark_dirty(Some(&thread)),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => streams.mark_dirty(None),
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
                continue;
            }
            _=timer.tick()=> {
                let a=authority.clone();let id=sid.clone();
                if !tokio::task::spawn_blocking(move||a.still_active(&id)).await.unwrap_or(false){break}
                if !streams.update(&authority, &config, &sid, &mut socket, false).await {break}
                continue;
            }
            outcome=async{(&mut pending.as_mut().unwrap().task).await}, if pending.is_some()=>{
                let active=pending.take().unwrap();
                if !active.canceled.load(std::sync::atomic::Ordering::Acquire) {
                    let value=outcome.ok().flatten();
                    let reply=match value {
                        Some(frame) if active.framed => frame,
                        value => exit(&active.id, value),
                    };
                    active.span.finish(observability::reply_exit(&reply));
                    if socket.send(reply_frame(reply)).await.is_err(){break}
                }
                continue;
            }
            outcome=async{updating.as_mut().unwrap().next().await},
                if updating.as_ref().is_some_and(update::Update::can_reply)=>{
                let (reply, finished)=updating.as_mut().unwrap().respond(outcome);
                if finished { updating = None; }
                if socket.send(reply_frame(reply)).await.is_err(){break}
                continue;
            }
            Some((id, frame))=find_results.recv()=> {
                if let Some(reply) = streams.find_reply(&id, frame)
                    && socket.send(reply_frame(reply)).await.is_err()
                {
                    break;
                }
                continue;
            }
            Some((id, frame, last))=action_results.recv()=> {
                // An interrupted call's action runs on, unanswered.
                let listening = if last { actions.remove(&id) } else { actions.contains(&id) };
                if listening && socket.send(reply_frame(frame)).await.is_err() {
                    break;
                }
                continue;
            }
            message=socket.recv()=>message
        };
        let body = match message {
            Some(Ok(Message::Text(s))) => s.to_string(),
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
            _ => break,
        };
        let Ok(input) = serde_json::from_str::<Value>(&body) else {
            break;
        };
        // The span of the RPC call this pass of the loop answers.
        let mut rpc = Span::none();
        let output = match input["_tag"].as_str() {
            Some("Ping") => json!({"_tag":"Pong"}),
            Some("Interrupt") => {
                let Some(id) = RpcId::parse(&input["requestId"]) else {
                    continue;
                };
                if let Some(reply) = streams.interrupt(&id) {
                    if socket
                        .send(Message::Text(reply.to_string().into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                if let Some(p) = &pending
                    && p.id == id
                {
                    p.canceled.store(true, std::sync::atomic::Ordering::Release);
                }
                if actions.remove(&id) {
                    let reply = json!({"_tag":"Exit","requestId":id,"exit":{"_tag":"Failure","cause":[{"_tag":"Interrupt","fiberId":null}]}});
                    if socket.send(reply_frame(reply)).await.is_err() {
                        break;
                    }
                }
                if updating.as_ref().is_some_and(|update| update.id == id) {
                    // Dropping the subscription leaves the accepted update running.
                    let update = updating.take().unwrap();
                    let reply = json!({"_tag":"Exit","requestId":update.id,"exit":{"_tag":"Failure","cause":[{"_tag":"Interrupt","fiberId":null}]}});
                    if socket.send(reply_frame(reply)).await.is_err() {
                        break;
                    }
                }
                continue;
            }
            Some("Ack") => {
                if let Some(id) = RpcId::parse(&input["requestId"]) {
                    streams.ack(&id);
                    if let Some(update) = &mut updating
                        && update.id == id
                        && update.acknowledge()
                    {
                        updating = None;
                        let reply = exit(&id, Some(Value::Null));
                        if socket
                            .send(Message::Text(reply.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                }
                continue;
            }
            Some("Request") => {
                let Some(id) = RpcId::parse(&input["id"]) else {
                    break;
                };
                let id = &id;
                if streams.contains(id)
                    || pending.as_ref().is_some_and(|p| &p.id == id)
                    || actions.contains(id)
                    || updating.as_ref().is_some_and(|update| &update.id == id)
                {
                    break;
                }
                if let Some(method) = input["tag"].as_str() {
                    rpc = observability::rpc_span(method, connection);
                }
                // Answered while the launch it cancels is still out.
                if input["tag"] == "worktreeSetup.cancel" && input["payload"].is_object() {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.clone();
                    let thread = input["payload"]["threadId"].as_str().unwrap_or_default().to_owned();
                    let reply = tokio::task::spawn_blocking(move || {
                        if !a.has_scope(&session, OPERATE_SCOPE) {
                            return scope_denied(&request_id, OPERATE_SCOPE);
                        }
                        let cancelled = crate::worktree_setup::cancel(&thread);
                        exit(&request_id, Some(json!({"cancelled":cancelled})))
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None));
                    if socket.send(reply_frame(reply)).await.is_err() {
                        break;
                    }
                    continue;
                }
                if input["tag"] == "server.listTextGeneratorModels"
                    && pending.is_none()
                    && let Ok(permit) = MODEL_REQUESTS.try_acquire()
                {
                    let a = authority.clone();
                    let session = sid.clone();
                    let payload = input["payload"].clone();
                    let canceled = Arc::new(std::sync::atomic::AtomicBool::new(false));
                    let stop = canceled.clone();
                    let task = tokio::task::spawn_blocking(move || {
                        let _permit = permit;
                        let permitted = || {
                            !stop.load(std::sync::atomic::Ordering::Acquire)
                                && a.has_scope(&session, "settings:write")
                        };
                        let value = super::models::list(a.dir(), payload, permitted).ok()?;
                        permitted().then_some(value)
                    });
                    pending = Some(Pending {
                        id: id.clone(),
                        canceled,
                        framed: false,
                        task,
                        span: std::mem::take(&mut rpc),
                    });
                    continue;
                }
                // A manual run dispatches a provider turn, which can take a while: the socket keeps
                // reading frames meanwhile. A second one while this is out runs inline below.
                if input["tag"] == "scheduledTasks.runNow" && pending.is_none() {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.clone();
                    let payload = input["payload"].clone();
                    let canceled = Arc::new(std::sync::atomic::AtomicBool::new(false));
                    let task = tokio::task::spawn_blocking(move || {
                        let reply = edit_automation(
                            &a,
                            &session,
                            &request_id,
                            "scheduledTasks.runNow",
                            &payload,
                        );
                        // The run is already out; an answer is still only for a session that may operate.
                        Some(if a.has_scope(&session, OPERATE_SCOPE) {
                            reply
                        } else {
                            scope_denied(&request_id, OPERATE_SCOPE)
                        })
                    });
                    pending = Some(Pending {
                        id: id.clone(),
                        canceled,
                        framed: true,
                        task,
                        span: std::mem::take(&mut rpc),
                    });
                    continue;
                }
                if input["tag"] == "git.runStackedAction" {
                    actions.insert(id.clone());
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.clone();
                    let payload = input["payload"].clone();
                    let frames = action_frames.clone();
                    let span = std::mem::take(&mut rpc);
                    tokio::task::spawn_blocking(move || {
                        git_action(&a, &session, &request_id, &payload, span, &frames)
                    });
                    continue;
                }
                if input["tag"] == "cloud.installRelayClient" {
                    actions.insert(id.clone());
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.clone();
                    let frames = action_frames.clone();
                    let span = std::mem::take(&mut rpc);
                    tokio::task::spawn_blocking(move || {
                        install_relay_client(&a, &session, &request_id, span, &frames)
                    });
                    continue;
                }
                // Probing candidate executables can take seconds each: the socket keeps reading.
                if input["tag"] == "cloud.getRelayClientStatus" {
                    actions.insert(id.clone());
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.clone();
                    let frames = action_frames.clone();
                    let span = std::mem::take(&mut rpc);
                    tokio::task::spawn_blocking(move || {
                        let reply = if a.has_scope(&session, "relay:read") {
                            exit(&request_id, Some(crate::connect_cli::relay_client(a.dir())))
                        } else {
                            scope_denied(&request_id, "relay:read")
                        };
                        span.finish(observability::reply_exit(&reply));
                        let _ = frames.send((request_id, reply, true));
                    });
                    continue;
                }
                // A launch can spend a while fetching and checking out: the socket keeps reading
                // frames and sending `subscribeWorktreeSetup` snapshots meanwhile.
                if input["tag"] == "orchestration.launchThread" && pending.is_none() {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.clone();
                    let payload = input["payload"].clone();
                    let task = tokio::task::spawn_blocking(move || {
                        Some(launch_thread(&a, &session, &request_id, &payload))
                    });
                    pending = Some(Pending {
                        id: id.clone(),
                        canceled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                        framed: true,
                        task,
                        span: std::mem::take(&mut rpc),
                    });
                    continue;
                }
                if let Some(tag @ ("peerLinks.threadHistoryPage" | "peerLinks.threadItem")) = input["tag"].as_str()
                    && pending.is_none()
                {
                    // The linked environment can take a while to answer: the socket keeps reading frames.
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.clone();
                    let payload = input["payload"].clone();
                    let history = tag == "peerLinks.threadHistoryPage";
                    let task = tokio::task::spawn_blocking(move || {
                        Some(peer_thread_read(&a, &session, &request_id, history, &payload))
                    });
                    pending = Some(Pending {
                        id: id.clone(),
                        canceled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                        framed: true,
                        task,
                        span: std::mem::take(&mut rpc),
                    });
                    continue;
                }
                if let Some(method @ ("provider.auth.logout" | "provider.auth.removeMethod" | "provider.auth.start" | "provider.auth.complete" | "provider.auth.cancel" | "provider.auth.respond")) = input["tag"].as_str() {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.clone();
                    let payload = input["payload"].clone();
                    let method = method.to_owned();
                    let codex = codex.clone();
                    tokio::task::spawn_blocking(move || {
                        provider_auth::mutate(&a, &session, &request_id, &payload, &method, &codex)
                    }).await.unwrap_or_else(|_| exit(id, None))
                } else if let Some(method @ ("provider.chatgpt.reconnect-profile" | "provider.chatgpt.import-profile")) = input["tag"].as_str() {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.clone();
                    let payload = input["payload"].clone();
                    let method = method.to_owned();
                    let codex = codex.clone();
                    tokio::task::spawn_blocking(move || {
                        provider_auth::transfer(&a, &session, &request_id, &payload, &method, &codex)
                    }).await.unwrap_or_else(|_| exit(id, None))
                } else if matches!(
                    input["tag"].as_str(),
                    Some(
                        "orchestration.searchThread"
                            | "orchestration.searchThreadStream"
                            | "orchestration.getNativeChildWork"
                    )
                ) {
                    if !authority.has_scope(&sid, READ_SCOPE) {
                        read_denied(id)
                    } else {
                        let a = authority.clone();
                        let payload = input["payload"].clone();
                        let frames = find_frames.clone();
                        let key = id.clone();
                        let method = (input["tag"] == "orchestration.getNativeChildWork")
                            .then_some("nativeChildWork");
                        let refusal = thread_find::error(method, &input["payload"], "");
                        let search = tokio::task::spawn_blocking(move || {
                            a.thread_find.search(a.dir(), method, &payload, move |frame| {
                                let _ = frames.send((key.clone(), frame));
                            })
                        });
                        match search.await {
                            Ok(Ok(search)) => {
                                let unary = input["tag"] != "orchestration.searchThreadStream";
                                streams.start_find(id, search, unary, refusal);
                                rpc.finish(Exit::Success);
                                continue;
                            }
                            Ok(Err(error)) => {
                                failure(id, thread_find::error(method, &input["payload"], &error))
                            }
                            Err(_) => exit(id, None),
                        }
                    }
                } else if input["tag"] == "provider.chatgpt.handoff.subscribe" {
                    if !authority.has_scope(&sid, provider_auth::MANAGE) {
                        scope_denied(id, provider_auth::MANAGE)
                    } else {
                        let a = authority.clone();
                        let session = sid.clone();
                        let payload = input["payload"].clone();
                        match tokio::task::spawn_blocking(move || provider_auth::handoff(&a, &session, &payload)).await {
                            Ok(Ok(handoff)) => {
                                streams.start_handoff(id, handoff);
                                rpc.finish(Exit::Success);
                                continue;
                            }
                            Ok(Err(Some(error))) => failure(id, error),
                            _ => exit(id, None),
                        }
                    }
                } else if let Some(method @ ("provider.install.start" | "provider.install.cancel" | "provider.install.remove")) = input["tag"].as_str() {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.clone();
                    let payload = input["payload"].clone();
                    let operation = match method {
                        "provider.install.start" => "install",
                        "provider.install.remove" => "remove-install",
                        _ => "cancel",
                    };
                    tokio::task::spawn_blocking(move || {
                        provider_install::mutate(&a, &session, &request_id, &payload, operation)
                    }).await.unwrap_or_else(|_| exit(id, None))
                } else if input["tag"] == "server.reportClientActivity" {
                    if !authority.has_scope(&sid, READ_SCOPE) {
                        read_denied(id)
                    } else {
                        match activity.report(&input["payload"]) {
                            Some(()) => exit(id, Some(Value::Null)),
                            None => exit(id, None),
                        }
                    }
                } else if let Some(
                    method @ ("terminal.open" | "terminal.close" | "terminal.write"
                    | "terminal.resize" | "terminal.clear" | "terminal.observe"
                    | "terminal.attach"),
                ) = input["tag"].as_str()
                {
                    let scope = if method == "terminal.observe" {
                        "terminal:read"
                    } else {
                        "terminal:operate"
                    };
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.clone();
                    let payload = input["payload"].clone();
                    let method = method.to_owned();
                    let result = tokio::task::spawn_blocking(move || {
                        if !a.has_scope(&session, scope) {
                            return Err(scope_denied(&request_id, scope));
                        }
                        let result =
                            if matches!(method.as_str(), "terminal.observe" | "terminal.attach") {
                                a.terminals.subscribe(&method, &payload).map(Ok)
                            } else {
                                a.terminals.rpc(&method, &payload).map(Err)
                            };
                        if !a.has_scope(&session, scope) {
                            return Err(scope_denied(&request_id, scope));
                        }
                        result.map_err(|error| {
                            if error.is_null() {
                                exit(&request_id, None)
                            } else {
                                failure(&request_id, error)
                            }
                        })
                    })
                    .await;
                    match result {
                        Ok(Ok(Ok(stream))) => {
                            streams.start_terminal(id, stream, scope);
                            rpc.finish(Exit::Success);
                            continue;
                        }
                        Ok(Ok(Err(value))) => exit(id, Some(value)),
                        Ok(Err(reply)) => reply,
                        Err(_) => exit(id, None),
                    }
                } else if let Some(
                    method @ ("filesystem.getMetadata"
                    | "projects.readFile"
                    | "workspace.listFolders"
                    | "workspace.scanFolders"
                    | "workspace.taskFolder"
                    | "server.getProviderRuntimeModeLimits"
                    | "server.discoverSourceControl"
                    | "server.upsertKeybinding"
                    | "server.removeKeybinding"
                    | "server.runStorageCleanup"
                    | "agentSessions.scan"
                    | "agentSessions.import"),
                ) = input["tag"].as_str()
                {
                    let scope = if matches!(
                        method,
                        "filesystem.getMetadata"
                            | "projects.readFile"
                            | "workspace.listFolders"
                            | "workspace.scanFolders"
                            | "workspace.taskFolder"
                    ) {
                        "filesystem:read"
                    } else if method.ends_with("Keybinding") || method == "server.runStorageCleanup" {
                        "settings:write"
                    } else if method == "agentSessions.import" {
                        OPERATE_SCOPE
                    } else {
                        READ_SCOPE
                    };
                    let a = authority.clone();
                    let session = sid.clone();
                    let payload = input["payload"].clone();
                    let method = method.to_owned();
                    let request_id = id.clone();
                    tokio::task::spawn_blocking(move || {
                        if !a.has_scope(&session, scope) { return scope_denied(&request_id, scope); }
                        let result = match method.as_str() {
                            "filesystem.getMetadata" => workspace_files::get_metadata(a.dir(), &payload),
                            "projects.readFile" => workspace_files::read_file(a.dir(), &payload),
                            "workspace.listFolders" => match payload["projectId"].as_str() {
                                Some(project_id) if !project_id.trim().is_empty() => a
                                    .read_state(|db| crate::project_cli::workspace_folder_projection(db, project_id))
                                    .ok()
                                    .and_then(|projection| crate::project_cli::workspace_folders(projection, &a.workspace_heads).ok())
                                    .ok_or_else(|| json!({"_tag":"WorkspaceFoldersError","operation":"list","detail":"Failed to read project folders."})),
                                _ => Err(Value::Null),
                            },
                            "workspace.scanFolders" => match payload["workspaceRoot"].as_str() {
                                Some(root) if !root.trim().is_empty() => crate::project_cli::scan_folders(root)
                                    .map_err(|detail| json!({"_tag":"WorkspaceFoldersError","operation":"scan","detail":detail})),
                                _ => Err(Value::Null),
                            },
                            "workspace.taskFolder" => match payload["worktreePath"].as_str().map(str::trim) {
                                Some(path) if !path.is_empty() => a
                                    .read_state(|db| crate::project_cli::task_folder(db, std::path::Path::new(path)))
                                    .map(|found| json!({"taskFolder":found}))
                                    .map_err(|_| json!({"_tag":"TaskFolderError","operation":"find","detail":"Failed to read the task folder."})),
                                _ => Err(Value::Null),
                            },
                            "server.getProviderRuntimeModeLimits" => desktop_providers::runtime_mode_limits(a.dir(), &payload),
                            "server.upsertKeybinding" => keybindings::mutate(a.dir(), true, &payload),
                            "server.removeKeybinding" => keybindings::mutate(a.dir(), false, &payload),
                            "agentSessions.scan" => agent_sessions::scan(
                                a.dir(),
                                &agent_sessions::Host::current(a.dir()),
                                a.read_state(|db| {
                                    db.prepare("SELECT project_id, workspace_root FROM projection_projects WHERE deleted_at IS NULL")?
                                        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                                        .collect()
                                })
                                .map_err(|error| error.to_string()),
                            ),
                            "agentSessions.import" => agent_sessions::import(
                                a.dir(),
                                &agent_sessions::Host::current(a.dir()),
                                &payload,
                            ),
                            "server.runStorageCleanup" => Ok(super::storage_cleanup::sweep(a.dir(), "manual", &a.terminals)),
                            _ => Ok(a.source_control_discovery.read(a.dir())),
                        };
                        if !a.has_scope(&session, scope) { return scope_denied(&request_id, scope); }
                        match result {
                            Ok(value) => exit(&request_id, Some(value)),
                            Err(Value::Null) => exit(&request_id, None),
                            Err(error) => failure(&request_id, error),
                        }
                    }).await.unwrap_or_else(|_| exit(id, None))
                } else if let Some(method @ ("workspace.layoutCommands" | "workspace.approveLayoutCommands")) = input["tag"].as_str() {
                    let scope = if method == "workspace.layoutCommands" { "filesystem:read" } else { "terminal:operate" };
                    let a = authority.clone();
                    let session = sid.clone();
                    let payload = input["payload"].clone();
                    let approve = method == "workspace.approveLayoutCommands";
                    let request_id = id.clone();
                    tokio::task::spawn_blocking(move || {
                        if !a.has_scope(&session, scope) { return scope_denied(&request_id, scope); }
                        let result = if approve {
                            layout_commands::approve(a.dir(), &payload)
                        } else {
                            layout_commands::read(a.dir(), &payload)
                        };
                        if !a.has_scope(&session, scope) { return scope_denied(&request_id, scope); }
                        match result {
                            Ok(value) => exit(&request_id, Some(value)),
                            Err(Value::Null) => exit(&request_id, None),
                            Err(error) => failure(&request_id, error),
                        }
                    }).await.unwrap_or_else(|_| exit(id, None))
                } else if let Some(tag @ ("filesystem.browse"
                | "projects.listEntries"
                | "projects.listIgnoredFiles"
                | "projects.searchContents"
                | "projects.searchEntries"
                | "projects.writeFile")) = input["tag"].as_str()
                {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.clone();
                    let tag = tag.to_owned();
                    let payload = input["payload"].clone();
                    tokio::task::spawn_blocking(move || {
                        let scope = if tag == "projects.writeFile" {
                            "filesystem:write"
                        } else {
                            "filesystem:read"
                        };
                        if !a.has_scope(&session, scope) {
                            return scope_denied(&request_id, scope);
                        }
                        let result = workspace_entries::handle(&a, &tag, &payload);
                        if tag == "projects.writeFile" {
                            subscriptions::repository_changed();
                        }
                        match result {
                            Ok(value) => exit(&request_id, Some(value)),
                            Err(Value::Null) => exit(&request_id, None),
                            Err(error) => failure(&request_id, error),
                        }
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if matches!(
                    input["tag"].as_str(),
                    Some("server.getNpmRelease" | "server.checkOtlpEndpoint" | "server.prepareTriage")
                ) {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.clone();
                    let payload = input["payload"].clone();
                    let tag = input["tag"].as_str().unwrap_or_default().to_owned();
                    tokio::task::spawn_blocking(move || {
                        let scope = match tag.as_str() {
                            "server.getNpmRelease" => READ_SCOPE,
                            "server.prepareTriage" => "orchestration:operate",
                            _ => "settings:write",
                        };
                        if !a.has_scope(&session, scope) { return scope_denied(&request_id, scope); }
                        let result = match tag.as_str() {
                            "server.getNpmRelease" => npm_release::get(&payload),
                            "server.prepareTriage" => super::triage::prepare(a.dir(), &payload),
                            _ => otlp_check::check(&payload),
                        };
                        if !a.has_scope(&session, scope) { return scope_denied(&request_id, scope); }
                        match result {
                            Ok(value) => exit(&request_id, Some(value)),
                            Err(Value::Null) => exit(&request_id, None),
                            Err(error) => failure(&request_id, error),
                        }
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if matches!(
                    input["tag"].as_str(),
                    Some(
                        "server.updateServer"
                            | "server.updateServerWithProgress"
                            | "server.commitDesktopUpdate"
                    )
                ) {
                    match update::Update::start(&authority, &sid, id, &input, updating.is_some())
                        .await
                    {
                        Ok((operation, initial)) => {
                            updating = Some(operation);
                            if let Some(frame) = initial {
                                frame
                            } else {
                                rpc.finish(Exit::Success);
                                continue;
                            }
                        }
                        Err(reply) => reply,
                    }
                } else if matches!(
                    input["tag"].as_str(),
                    Some(
                        "workflows.subscribe"
                            | "workflows.counts"
                            | "subscribeServerConfig"
                            | "subscribeServerLifecycle"
                            | "subscribeResourceTelemetry"
                            | "orchestration.subscribeShell"
                            | "orchestration.subscribeThread"
                            | "orchestration.subscribeCommandOutput"
                            | "scheduledTasks.subscribe"
                            | "pullRequests.subscribeRefreshes"
                            | "pullRequests.subscribeLinkedThreadRefreshes"
                            | "subscribeVcsStatus"
                            | "subscribeVcsBranch"
                            | "subscribeWorktreeSetup"
                    )
                ) {
                    if streams.start(id, &input) {
                        // A subscription runs on after this; its span records the request.
                        rpc.finish(Exit::Success);
                        continue;
                    }
                    exit(id, None)
                } else if matches!(
                    input["tag"].as_str(),
                    Some(
                        "scheduledTasks.upsert"
                            | "scheduledTasks.setEnabled"
                            | "scheduledTasks.delete"
                            | "scheduledTasks.runNow"
                            | "scheduledTasks.rotateWebhookToken"
                            | "scheduledTasks.listWebhookDeliveries"
                            | "scheduledTasks.getWebhookDelivery"
                    )
                ) {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let tag = input["tag"].as_str().unwrap().to_owned();
                    let payload = input["payload"].clone();
                    tokio::task::spawn_blocking(move || {
                        edit_automation(&a, &session, &request_id, &tag, &payload)
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if matches!(
                    input["tag"].as_str(),
                    Some("orchestration.launchThread" | "orchestration.dispatchCommand")
                ) {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let payload = input["payload"].clone();
                    let launch = input["tag"] == "orchestration.launchThread";
                    tokio::task::spawn_blocking(move || {
                        if launch {
                            launch_thread(&a, &session, &request_id, &payload)
                        } else {
                            dispatch_command(&a, &session, &request_id, &payload)
                        }
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if input["tag"] == "orchestration.forceStopThread" {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let payload = input["payload"].clone();
                    let codex = codex.clone();
                    tokio::task::spawn_blocking(move || {
                        force_stop_thread(&a, &session, &request_id, &payload, &codex)
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if input["tag"] == "orchestration.searchThreads" {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let payload = input["payload"].clone();
                    tokio::task::spawn_blocking(move || {
                        if !a.has_scope(&session, READ_SCOPE) {
                            return read_denied(&request_id);
                        }
                        let search = || -> std::result::Result<Value, Box<dyn std::error::Error + Send + Sync>> {
                            let (matches, older) =
                                crate::mcp_server::client_thread_search(a.dir(), &payload)?;
                            let mut result = json!({"matches":matches});
                            if let Some(ids) = older {
                                let (sequence, threads) = shell::rows(a.dir(), &ids)?;
                                result["snapshotSequence"] = sequence.into();
                                result["threads"] = threads.into();
                            }
                            Ok(result)
                        };
                        match search() {
                            Ok(value) => exit(&request_id, Some(value)),
                            Err(_) => failure(
                                &request_id,
                                json!({
                                    "_tag":"OrchestrationSearchThreadsError",
                                    "message":"Failed to search threads"
                                }),
                            ),
                        }
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if input["tag"] == "orchestration.stopWorkflow" {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let payload = input["payload"].clone();
                    tokio::task::spawn_blocking(move || stop_workflow(&a, &session, &request_id, &payload))
                        .await
                        .unwrap_or_else(|_| exit(id, None))
                } else if input["tag"] == "orchestration.getWorkflowScript" {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let payload = input["payload"].clone();
                    tokio::task::spawn_blocking(move || {
                        if !a.has_scope(&session, READ_SCOPE) {
                            return read_denied(&request_id);
                        }
                        match super::workflow_script::read(&payload) {
                            Some(Ok(value)) => exit(&request_id, Some(value)),
                            Some(Err(error)) => failure(&request_id, error),
                            None => exit(&request_id, None),
                        }
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if input["tag"] == "assets.persistChatAttachments" {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let payload = input["payload"].clone();
                    tokio::task::spawn_blocking(move || {
                        if !a.has_scope(&session, OPERATE_SCOPE) {
                            return scope_denied(&request_id, OPERATE_SCOPE);
                        }
                        match attachments::inline::persist(a.dir(), &payload) {
                            Ok(value) => exit(&request_id, Some(value)),
                            Err(message) => failure(
                                &request_id,
                                json!({"_tag":"PersistChatAttachmentsError","message":message}),
                            ),
                        }
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if matches!(
                    input["tag"].as_str(),
                    Some("attachments.createUploadUrl" | "attachments.delete")
                ) {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let create = input["tag"] == "attachments.createUploadUrl";
                    let payload = input["payload"].clone();
                    tokio::task::spawn_blocking(move || {
                        if !a.has_scope(&session, OPERATE_SCOPE) {
                            return scope_denied(&request_id, OPERATE_SCOPE);
                        }
                        let value = if create {
                            attachments::issue(&a, &session, &payload)
                        } else {
                            attachments::delete(&a, &payload);
                            Some(Value::Null)
                        };
                        exit(&request_id, value)
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if input["tag"] == "assets.createUrl" {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let resource = input["payload"]["resource"].clone();
                    tokio::task::spawn_blocking(move || {
                        let scope = attachments::asset_scope(&resource);
                        if !a.has_scope(&session, scope) {
                            return scope_denied(&request_id, scope);
                        }
                        match attachments::create_url(&a, &session, &resource) {
                            Ok(asset) => exit(&request_id, Some(asset)),
                            Err(error) => failure(&request_id, error),
                        }
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if input["tag"] == "orchestration.getTurnItem" {
                    match (thread_id(&input), input["payload"]["itemId"].as_str()) {
                        (Some(thread_id), Some(item_id)) => {
                            let a = authority.clone();
                            let session = sid.clone();
                            let (request_id, thread_id, item_id) =
                                (id.to_owned(), thread_id.to_owned(), item_id.to_owned());
                            tokio::task::spawn_blocking(move || {
                                if !a.has_scope(&session, READ_SCOPE) {
                                    return read_denied(&request_id);
                                }
                                match thread_detail::turn_item(a.dir(), &thread_id, &item_id) {
                                    Ok(item) if a.has_scope(&session, READ_SCOPE) => {
                                        exit(&request_id, Some(item))
                                    }
                                    Ok(_) => read_denied(&request_id),
                                    Err(_) => missing_thread(&request_id, &thread_id),
                                }
                            })
                            .await
                            .unwrap_or_else(|_| exit(id, None))
                        }
                        _ => exit(id, None),
                    }
                } else if input["tag"] == "tools.list" {
                    let a = authority.clone();
                    let config = config.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let payload = input["payload"].clone();
                    tokio::task::spawn_blocking(move || {
                        if !a.has_scope(&session, READ_SCOPE) {
                            return read_denied(&request_id);
                        }
                        let state = rpc_config::state(a.dir(), false);
                        let providers = rpc_config::snapshot(a.dir(), &config, state);
                        match agent_tools::list(a.dir(), &providers["providers"], &payload) {
                            Ok(tools) => exit(&request_id, Some(tools)),
                            Err(message) => failure(
                                &request_id,
                                json!({"_tag":"AgentToolsListError","message":message}),
                            ),
                        }
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if input["tag"] == "orchestration.getThreadProjection" {
                    if let Some(thread_id) = thread_id(&input) {
                        let a = authority.clone();
                        let session = sid.clone();
                        let (request_id, thread_id) = (id.to_owned(), thread_id.to_owned());
                        tokio::task::spawn_blocking(move || {
                            if !a.has_scope(&session, READ_SCOPE) {
                                return read_denied(&request_id);
                            }
                            let snapshot = thread_detail::snapshot(a.dir(), &thread_id, false);
                            if !a.has_scope(&session, READ_SCOPE) {
                                return read_denied(&request_id);
                            }
                            match snapshot {
                                Ok(Some(mut snapshot)) => {
                                    exit(&request_id, Some(snapshot["projection"].take()))
                                }
                                _ => missing_thread(&request_id, &thread_id),
                            }
                        })
                        .await
                        .unwrap_or_else(|_| exit(id, None))
                    } else {
                        exit(id, None)
                    }
                } else if input["tag"] == "server.refreshProviders"
                    && input["payload"]["limitsOnly"] == true
                {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let instance = input["payload"]["instanceId"].as_str().map(str::to_owned);
                    tokio::task::spawn_blocking(move || {
                        let permitted = || a.has_scope(&session, READ_SCOPE);
                        if !permitted() {
                            return read_denied(&request_id);
                        }
                        std::thread::scope(|scope| {
                            if instance.is_none() {
                                scope.spawn(|| limit_sources::refresh(a.dir(), true, permitted));
                            }
                            scope.spawn(|| {
                                super::usage::refresh_limits(
                                    a.dir(),
                                    instance.as_deref(),
                                    permitted,
                                )
                            });
                        });
                        if !permitted() {
                            return read_denied(&request_id);
                        }
                        exit(&request_id, Some(json!({"providers":[]})))
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if input["tag"] == "server.refreshProviders"
                    && input["payload"]["modelCatalogOnly"] != true
                {
                    // Only the status probe is refreshed: cwd and refreshModels concern workspace
                    // snapshots and model catalogs Rust does not probe. reloadSecrets reads the
                    // probed instances' secrets again, as Node's reloadSecretsAndRefresh.
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let base = config.clone();
                    let instance = input["payload"]["instanceId"].as_str().map(str::to_owned);
                    let usage_commands = input["payload"]["usageLimitsCommand"] == true;
                    let reload_secrets = input["payload"]["reloadSecrets"] == true;
                    tokio::task::spawn_blocking(move || {
                        if !a.has_scope(&session, READ_SCOPE) {
                            return read_denied(&request_id);
                        }
                        if reload_secrets {
                            super::provider_secret_reference::reload(a.dir(), instance.as_deref());
                        }
                        std::thread::scope(|scope| {
                            if instance.is_none() {
                                scope.spawn(|| {
                                    limit_sources::refresh(a.dir(), true, || {
                                        a.has_scope(&session, READ_SCOPE)
                                    })
                                });
                            }
                            scope.spawn(|| {
                                crate::provider_status::refresh(a.dir(), instance.as_deref())
                            });
                        });
                        let diagnostics = a.has_scope(&session, "diagnostics:read");
                        let mut snapshot = rpc_config::snapshot(
                            a.dir(),
                            &base,
                            rpc_config::state(a.dir(), diagnostics),
                        );
                        if usage_commands {
                            let coverage =
                                limit_sources::command_coverage(&limit_sources::current(a.dir()));
                            limit_sources::with_commands(&mut snapshot["providers"], coverage);
                        }
                        if !a.has_scope(&session, READ_SCOPE) {
                            return read_denied(&request_id);
                        }
                        exit(
                            &request_id,
                            Some(json!({"providers":snapshot["providers"].take()})),
                        )
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if let Some(method @ ("provider.mcpSignIn.start" | "provider.mcpSignIn.complete" | "provider.uploadFeedback")) = input["tag"].as_str() {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let payload = input["payload"].clone();
                    let method = method.to_owned();
                    tokio::task::spawn_blocking(move || {
                        let method = method.as_str();
                        let scope = if method == "provider.uploadFeedback" { "orchestration:operate" } else { "providers:manage" };
                        if !a.has_scope(&session, scope) {
                            return scope_denied(&request_id, scope);
                        }
                        let Ok(db) = shell::open(a.dir()) else { return exit(&request_id, None) };
                        failure(&request_id, match method {
                            "provider.uploadFeedback" => provider_session::upload_feedback(&db, &payload),
                            _ => provider_session::mcp_sign_in(&db, &payload, method == "provider.mcpSignIn.complete"),
                        })
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if input["tag"] == "orchestration.subscribePromptSuggestion" {
                    // Rust produces no prompt suggestions, so the stream holds Node's `null` and stays open.
                    if thread_id(&input).is_none() {
                        exit(id, None)
                    } else if !authority.has_scope(&sid, READ_SCOPE) {
                        read_denied(id)
                    } else if streams.start(id, &input) {
                        json!({"_tag":"Chunk","requestId":id,"values":[null]})
                    } else {
                        exit(id, None)
                    }
                } else if input["tag"] == "provider.consumeResetCredit"
                    && input["payload"].get("sourceId").is_some()
                {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let payload = input["payload"].clone();
                    tokio::task::spawn_blocking(move || {
                        const SCOPE: &str = "providers:manage";
                        let permitted = || a.has_scope(&session, SCOPE);
                        if !permitted() {
                            return scope_denied(&request_id, SCOPE);
                        }
                        match limit_sources::consume(a.dir(), &payload, permitted) {
                            Ok(value) => exit(&request_id, Some(value)),
                            Err(error) => failure(&request_id, error),
                        }
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if input["tag"] == "provider.consumeResetCredit" {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let payload = input["payload"].clone();
                    tokio::task::spawn_blocking(move || {
                        const SCOPE: &str = "providers:manage";
                        let permitted = || a.has_scope(&session, SCOPE);
                        if !permitted() {
                            return scope_denied(&request_id, SCOPE);
                        }
                        match super::usage::consume_reset_credit(a.dir(), &payload, &permitted) {
                            Ok(value) => exit(&request_id, Some(value)),
                            Err(error) => failure(&request_id, error),
                        }
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if matches!(
                    input["tag"].as_str(),
                    Some(
                        "server.searchAcpRegistry"
                            | "server.prepareAcpRegistryAgent"
                            | "server.uninstallAcpRegistryManagedBinary"
                            | "server.listAcpRegistrySessions"
                            | "server.deleteAcpRegistrySession"
                            | "server.importAcpRegistrySession"
                            | "server.listAcpRegistryProviders"
                            | "server.setAcpRegistryProvider"
                            | "server.disableAcpRegistryProvider"
                            | "server.logoutAcpRegistry"
                            | "server.acceptAcpRegistryUrlAuth"
                    )
                ) && input["payload"].is_object()
                {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let tag = input["tag"].as_str().unwrap_or_default().to_owned();
                    let payload = input["payload"].clone();
                    let codex = codex.clone();
                    tokio::task::spawn_blocking(move || {
                        let scope = match tag.as_str() {
                            "server.searchAcpRegistry"
                            | "server.listAcpRegistrySessions"
                            | "server.listAcpRegistryProviders" => READ_SCOPE,
                            "server.deleteAcpRegistrySession" | "server.importAcpRegistrySession" => OPERATE_SCOPE,
                            _ => "providers:manage",
                        };
                        let permitted = || a.has_scope(&session, scope);
                        if !permitted() {
                            return scope_denied(&request_id, scope);
                        }
                        let runner = |kind: &str| crate::provider_run::acp_registry::runner_available(kind, &[]);
                        // Node's `providerSessionManager.closeInstance` before a credential change.
                        let stop_sessions = || {
                            payload["instanceId"].as_str().is_some_and(|instance| {
                                crate::provider_jobs::stop_instance_sessions(a.dir(), instance, &codex).is_ok()
                            })
                        };
                        let reply = match tag.as_str() {
                            "server.listAcpRegistrySessions" => acp_registry::list_sessions(a.dir(), &payload, &permitted),
                            "server.deleteAcpRegistrySession" => acp_registry::delete_session(a.dir(), &payload, &permitted),
                            "server.importAcpRegistrySession" => acp_registry::import_session(a.dir(), &payload, &permitted),
                            "server.listAcpRegistryProviders" => acp_registry::list_providers(a.dir(), &payload, &permitted),
                            "server.setAcpRegistryProvider" => {
                                acp_registry::configure_provider(a.dir(), &payload, false, stop_sessions, &permitted)
                            }
                            "server.disableAcpRegistryProvider" => {
                                acp_registry::configure_provider(a.dir(), &payload, true, stop_sessions, &permitted)
                            }
                            "server.logoutAcpRegistry" => acp_registry::logout(a.dir(), &payload, stop_sessions, &permitted),
                            "server.acceptAcpRegistryUrlAuth" => {
                                crate::provider_status::accept_url_auth(a.dir(), &payload)
                            }
                            "server.searchAcpRegistry" => {
                                acp_registry::search(a.dir(), &payload, &acp_registry::fetch_live, &runner)
                            }
                            "server.prepareAcpRegistryAgent" => acp_registry::prepare(
                                a.dir(), &payload, &acp_registry::fetch_live, &runner, &permitted,
                            ),
                            _ => acp_registry::uninstall(a.dir(), &payload),
                        };
                        match reply {
                            Ok(value) => exit(&request_id, Some(value)),
                            Err(Value::Null) => exit(&request_id, None),
                            Err(error) => failure(&request_id, error),
                        }
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if input["tag"] == "server.updateProvider"
                    && input["payload"]["provider"].is_string()
                {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let base = config.clone();
                    let payload = input["payload"].clone();
                    tokio::task::spawn_blocking(move || {
                        const SCOPE: &str = "providers:manage";
                        if !a.has_scope(&session, SCOPE) {
                            return scope_denied(&request_id, SCOPE);
                        }
                        if let Err(error) = crate::provider_status::update::update_provider(a.dir(), &payload) {
                            return failure(&request_id, error);
                        }
                        let diagnostics = a.has_scope(&session, "diagnostics:read");
                        let mut snapshot = rpc_config::snapshot(a.dir(), &base, rpc_config::state(a.dir(), diagnostics));
                        exit(&request_id, Some(json!({"providers":snapshot["providers"].take()})))
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if matches!(
                    input["tag"].as_str(),
                    Some("server.manageVault" | "server.checkSecretSource")
                ) && input["payload"].is_object()
                {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let tag = input["tag"].as_str().unwrap_or_default().to_owned();
                    let payload = input["payload"].clone();
                    tokio::task::spawn_blocking(move || {
                        // As Node's client scopes: reading the vault status needs no scope, a
                        // vault change needs providers:manage, and checking a source both.
                        let scopes: &[&str] = match tag.as_str() {
                            "server.manageVault" if payload["action"] == "status" => &[],
                            "server.manageVault" => &["providers:manage"],
                            _ => &["settings:write", "providers:manage"],
                        };
                        if let Some(scope) = scopes.iter().find(|scope| !a.has_scope(&session, scope)) {
                            return scope_denied(&request_id, scope);
                        }
                        let result = if tag == "server.manageVault" {
                            super::provider_secret_reference::manage_vault_and_refresh(a.dir(), &payload).ok()
                        } else {
                            payload["source"]["provider"].is_string().then(|| {
                                super::provider_secret_reference::check_source(a.dir(), &payload["source"])
                            })
                        };
                        exit(&request_id, result)
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if input["tag"] == "server.updateSettings" {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let base = config.clone();
                    let payload = input["payload"].clone();
                    tokio::task::spawn_blocking(move || {
                        let consent = super::usage::is_consent_request(&payload);
                        let scopes = rpc_config::write_scopes(&payload);
                        let missing_scope = || scopes.iter().copied().find(|scope| !a.has_scope(&session, scope));
                        let authorized = || missing_scope().is_none();
                        if let Some(scope) = missing_scope() { return scope_denied(&request_id, scope); }
                        let result = if consent {
                            super::usage::save_consent(a.dir(), &payload["providerInstanceMutation"], authorized)
                        } else {
                            rpc_config::save_settings(a.dir(), &payload, authorized)
                        };
                        if let Some(scope) = missing_scope() { return scope_denied(&request_id, scope); }
                        // As in getConfig, the reply carries the custom models of the catalog.
                        let state = |settings| json!({"settings":settings,"providers":[]});
                        match result {
                            Ok(mut settings) => {
                                limit_sources::shape_settings(&mut settings, http_sources);
                                exit(&request_id, Some(rpc_config::snapshot(a.dir(), &base, state(settings))["settings"].take()))
                            }
                            Err(cause) => failure(&request_id, cause),
                        }
                    }).await.unwrap_or_else(|_| exit(id, None))
                } else if matches!(
                    input["tag"].as_str(),
                    Some("server.getUsageSummary" | "server.refreshUsageRates")
                ) && input["payload"].is_object()
                {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let refresh = input["tag"] == "server.refreshUsageRates";
                    let payload = input["payload"].clone();
                    tokio::task::spawn_blocking(move || {
                        const SCOPE: &str = "diagnostics:read";
                        if !a.has_scope(&session, SCOPE) {
                            return scope_denied(&request_id, SCOPE);
                        }
                        let result = if refresh {
                            Ok(super::usage::refresh_rates(a.dir()))
                        } else {
                            super::usage::summary(a.dir(), &payload)
                        };
                        if !a.has_scope(&session, SCOPE) {
                            return scope_denied(&request_id, SCOPE);
                        }
                        match result {
                            Ok(value) => exit(&request_id, Some(value)),
                            Err(cause) => failure(&request_id, cause),
                        }
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if matches!(
                    input["tag"].as_str(),
                    Some(
                        "orchestration.getThreadFamily"
                            | "orchestration.getThreadTitles"
                            | "orchestration.getThreadLinkMetadata"
                            | "orchestration.getWorktreeThreadIds"
                            | "orchestration.getOlderSettledThreads"
                            | "orchestration.getTurnDiff"
                            | "orchestration.getFullThreadDiff"
                    )
                ) {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let tag = input["tag"].as_str().unwrap().to_owned();
                    let payload = input["payload"].clone();
                    tokio::task::spawn_blocking(move || {
                        if !a.has_scope(&session, READ_SCOPE) {
                            return read_denied(&request_id);
                        }
                        let (result, message) = match tag.as_str() {
                            "orchestration.getThreadFamily" => {
                                let Some(thread_id) = payload["threadId"]
                                    .as_str()
                                    .map(str::trim)
                                    .filter(|id| !id.is_empty())
                                else {
                                    return failure(
                                        &request_id,
                                        json!({
                                            "_tag":"OrchestrationV2GetShellSnapshotError",
                                            "message":"Invalid thread identifier"
                                        }),
                                    );
                                };
                                (
                                    shell::family(a.dir(), thread_id),
                                    "Failed to load the thread family",
                                )
                            }
                            "orchestration.getTurnDiff" => (
                                crate::provider_jobs::checkpoint_diff::read(a.dir(), &payload, false),
                                "Failed to load turn diff",
                            ),
                            "orchestration.getFullThreadDiff" => (
                                crate::provider_jobs::checkpoint_diff::read(a.dir(), &payload, true),
                                "Failed to load full thread diff",
                            ),
                            "orchestration.getOlderSettledThreads" => (
                                shell::older_settled(a.dir(), &payload),
                                "Failed to load older settled threads",
                            ),
                            _ => (
                                shell::lookup(a.dir(), &tag, &payload),
                                match tag.as_str() {
                                    "orchestration.getThreadTitles" => {
                                        "Failed to load thread titles"
                                    }
                                    "orchestration.getThreadLinkMetadata" => {
                                        "Failed to load thread link metadata"
                                    }
                                    _ => "Failed to load the worktree's threads",
                                },
                            ),
                        };
                        if !a.has_scope(&session, READ_SCOPE) {
                            return read_denied(&request_id);
                        }
                        match result {
                            Ok(value) => exit(&request_id, Some(value)),
                            Err(_) => failure(
                                &request_id,
                                json!({
                                    "_tag":match tag.as_str() {
                                        "orchestration.getTurnDiff" => "OrchestrationGetTurnDiffError",
                                        "orchestration.getFullThreadDiff" => {
                                            "OrchestrationGetFullThreadDiffError"
                                        }
                                        _ => "OrchestrationV2GetShellSnapshotError",
                                    },
                                    "message":message
                                }),
                            ),
                        }
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if matches!(
                    input["tag"].as_str(),
                    Some(
                        "server.getConfig"
                            | "server.getSettings"
                            | "server.probe"
                            | "orchestration.getArchivedShellSnapshot"
                    )
                ) && input["payload"].is_object()
                {
                    let a = authority.clone();
                    let session = sid.clone();
                    let base = config.clone();
                    let tag = input["tag"].as_str().unwrap().to_owned();
                    let result = tokio::task::spawn_blocking(move || {
                        if !a.has_scope(&session, READ_SCOPE) {
                            return Ok(None);
                        }
                        let value = match tag.as_str() {
                            "server.probe" => json!({"serverTime":rpc_config::server_time()}),
                            "server.getSettings" => rpc_config::get_settings(a.dir()),
                            "orchestration.getArchivedShellSnapshot" => {
                                shell::snapshot(a.dir(), true).map_err(|_| ())?
                            }
                            _ => {
                                let mut state = rpc_config::state(
                                    a.dir(),
                                    a.has_scope(&session, "diagnostics:read"),
                                );
                                limit_sources::shape_settings(&mut state["settings"], http_sources);
                                rpc_config::snapshot(a.dir(), &base, state)
                            }
                        };
                        Ok(a.has_scope(&session, READ_SCOPE).then_some(value))
                    })
                    .await;
                    match result {
                        Ok(Ok(Some(value))) => exit(id, Some(value)),
                        Ok(Ok(None)) => read_denied(id),
                        Ok(Err(())) => failure(
                            id,
                            json!({"_tag":"OrchestrationV2GetShellSnapshotError",
                            "message":"Failed to load archived thread snapshot"}),
                        ),
                        Err(_) => exit(id, None),
                    }
                } else if input["tag"] == "workflows.cancel" {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let payload = input["payload"].clone();
                    tokio::task::spawn_blocking(move || workflow_cancel(&a, &session, &request_id, &payload))
                        .await
                        .unwrap_or_else(|_| exit(id, None))
                } else if input["tag"] == "server.reclaimDatabaseSpace" && input["payload"].is_object() {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    tokio::task::spawn_blocking(move || {
                        const SCOPE: &str = "environment:maintain";
                        if !a.has_scope(&session, SCOPE) {
                            return scope_denied(&request_id, SCOPE);
                        }
                        let restartable = super::database_storage::restartable();
                        match super::database_storage::request_reclaim(a.dir(), restartable) {
                            Ok(()) => {
                                super::database_storage::restart_soon();
                                exit(&request_id, Some(Value::Null))
                            }
                            Err(reason) => failure(
                                &request_id,
                                json!({"_tag":"DatabaseReclaimError","reason":reason}),
                            ),
                        }
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if matches!(
                    input["tag"].as_str(),
                    Some(
                        "workflows.getDefinition"
                            | "workflows.saveDefinition"
                            | "workflows.deleteDefinition"
                    )
                ) {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let request = input.clone();
                    tokio::task::spawn_blocking(move || {
                        workflow_definitions(&a, &session, &request_id, &request)
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if matches!(
                    input["tag"].as_str(),
                    Some("workflows.answer" | "workflows.resume")
                ) {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let request = input.clone();
                    tokio::task::spawn_blocking(move || workflow_act(&a, &session, &request_id, &request))
                        .await
                        .unwrap_or_else(|_| exit(id, None))
                } else if matches!(
                    input["tag"].as_str(),
                    Some("workflows.get" | "workflows.about")
                ) {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let request = input.clone();
                    tokio::task::spawn_blocking(move || {
                        workflow_read(&a, &session, &request_id, &request)
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if matches!(
                    input["tag"].as_str(),
                    Some(
                        "server.getTraceDiagnostics"
                            | "server.getProcessDiagnostics"
                            | "server.getHostResources"
                            | "server.getProcessResourceHistory"
                            | "server.getResourceTelemetryHistory"
                            | "server.retryResourceTelemetry"
                            | "server.signalProcess"
                    )
                ) && input["payload"].is_object()
                {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let tag = input["tag"].as_str().unwrap().to_owned();
                    let payload = input["payload"].clone();
                    tokio::task::spawn_blocking(move || {
                        let required_scope = match tag.as_str() {
                            "server.retryResourceTelemetry" | "server.signalProcess" => {
                                "environment:maintain"
                            }
                            _ => "diagnostics:read",
                        };
                        if !a.has_scope(&session, required_scope) {
                            return scope_denied(&request_id, required_scope);
                        }
                        if tag == "server.retryResourceTelemetry"
                            && !a.has_scope(&session, "diagnostics:read")
                        {
                            return scope_denied(&request_id, "diagnostics:read");
                        }
                        let value = match tag.as_str() {
                            "server.getTraceDiagnostics" => diagnostics::trace_diagnostics(a.dir()),
                            "server.getProcessDiagnostics" => diagnostics::process_diagnostics(),
                            "server.getHostResources" => diagnostics::host_resources(a.dir()),
                            "server.getProcessResourceHistory" => {
                                diagnostics::process_resource_history(&payload)
                            }
                            "server.getResourceTelemetryHistory" => {
                                diagnostics::resource_telemetry_history(&payload)
                            }
                            "server.retryResourceTelemetry" => {
                                diagnostics::retry_resource_telemetry()
                            }
                            "server.signalProcess" => diagnostics::signal_process(&payload),
                            _ => unreachable!(),
                        };
                        if !a.has_scope(&session, required_scope) {
                            return scope_denied(&request_id, required_scope);
                        }
                        exit(&request_id, Some(value))
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if input["tag"] == "peerLinks.subscribeThread" {
                    let a = authority.clone();
                    let session = sid.clone();
                    let permitted = tokio::task::spawn_blocking(move || a.has_scope(&session, READ_SCOPE))
                        .await
                        .unwrap_or(false);
                    if !permitted {
                        read_denied(id)
                    } else if streams.start_relay(id, authority.dir(), &input) {
                        rpc.finish(Exit::Success);
                        continue;
                    } else {
                        exit(id, None)
                    }
                } else if let Some(tag @ ("peerLinks.threadHistoryPage" | "peerLinks.threadItem")) = input["tag"].as_str() {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.clone();
                    let payload = input["payload"].clone();
                    let history = tag == "peerLinks.threadHistoryPage";
                    tokio::task::spawn_blocking(move || {
                        peer_thread_read(&a, &session, &request_id, history, &payload)
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if input["tag"] == "peerLinks.names" && input["payload"].is_object() {
                    let a = authority.clone();
                    let sid = sid.clone();
                    let result = tokio::task::spawn_blocking(move || a.peer_names(&sid).ok())
                        .await
                        .ok()
                        .flatten();
                    exit(id, result)
                } else if let Some(tag @ ("peerLinks.pairClient" | "peerLinks.pairLink")) = input["tag"].as_str()
                    && input["payload"].is_object()
                {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let client = tag == "peerLinks.pairClient";
                    let payload = input["payload"].clone();
                    tokio::task::spawn_blocking(move || {
                        // Handing out access takes holding it: the caller gets back a credential it can spend itself.
                        let held = if client {
                            Vec::new()
                        } else {
                            crate::environment_cli::pair::link_access(&payload)
                                .and_then(crate::environment_cli::access)
                                .unwrap_or_default()
                        };
                        if let Some(scope) = std::iter::once("access:write").chain(held).find(|scope| !a.has_scope(&session, scope)) {
                            return scope_denied(&request_id, scope);
                        }
                        let label = a.client_session_label(&session);
                        let reply = if client {
                            crate::environment_cli::pair::pair_client(a.dir(), &payload, &a.scopes(&session), &label)
                        } else {
                            crate::environment_cli::pair::pair_link(a.dir(), &payload, &label)
                        };
                        match reply {
                            Some(Ok(value)) => exit(&request_id, Some(value)),
                            Some(Err(error)) => failure(&request_id, error),
                            None => exit(&request_id, None),
                        }
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if input["tag"] == "shell.openInEditor" && input["payload"].is_object() {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let payload = input["payload"].clone();
                    tokio::task::spawn_blocking(move || {
                        if !a.has_scope(&session, OPERATE_SCOPE) {
                            return scope_denied(&request_id, OPERATE_SCOPE);
                        }
                        match super::editors::launch(&payload) {
                            Ok(()) => exit(&request_id, Some(Value::Null)),
                            Err(Some(error)) => failure(&request_id, error),
                            Err(None) => exit(&request_id, None),
                        }
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if let Some(tag @ ("threads.moveWorkspace" | "workspace.addTaskFolderRepository")) =
                    input["tag"].as_str().filter(|_| input["payload"].is_object())
                {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let moving = tag == "threads.moveWorkspace";
                    let payload = input["payload"].clone();
                    tokio::task::spawn_blocking(move || {
                        let scope = if moving { OPERATE_SCOPE } else { "source-control:write" };
                        if !a.has_scope(&session, scope) {
                            return scope_denied(&request_id, scope);
                        }
                        let Some(thread) = payload["threadId"].as_str() else {
                            return exit(&request_id, None);
                        };
                        let result = if moving {
                            super::thread_workspace::move_thread(a.dir(), thread, &payload["target"])
                                .map_err(|message| json!({"_tag":"OrchestrationDispatchCommandError","message":message}))
                        } else {
                            let Some(repository) = payload["repositoryPath"].as_str() else {
                                return exit(&request_id, None);
                            };
                            crate::provider_jobs::add_repository(a.dir(), thread, repository, &|| a.has_scope(&session, scope))
                                .map_err(|detail| json!({"_tag":"TaskFolderError","operation":"add-repository","detail":detail}))
                        };
                        match result {
                            Ok(value) => exit(&request_id, Some(value)),
                            Err(error) => failure(&request_id, error),
                        }
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if let Some(
                    tag @ ("projects.ensureScratch"
                    | "projects.createNew"
                    | "projects.createFromThread"),
                ) = input["tag"].as_str()
                {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let tag = tag.to_owned();
                    let payload = input["payload"].clone();
                    tokio::task::spawn_blocking(move || {
                        if !a.has_scope(&session, OPERATE_SCOPE) {
                            return scope_denied(&request_id, OPERATE_SCOPE);
                        }
                        match super::managed_projects::handle(a.dir(), &tag, &payload) {
                            Ok(value) => exit(&request_id, Some(value)),
                            Err(message) => failure(
                                &request_id,
                                json!({"_tag":"OrchestrationDispatchCommandError","message":message}),
                            ),
                        }
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if let Some(tag) = input["tag"]
                    .as_str()
                    .filter(|t| matches!(*t, "peerLinks.list" | "peerLinks.link" | "peerLinks.unlink" | "peerLinks.answerRequest" | "secrets.answerRequest"))
                    .filter(|_| input["payload"].is_object())
                {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let tag = tag.to_owned();
                    let payload = input["payload"].clone();
                    tokio::task::spawn_blocking(move || {
                        // Listing shows who may reach this environment's agents; changing it
                        // hands that access out, as a pairing link does.
                        let scope = match tag.as_str() {
                            "peerLinks.list" => "access:read",
                            "secrets.answerRequest" => OPERATE_SCOPE,
                            _ => "access:write",
                        };
                        if !a.has_scope(&session, scope) {
                            return scope_denied(&request_id, scope);
                        }
                        // A reference has the server read a secret the caller names, as a saved
                        // reference does.
                        if tag == "secrets.answerRequest"
                            && payload["answer"]["type"] == "reference"
                            && !a.has_scope(&session, "providers:manage")
                        {
                            return scope_denied(&request_id, "providers:manage");
                        }
                        let reply = match tag.as_str() {
                            "peerLinks.list" => crate::environment_cli::rpc::list(a.dir()),
                            "peerLinks.link" => crate::environment_cli::rpc::link(a.dir(), &payload),
                            "peerLinks.answerRequest" => crate::provider_jobs::link_request::answer(a.dir(), &payload),
                            "secrets.answerRequest" => crate::provider_jobs::secret_request::answer(a.dir(), &payload),
                            _ => crate::environment_cli::rpc::unlink(a.dir(), &payload),
                        };
                        match reply {
                            Some(Ok(value)) => exit(&request_id, Some(value)),
                            Some(Err(error)) => failure(&request_id, error),
                            None => exit(&request_id, None),
                        }
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if (input["tag"] == "threadHandoff.adopt"
                    || input["tag"] == "threadHandoff.cancel"
                    || input["tag"] == "threadHandoff.options"
                    || input["tag"] == "threadHandoff.start")
                    && input["payload"].is_object()
                {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let payload = input["payload"].clone();
                    let tag = input["tag"].as_str().unwrap_or_default().to_owned();
                    tokio::task::spawn_blocking(move || {
                        use crate::provider_jobs::{
                            thread_handoff::{departure::start, options},
                            thread_import::{adopt, cancel_move},
                        };
                        let (scope, answer): (_, fn(&Path, &Value) -> _) = match tag.as_str() {
                            "threadHandoff.options" => (READ_SCOPE, options),
                            "threadHandoff.adopt" => (OPERATE_SCOPE, adopt),
                            "threadHandoff.start" => (OPERATE_SCOPE, start),
                            _ => (OPERATE_SCOPE, cancel_move),
                        };
                        if !a.has_scope(&session, scope) {
                            return scope_denied(&request_id, scope);
                        }
                        match answer(a.dir(), &payload) {
                            Some(Ok(value)) => exit(&request_id, Some(value)),
                            Some(Err(error)) => failure(&request_id, error),
                            None => exit(&request_id, None),
                        }
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if input["tag"] == "guestShare.create" && input["payload"].is_object() {
                    let host = connector.hostname().await;
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let payload = input["payload"].clone();
                    tokio::task::spawn_blocking(move || {
                        guest_share::create(&a, &session, &request_id, &payload, host.as_deref())
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if let Some(tag @ ("projectClone.start"
                | "projectClone.cancel"
                | "projectClone.retry")) = input["tag"].as_str()
                {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let tag = tag.to_owned();
                    let payload = input["payload"].clone();
                    tokio::task::spawn_blocking(move || {
                        if !a.has_scope(&session, OPERATE_SCOPE) {
                            return scope_denied(&request_id, OPERATE_SCOPE);
                        }
                        match super::project_clones::handle(a.dir(), &tag, &payload) {
                            Ok(value) => exit(&request_id, Some(value)),
                            Err(cause) => failure(&request_id, cause),
                        }
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if input["tag"] == "projects.mutate" && input["payload"].is_object() {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let payload = input["payload"].clone();
                    tokio::task::spawn_blocking(move || {
                        if !a.has_scope(&session, OPERATE_SCOPE) {
                            return scope_denied(&request_id, OPERATE_SCOPE);
                        }
                        let released = |thread: &str| a.release_deleted_thread(thread);
                        match crate::project_cli::mutate_request_releasing(a.dir(), &payload, released) {
                            Ok(value) => exit(&request_id, Some(value)),
                            Err(message) => failure(
                                &request_id,
                                json!({"_tag":"ProjectMutationError","commandId":payload["commandId"],
                                    "message":crate::project_cli::client_message(message)}),
                            ),
                        }
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if let Some(tag) = input["tag"].as_str().filter(|t| {
                    t.starts_with("vcs.") || t.starts_with("git.") || t.starts_with("review.")
                }) {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let tag = tag.to_owned();
                    let payload = input["payload"].clone();
                    let needs_operate = matches!(
                        tag.as_str(),
                        "vcs.init"
                            | "vcs.pull"
                            | "vcs.createWorktree"
                            | "vcs.removeWorktree"
                            | "vcs.createRef"
                            | "vcs.switchRef"
                            | "git.preparePullRequestThread"
                    );
                    tokio::task::spawn_blocking(move || {
                        let scope = if needs_operate {
                            OPERATE_SCOPE
                        } else {
                            READ_SCOPE
                        };
                        if !a.has_scope(&session, scope) {
                            return scope_denied(&request_id, scope);
                        }
                        // `localOnly` asks for what Git already holds.
                        if tag == "vcs.refreshStatus" && payload["localOnly"] != true {
                            subscriptions::refresh_upstream(
                                payload["cwd"].as_str().unwrap_or_default(),
                                &a,
                            );
                        }
                        let result = super::git_vcs::handle(&tag, &payload, &a.git_refs);
                        if needs_operate {
                            a.git_refs.invalidate();
                            super::git_pr::forget(payload["cwd"].as_str().unwrap_or_default());
                        }
                        if needs_operate || tag.starts_with("vcs.refresh") {
                            subscriptions::repository_changed();
                        }
                        match result {
                            Ok(value) => exit(&request_id, Some(value)),
                            Err(cause) => failure(&request_id, cause),
                        }
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if let Some(tag) = input["tag"]
                    .as_str()
                    .filter(|t| t.starts_with("pullRequests."))
                {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let tag = tag.to_owned();
                    let payload = input["payload"].clone();
                    let needs_operate = matches!(
                        tag.as_str(),
                        "pullRequests.setFilesViewed"
                            | "pullRequests.runAction"
                            | "pullRequests.update"
                            | "pullRequests.comment"
                            | "pullRequests.updateComment"
                            | "pullRequests.submitReview"
                            | "pullRequests.replyToThread"
                            | "pullRequests.setThreadResolution"
                            | "pullRequests.setReaction"
                            | "pullRequests.requestReviewers"
                            | "pullRequests.setLabels"
                            | "pullRequests.generateReviewGuide"
                    );
                    tokio::task::spawn_blocking(move || {
                        let scope = if needs_operate {
                            OPERATE_SCOPE
                        } else {
                            READ_SCOPE
                        };
                        if !a.has_scope(&session, scope) {
                            return scope_denied(&request_id, scope);
                        }
                        match super::pull_requests::handle(a.dir(), &tag, &payload) {
                            Ok(value) => exit(&request_id, Some(value)),
                            Err(cause) => failure(&request_id, cause),
                        }
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if let Some(tag) = input["tag"].as_str().filter(|t| {
                    matches!(
                        *t,
                        "issues.list" | "issues.detail" | "issues.comments" | "issues.candidates"
                            | "issues.templates"
                    )
                        || super::issues::rpc::writes(t)
                }) {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let tag = tag.to_owned();
                    let payload = input["payload"].clone();
                    tokio::task::spawn_blocking(move || {
                        let scope = if super::issues::rpc::writes(&tag) {
                            OPERATE_SCOPE
                        } else {
                            READ_SCOPE
                        };
                        if !a.has_scope(&session, scope) {
                            return scope_denied(&request_id, scope);
                        }
                        match super::issues::rpc::handle(a.dir(), &tag, &payload) {
                            Ok(value) => exit(&request_id, Some(value)),
                            Err(cause) => failure(&request_id, cause),
                        }
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if let Some(tag) = input["tag"].as_str().filter(|t| {
                    *t == "issueTrackers.list" || super::issues::trackers::writes(t)
                }) {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let tag = tag.to_owned();
                    let payload = input["payload"].clone();
                    tokio::task::spawn_blocking(move || {
                        let scope = if super::issues::trackers::writes(&tag) {
                            "settings:write"
                        } else {
                            READ_SCOPE
                        };
                        if !a.has_scope(&session, scope) {
                            return scope_denied(&request_id, scope);
                        }
                        match super::issues::trackers::handle(a.dir(), &tag, &payload) {
                            Ok(value) => exit(&request_id, Some(value)),
                            Err(cause) => failure(&request_id, cause),
                        }
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if input["tag"] == "issues.linkedThreads" {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let payload = input["payload"].clone();
                    tokio::task::spawn_blocking(move || {
                        if !a.has_scope(&session, READ_SCOPE) {
                            return scope_denied(&request_id, READ_SCOPE);
                        }
                        match crate::provider_jobs::issue_links::linked_threads(a.dir(), &payload) {
                            Ok(value) => exit(&request_id, Some(value)),
                            Err(_) => failure(
                                &request_id,
                                json!({"_tag":"IssueOperationError","operation":"linkedThreads",
                                    "detail":"Could not load linked threads."}),
                            ),
                        }
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if let Some(tag) = input["tag"]
                    .as_str()
                    .filter(|t| t.starts_with("sourceControl."))
                {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let tag = tag.to_owned();
                    let payload = input["payload"].clone();
                    let needs_operate = matches!(
                        tag.as_str(),
                        "sourceControl.cloneRepository"
                            | "sourceControl.publishRepository"
                            | "sourceControl.star"
                    );
                    let signs_in = matches!(
                        tag.as_str(),
                        "sourceControl.signInStart"
                            | "sourceControl.signInWait"
                            | "sourceControl.signInCancel"
                    );
                    tokio::task::spawn_blocking(move || {
                        let scope = if signs_in {
                            "settings:write"
                        } else if needs_operate {
                            OPERATE_SCOPE
                        } else {
                            READ_SCOPE
                        };
                        if !a.has_scope(&session, scope) {
                            return scope_denied(&request_id, scope);
                        }
                        match super::source_control::handle(a.dir(), &tag, &payload) {
                            Ok(value) => exit(&request_id, Some(value)),
                            Err(cause) => failure(&request_id, cause),
                        }
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if let Some(tag) = input["tag"].as_str().filter(|t| t.starts_with("mcpApps.")) {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let tag = tag.to_owned();
                    let payload = input["payload"].clone();
                    let scope = if matches!(tag.as_str(), "mcpApps.callTool" | "mcpApps.updateModelContext") {
                        OPERATE_SCOPE
                    } else {
                        READ_SCOPE
                    };
                    tokio::task::spawn_blocking(move || {
                        if !a.has_scope(&session, scope) {
                            return scope_denied(&request_id, scope);
                        }
                        match super::mcp_apps::handle(a.dir(), &tag, &payload) {
                            Ok(value) => exit(&request_id, Some(value)),
                            Err(Value::Null) => exit(&request_id, None),
                            Err(cause) => failure(&request_id, cause),
                        }
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if input["tag"] == "preview.reportProfiles" {
                    if !authority.has_scope(&sid, "preview:operate") {
                        scope_denied(id, "preview:operate")
                    } else {
                        match profile_reporter.report(authority.dir(), &input["payload"]) {
                            Ok(value) => exit(id, Some(value)),
                            Err(_) => exit(id, None),
                        }
                    }
                } else if let Some((tag, scope)) = input["tag"]
                    .as_str()
                    .and_then(|tag| Some((tag.to_owned(), preview_sessions::scope(tag)?)))
                {
                    let a = authority.clone();
                    let session = sid.clone();
                    let request_id = id.to_owned();
                    let payload = input["payload"].clone();
                    tokio::task::spawn_blocking(move || {
                        if !a.has_scope(&session, scope) {
                            return scope_denied(&request_id, scope);
                        }
                        let result = if tag == "preview.clearProfile" {
                            preview_sessions::clear_profile(a.dir(), &payload)
                        } else {
                            a.previews.call(&tag, &payload)
                        };
                        match result {
                            Ok(value) => exit(&request_id, Some(value)),
                            Err(Value::Null) => exit(&request_id, None),
                            Err(cause) => failure(&request_id, cause),
                        }
                    })
                    .await
                    .unwrap_or_else(|_| exit(id, None))
                } else if streams.start_desktop(id, &input, &authority) {
                    rpc.finish(Exit::Success);
                    continue;
                } else {
                    exit(id, None)
                }
            }
            _ => break,
        };
        rpc.finish(observability::reply_exit(&output));
        if socket.send(reply_frame(output)).await.is_err() {
            break;
        }
    }
    let _ = socket.send(Message::Close(None)).await;
}

#[cfg(test)]
mod scope_tests {
    use super::*;

    #[test]
    fn legacy_scopes_map_to_the_operate_scope_like_the_node_contract() {
        for scope in [
            "settings:write",
            "providers:manage",
            "preview:operate",
            "environment:maintain",
            "source-control:write",
            "filesystem:write",
        ] {
            let denied = scope_denied(&RpcId::Unsigned(1), scope);
            let error = &denied["exit"]["cause"][0]["error"];
            assert_eq!(error["requiredScope"], OPERATE_SCOPE, "{scope}");
            assert_eq!(error["requiredPermission"], scope);
        }
        let denied = scope_denied(&RpcId::Unsigned(1), "relay:configure");
        assert_eq!(
            denied["exit"]["cause"][0]["error"]["requiredScope"],
            "relay:write"
        );
        let denied = scope_denied(&RpcId::Unsigned(1), "diagnostics:read");
        assert_eq!(
            denied["exit"]["cause"][0]["error"]["requiredScope"],
            READ_SCOPE
        );
    }
}
