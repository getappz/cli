use super::{
    codex_fork::{AppServer, turn_client},
    *,
};
use std::{collections::VecDeque, sync::Mutex};

mod subagents;
mod early_requests;

const IDLE_LIMIT: usize = 8;
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Hash, Eq, PartialEq)]
struct Key {
    instance: String,
    preview_thread_id: Option<String>,
    cwd: PathBuf,
    executable: PathBuf,
    environment: Vec<(String, String)>,
    launch_args: Vec<String>,
}

mod elicitation;
mod session_approvals;
use session_approvals::SessionApprovals;

struct PendingRequest {
    wire_id: Value,
    kind: &'static str,
    method: &'static str,
    params: Value,
}

struct Idle {
    key: Key,
    server: AppServer,
    session: String,
    thread_id: String,
    ordinal: i64,
    unsubscribe: u64,
    unloaded: bool,
    ready_frames: VecDeque<Value>,
    deferred_frames: VecDeque<Value>,
    events: VecDeque<Event>,
    requests: HashMap<String, PendingRequest>,
    failed: bool,
    // shortcut: child identity survives warm reuse only; persist it when supporting cold-session carryover.
    subagents: subagents::Subagents,
    since: Instant,
    // Declared after `server` so the process stops before managed Codex can be pruned.
    _runtime_lease: Option<std::fs::File>,
}

impl Idle {
    fn fail(&mut self, error: String) {
        if self.failed {
            return;
        }
        self.failed = true;
        self.events.extend(self.subagents.process_exited(&error));
        self.events
            .push_back(Event::Subagent(json!({"type":"process-exited",
            "requests":self.requests.keys().collect::<Vec<_>>()})));
        self.requests.clear();
    }

    fn service(&mut self, frame: Value, emit: &mut dyn FnMut(&Event) -> Result<(), String>) -> Result<(), String> {
        if self.subagents.response(&mut self.server, &frame, &mut |event| emit(event))? { return Ok(()); }
        let method = frame["method"].as_str().unwrap_or_default();
        let params = &frame["params"];
        if !method.is_empty() && !frame["id"].is_null() {
            if self.requests.values().any(|request| request.wire_id == frame["id"]) { return Ok(()); }
            let request = match method {
                "item/commandExecution/requestApproval" => Some(("command", "approval")),
                "item/fileChange/requestApproval" => Some(("file-change", "approval")),
                "item/tool/requestUserInput" => Some(("user_input", "input")),
                "item/permissions/requestApproval" if params["permissions"].is_object() =>
                    Some((permission_kind(&params["permissions"]), "permissions")),
                _ => None,
            };
            if let Some((kind, protocol)) = request
                && let Some(owner) = self.subagents.approval_owner(params, false)
            {
                let id = uuid::Uuid::new_v4().to_string();
                let mut projection = params.clone();
                projection["approvalOwnerThreadId"] = owner.into();
                emit(&Event::Request { id: id.clone(), kind, params: projection })?;
                self.requests.insert(id, PendingRequest {
                    wire_id: frame["id"].clone(), kind, method: protocol, params: params.clone(),
                });
            } else {
                self.server.send(json!({"id":frame["id"],"error":{"code":-32601,"message":"Request does not belong to a supported idle Codex child turn"}}))?;
            }
        } else if params["threadId"] != self.session {
            self.subagents.route(&mut self.server, method, params, &mut |event| emit(event))?;
        }
        Ok(())
    }

    fn is_unsubscribe_response(&self, frame: &Value) -> bool {
        frame["id"] == self.unsubscribe && frame["method"].is_null()
    }

    fn ready(&mut self, active: &mut impl FnMut() -> bool) -> bool {
        if self.unloaded { return true; }
        let deadline = Instant::now() + Duration::from_millis(250);
        let mut acknowledged = false;
        let mut closed = false;
        while Instant::now() < deadline && active() && self.server.running() {
            match self.ready_frames.pop_front().map(|frame| Ok(Some(frame))).unwrap_or_else(|| self.server.receive()) {
                Ok(Some(frame)) => {
                    if self.subagents.idle_notification(&frame).is_err() {
                        return false;
                    }
                    if self.is_unsubscribe_response(&frame) {
                        match frame["result"]["status"].as_str() {
                            Some("notLoaded" | "notSubscribed") => { self.unloaded = true; return true; }
                            Some("unsubscribed") => acknowledged = true,
                            _ => return false,
                        }
                    } else if !matches!(frame["method"].as_str(), Some("thread/closed" | "model/rerouted" | "thread/settings/updated")) {
                        self.deferred_frames.push_back(frame.clone());
                    }
                    if frame["method"] == "thread/closed" && frame["params"]["threadId"] == self.session {
                        closed = true;
                    }
                    if acknowledged && closed {
                        self.unloaded = true;
                        return true;
                    }
                }
                Ok(None) => {}
                Err(_) => return false,
            }
        }
        false
    }
}

#[derive(Default)]
pub(crate) struct Pool {
    idle: Mutex<VecDeque<Idle>>,
    approvals: Mutex<HashMap<(Key, String), (String, SessionApprovals)>>,
    pub(crate) managed: crate::codex_managed::Broker,
}

impl Pool {
    pub(crate) fn poll_idle(
        &self,
        mut emit: impl FnMut(&str, i64, &Event) -> Result<(), String>,
        mut response: impl FnMut(&str, i64, &str) -> Result<Option<Value>, String>,
    ) -> Result<(), String> {
        let mut idle = self.idle.lock().unwrap();
        for entry in idle.iter_mut() {
            while let Some(event) = entry.events.front() {
                emit(&entry.thread_id, entry.ordinal, event)?;
                entry.events.pop_front();
            }
            if entry.failed { continue; }
            let mut answered = Vec::new();
            for (id, request) in &entry.requests {
                if let Some(answer) = response(&entry.thread_id, entry.ordinal, id)? {
                    if let Err(error) = entry.server.send(json!({"id":request.wire_id,"result":request.result(&answer)})) {
                        entry.fail(error);
                        break;
                    }
                    answered.push(id.clone());
                }
            }
            for id in answered { entry.requests.remove(&id); }
            // Bound each pass so a noisy process cannot monopolize the dispatcher.
            for _ in 0..256 {
                if entry.failed { break; }
                let frame = match entry.deferred_frames.pop_front().map(|frame| Ok(Some(frame))).unwrap_or_else(|| entry.server.try_receive()) {
                    Ok(Some(frame)) => frame,
                    Ok(None) => break,
                    Err(error) => { entry.fail(error); break; }
                };
                if entry.is_unsubscribe_response(&frame) || frame["method"] == "thread/closed" {
                    entry.ready_frames.push_back(frame);
                    continue;
                }
                let mut events = VecDeque::new();
                let result = entry.service(frame, &mut |event| { events.push_back(event.clone()); Ok(()) });
                entry.events.extend(events);
                if let Err(error) = result { entry.fail(error); }
                while let Some(event) = entry.events.front() {
                    emit(&entry.thread_id, entry.ordinal, event)?;
                    entry.events.pop_front();
                }
            }
            entry.subagents.replay_idle_metadata(&mut |event| emit(&entry.thread_id, entry.ordinal, event))?;
            while let Some(event) = entry.events.front() {
                emit(&entry.thread_id, entry.ordinal, event)?;
                entry.events.pop_front();
            }
        }
        let (released, kept): (VecDeque<_>, VecDeque<_>) = std::mem::take(&mut *idle).into_iter().partition(|entry| entry.failed);
        *idle = kept;
        drop(idle);
        drop(released);
        Ok(())
    }
    pub(crate) fn prune(&self) {
        // Drop expired processes outside the lock so checkout never waits on process teardown.
        let expired: VecDeque<_> = {
            let mut idle = self.idle.lock().unwrap();
            for entry in idle.iter_mut() {
                if !entry.subagents.idle() || !entry.requests.is_empty() || !entry.events.is_empty() || !entry.deferred_frames.is_empty() {
                    entry.since = Instant::now();
                }
            }
            let (expired, kept) = std::mem::take(&mut *idle).into_iter().partition(|entry| entry.since.elapsed() >= IDLE_TIMEOUT);
            *idle = kept;
            expired
        };
        drop(expired);
    }

    pub(crate) fn release_thread(&self, thread_id: &str, through: i64) {
        let released = {
            let mut idle = self.idle.lock().unwrap();
            let mut released = Vec::new();
            while let Some(index) = idle.iter().position(|entry| {
                entry.thread_id == thread_id && entry.ordinal <= through
            }) {
                released.extend(idle.remove(index));
            }
            released
        };
        let mut approvals = self.approvals.lock().unwrap();
        for entry in &released {
            approvals.remove(&(entry.key.clone(), entry.session.clone()));
        }
        drop(released);
    }

    pub(crate) fn release_instance(&self, instance: &str) {
        let released: VecDeque<_> = {
            let mut idle = self.idle.lock().unwrap();
            let (released, kept) = std::mem::take(&mut *idle).into_iter().partition(|entry| entry.key.instance == instance);
            *idle = kept;
            released
        };
        self.approvals.lock().unwrap().retain(|(key, _), _| key.instance != instance);
        drop(released);
    }

    fn take(&self, key: &Key) -> Option<Idle> {
        let mut idle = self.idle.lock().unwrap();
        let index = idle.iter().rposition(|entry| &entry.key == key && !entry.failed && !entry.subagents.has_children() && entry.requests.is_empty() && entry.since.elapsed() < IDLE_TIMEOUT)?;
        idle.remove(index)
    }

    fn put(&self, key: Key, mut server: AppServer, session: String, thread_id: &str, ordinal: i64, subagents: subagents::Subagents) {
        let Ok(runtime_lease) = crate::codex_install::managed::executable_lease(&key.executable) else {
            return;
        };
        let unsubscribe = server.next_id();
        // A cold resume inside the warm process applies the next run's MCP configuration.
        if server.send(json!({"id":unsubscribe,"method":"thread/unsubscribe","params":{"threadId":session}})).is_err() {
            return;
        }
        let evicted = {
            let mut idle = self.idle.lock().unwrap();
            // The cache limit must not terminate child work or an unanswered request.
            let evicted = if idle.len() >= IDLE_LIMIT {
                idle.iter_mut().position(|entry| entry.subagents.idle() && entry.requests.is_empty() && entry.events.is_empty() && entry.deferred_frames.is_empty())
                    .and_then(|index| idle.remove(index))
            } else { None };
            idle.push_back(Idle {
                key, server, session, thread_id: thread_id.into(), ordinal, unsubscribe, unloaded: false, subagents,
                ready_frames: VecDeque::new(), deferred_frames: VecDeque::new(), events: VecDeque::new(), requests: HashMap::new(), failed: false, since: Instant::now(), _runtime_lease: runtime_lease,
            });
            evicted
        };
        drop(evicted);
    }
}

pub(super) fn run(
    pool: &Pool,
    (instance, thread_id, ordinal): (&str, &str, i64),
    turn: &Turn,
    mut active: impl FnMut() -> bool,
    force_stopped: impl Fn() -> bool,
    response: impl FnMut(&str) -> Result<Option<Value>, String>,
    steer: impl FnMut() -> Result<Option<Steer>, String>,
    emit: impl FnMut(&Event) -> Result<(), String>,
) -> Result<Completed, String> {
    if !active() {
        return Err("Provider turn canceled".into());
    }
    let sandbox = match turn.runtime_mode.as_str() {
        "approval-required" => "readOnly",
        "auto-accept-edits" | "auto" => "workspaceWrite",
        "full-access" => "dangerFullAccess",
        _ => return Err("Unknown runtime mode".into()),
    };
    let (command, _) = turn.command(true)?;
    let key = Key {
        instance: instance.into(),
        preview_thread_id: turn.preview_thread_id.clone(),
        cwd: command.get_current_dir().unwrap_or(&turn.cwd).to_owned(),
        executable: command.get_program().into(),
        environment: turn.environment.clone(),
        launch_args: turn.launch_args.clone(),
    };
    let startup = Instant::now() + Duration::from_secs(25);
    let warm = pool.take(&key).and_then(|mut idle| {
        if !idle.ready(&mut active) { return None; }
        if !idle.deferred_frames.is_empty() || !idle.events.is_empty() || !idle.subagents.idle() {
            pool.idle.lock().unwrap().push_back(idle);
            return None;
        }
        Some((idle.server, idle.session, idle.subagents))
    });
    let warm = match warm {
        Some((mut server, previous_session, mut subagents)) => match open_thread(&mut server, turn, sandbox, startup, &mut active, &mut subagents) {
            Ok(session) => {
                if session == previous_session { subagents.next_turn(); }
                else { subagents = subagents::Subagents::default(); }
                Some((server, session, subagents))
            },
            Err(error) if error == "Codex app server exited" || !server.running() => None,
            Err(error) => return Err(error),
        },
        None => None,
    };
    let (mut server, session, mut subagents) = match warm {
        Some(connection) => connection,
        None => {
            if !active() {
                return Err("Provider turn canceled".into());
            }
            let mut server = AppServer::spawn(command)?;
            server.initialize(turn_client(), startup, &mut active)?;
            let mut subagents = subagents::Subagents::default();
            let session = open_thread(&mut server, turn, sandbox, startup, &mut active, &mut subagents)?;
            (server, session, subagents)
        }
    };
    let approval_key = (key.clone(), session.clone());
    let mut approvals = pool.approvals.lock().unwrap().remove(&approval_key)
        .filter(|(mode, _)| mode == &turn.runtime_mode).map(|(_, kinds)| kinds).unwrap_or_default();
    let result = run_on(&mut server, turn, &session, sandbox, startup, active, &force_stopped, response, steer, &mut approvals, &mut subagents, emit);
    // A force stop ends the provider session, along with what it was allowed to do.
    if force_stopped() {
        return result;
    }
    if !approvals.is_empty() {
        pool.approvals.lock().unwrap().insert(approval_key, (turn.runtime_mode.clone(), approvals));
    }
    if result.is_ok() {
        pool.put(key, server, session, thread_id, ordinal, subagents);
    }
    result
}

pub(super) fn thread_config(turn: &Turn) -> Result<Map<String, Value>, String> {
    let mut config: Map<_, _> = turn.user_mcp_servers.iter()
        .map(|server| (format!("mcp_servers.{}", server["name"].as_str().unwrap_or_default()), super::user_mcp::codex(server)))
        .chain(turn.mcp_servers()?.into_iter().map(|(name, config)| (format!("mcp_servers.{name}"), config)))
        .collect();
    if let Some(preview) = &turn.preview {
        config.insert("mcp_servers.t3-preview".into(), preview.codex_server());
    }
    Ok(config)
}

fn open_thread(
    server: &mut AppServer,
    turn: &Turn,
    sandbox: &str,
    startup: Instant,
    active: &mut impl FnMut() -> bool,
    subagents: &mut subagents::Subagents,
) -> Result<String, String> {
    let config = thread_config(turn)?;
    let mut params = json!({"cwd":turn.cwd,"approvalPolicy":approval_policy(&turn.runtime_mode),"config":config,"sandbox":match sandbox {
        "workspaceWrite" => "workspace-write",
        "dangerFullAccess" => "danger-full-access",
        _ => "read-only",
    }});
    let method = if let Some(session) = &turn.resume {
        params["threadId"] = json!(session);
        params["excludeTurns"] = json!(true);
        "thread/resume"
    } else {
        "thread/start"
    };
    let request_id = server.next_id();
    if Instant::now() >= startup || !active() {
        return Err(APP_SERVER_TIMED_OUT.into());
    }
    server.send(json!({"id":request_id,"method":method,"params":params}))?;
    let result = loop {
        if Instant::now() >= startup || !active() {
            return Err(APP_SERVER_TIMED_OUT.into());
        }
        if let Some(frame) = server.receive()? {
            if frame["id"] == request_id && frame["method"].is_null() {
                break AppServer::result(frame)?;
            }
            subagents.idle_notification(&frame)?;
        }
    };
    let session = result["thread"]["id"]
        .as_str()
        .filter(|id| uuid::Uuid::parse_str(id).is_ok())
        .ok_or("Invalid native session id")?
        .to_owned();
    if turn
        .resume
        .as_ref()
        .is_some_and(|expected| *expected != session)
    {
        return Err("Provider returned a different session".into());
    }
    Ok(session)
}

fn run_on(
    server: &mut AppServer,
    turn: &Turn,
    session: &str,
    sandbox: &str,
    startup: Instant,
    mut active: impl FnMut() -> bool,
    force_stopped: impl Fn() -> bool,
    mut response: impl FnMut(&str) -> Result<Option<Value>, String>,
    mut steer: impl FnMut() -> Result<Option<Steer>, String>,
    approvals: &mut SessionApprovals,
    subagents: &mut subagents::Subagents,
    mut emit: impl FnMut(&Event) -> Result<(), String>,
) -> Result<Completed, String> {
    if !active() {
        return Err("Provider turn canceled".into());
    }
    let mut input = Vec::new();
    if !turn.prompt.trim().is_empty() {
        input.push(json!({"type":"text","text":turn.prompt,"text_elements":[]}));
    }
    for path in &turn.images {
        input.push(json!({"type":"localImage","path":path}));
    }
    let mut params = json!({"threadId":session,"input":input,"cwd":turn.cwd,
        "approvalPolicy":approval_policy(&turn.runtime_mode),
        "approvalsReviewer":if turn.runtime_mode == "auto" { "auto_review" } else { "user" },
        "sandboxPolicy":{"type":sandbox}});
    if let Some(model) = turn.model.as_deref().filter(|model| *model != "default") {
        params["model"] = json!(model);
        params["collaborationMode"] = json!({
            "mode": if turn.plan { "plan" } else { "default" },
            "settings": {"model": model, "reasoning_effort": turn.effort},
        });
    } else if turn.plan {
        return Err("Plan mode requires an explicit Codex model".into());
    }
    if let Some(effort) = &turn.effort {
        params["effort"] = json!(effort);
    }
    if let Some(tier) = &turn.service_tier {
        params["serviceTier"] = json!(tier);
    }
    let compact = turn.resume.is_some() && turn.images.is_empty()
        && turn.prompt.trim().eq_ignore_ascii_case("/compact");
    let start_id = server.next_id();
    if compact {
        server.send(json!({"id":start_id,"method":"thread/compact/start","params":{"threadId":session}}))?;
    } else {
        server.send(json!({"id":start_id,"method":"turn/start","params":params}))?;
    }
    // A compaction's turn id arrives only with turn/started; its acknowledgement starts the run.
    let mut acknowledged = false;

    let mut turn_id = None::<String>;
    let mut tokens = None;
    let mut messages = Vec::<(String, String, bool)>::new();
    let mut commands = std::collections::HashMap::<String, Value>::new();
    let end = Instant::now() + Duration::from_secs(3600);
    let quiet_interval = Duration::from_secs(30);
    let mut next_read = Instant::now() + quiet_interval;
    let mut read_id = None;
    let mut cancel_deadline = None;
    let mut interrupt_sent = false;
    let mut steering = None::<(u64, String)>;
    let mut next_steer = Instant::now();
    let mut requests = HashMap::<String, PendingRequest>::new();
    let mut early_requests = early_requests::EarlyRequests::default();
    // The parent's completed turn, held while a subagent it started is still working.
    let mut finished = None::<Completed>;
    loop {
        let now = Instant::now();
        if active() && early_requests.is_empty() && subagents.idle() && let Some(completed) = finished.take() {
            return Ok(completed);
        }
        if !active() {
            if force_stopped() {
                return Err("Provider turn canceled".into());
            }
            let deadline = *cancel_deadline.get_or_insert(now + Duration::from_secs(2));
            if now >= deadline {
                return Err("Provider turn canceled".into());
            }
            if !interrupt_sent && let Some(id) = &turn_id {
                let interrupt_id = server.next_id();
                server.send(json!({"id":interrupt_id,"method":"turn/interrupt","params":{"threadId":session,"turnId":id}}))?;
                interrupt_sent = true;
            }
        } else if finished.is_some() && now >= end {
            return Ok(finished.take().unwrap());
        } else if now >= end || (turn_id.is_none() && !acknowledged && now >= startup) {
            return Err("Provider turn timed out".into());
        }
        if cancel_deadline.is_none() && turn_id.is_some() && now >= next_read {
            let id = server.next_id();
            server.send(json!({"id":id,"method":"thread/read","params":{"threadId":session,"includeTurns":true}}))?;
            read_id = Some(id);
            // Allow a slow history read to finish before retrying a lost request.
            next_read = now + Duration::from_secs(120);
        }
        if cancel_deadline.is_none() {
            if finished.is_none() && steering.is_none() && now >= next_steer && let Some(turn_id) = &turn_id {
                next_steer = now + Duration::from_millis(250);
                if let Some((message, input)) = steer()? {
                    let id = server.next_id();
                    server.send(json!({"id":id,"method":"turn/steer","params":{
                        "threadId":session,"expectedTurnId":turn_id,"input":input
                    }}))?;
                    steering = Some((id, message));
                }
            }
            let mut answered = Vec::new();
            for (id, request) in &requests {
                if let Some(answer) = response(id)? {
                    server.send(json!({"id":request.wire_id,"result":request.result(&answer)}))?;
                    if matches!(request.method, "legacy" | "approval")
                        && matches!(answer["decision"].as_str(), Some("acceptForSession" | "acceptAlways"))
                    {
                        approvals.insert(&request.params, request.kind);
                    }
                    answered.push(id.clone());
                }
            }
            for id in answered {
                requests.remove(&id);
            }
        }
        let replay = early_requests.take(now, |frame| {
            cancel_deadline.is_some() || subagents.retired_request(&frame["params"]) || (turn_id.is_some() && subagents.approval_owner(
                &frame["params"], matches!(frame["method"].as_str(), Some("execCommandApproval" | "applyPatchApproval"))
            ).is_some())
        });
        let replayed = replay.is_some();
        let mut frame = match replay.map(|frame| Ok(Some(frame))).unwrap_or_else(|| server.receive()) {
            Ok(Some(frame)) => frame,
            Ok(None) => continue,
            Err(_) if cancel_deadline.is_some() => return Err("Provider turn canceled".into()),
            Err(error) => return finished.take().ok_or(error),
        };
        if subagents.response(server, &frame, &mut emit)? {
            if early_requests.is_empty() && subagents.idle() && let Some(completed) = finished.take() {
                return Ok(completed);
            }
            continue;
        }
        if frame["method"].is_null()
            && steering.as_ref().is_some_and(|(id, _)| frame["id"] == *id)
        {
            let (_, id) = steering.take().unwrap();
            let error = match AppServer::result(frame) {
                Ok(result) if result["turnId"].as_str() == turn_id.as_deref() => None,
                Ok(_) => Some("Codex acknowledged a different turn".into()),
                Err(error) => Some(error),
            };
            emit(&Event::SteerFinished { id, error })?;
            continue;
        }
        if read_id.is_some() && read_id == frame["id"].as_u64() && frame["method"].is_null() {
            read_id = None;
            next_read = now + quiet_interval;
            let Some(snapshot) = frame.pointer_mut("/result/thread") else { continue };
            if cancel_deadline.is_some() || snapshot["id"] != session {
                continue;
            }
            let Some(turn) = snapshot["turns"].as_array_mut().and_then(|turns| {
                turns.iter_mut().find(|turn| turn["id"].as_str() == turn_id.as_deref())
            }) else { continue };
            if !matches!(turn["status"].as_str(), Some("completed" | "failed" | "interrupted")) {
                continue;
            }
            frame = json!({"method":"turn/completed","params":{"threadId":session,"turn":turn.take()}});
        }
        if frame["id"] == start_id && frame["method"].is_null() {
            let result = AppServer::result(frame)?;
            if compact {
                if turn_id.is_none() && !acknowledged && cancel_deadline.is_none() {
                    emit(&Event::Started(session.to_owned()))?;
                    subagents.replay_idle_metadata(&mut emit)?;
                }
                acknowledged = true;
                continue;
            }
            let id = result["turn"]["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or("Missing Codex turn id")?;
            if let Some(known) = &turn_id {
                if known != id {
                    return Err("Codex returned a different turn".into());
                }
            } else {
                turn_id = Some(id.into());
                if cancel_deadline.is_none() {
                    emit(&Event::Started(session.to_owned()))?;
                    subagents.replay_idle_metadata(&mut emit)?;
                }
            }
            continue;
        }
        let method = frame["method"].as_str().unwrap_or("");
        let params = &frame["params"];
        if !method.is_empty() && !frame["id"].is_null() {
            let request = match method {
                "item/commandExecution/requestApproval" => Some(("command", "approval")),
                "item/fileChange/requestApproval" => Some(("file-change", "approval")),
                "item/tool/requestUserInput" => Some(("user_input", "input")),
                "item/permissions/requestApproval" if params["permissions"].is_object() =>
                    Some((permission_kind(&params["permissions"]), "permissions")),
                "execCommandApproval" => Some(("command", "legacy")),
                "applyPatchApproval" => Some(("file-change", "legacy")),
                "mcpServer/elicitation/request" => Some(("mcp-elicitation", "elicitation")),
                _ => None,
            };
            if requests.values().any(|request| request.wire_id == frame["id"]) {
                continue;
            }
            let child_owner = subagents.approval_owner(params, request.is_some_and(|(_, protocol)| protocol == "legacy"));
            // Requests can precede turn or spawn registration; wait for active ownership.
            if request.is_some() && child_owner.is_none() && !replayed && cancel_deadline.is_none()
                && subagents.awaiting_registration(params, request.is_some_and(|(_, protocol)| protocol == "legacy"))
            {
                early_requests.insert(frame, now);
                continue;
            }
            if let Some((kind, protocol)) = request
                && turn_id.is_some() && cancel_deadline.is_none()
                && (child_owner.is_some() || if protocol == "legacy" {
                    params["conversationId"] == session
                } else {
                    params["threadId"] == session
                        && ((protocol == "elicitation" && params["turnId"].is_null())
                            || params["turnId"].as_str() == turn_id.as_deref())
                })
            {
                if matches!(protocol, "legacy" | "approval") && approvals.contains(params, kind) {
                    let decision = if protocol == "legacy" { "approved_for_session" } else { "acceptForSession" };
                    server.send(json!({"id":frame["id"],"result":{"decision":decision}}))?;
                    continue;
                }
                let mut projection = params.clone();
                if let Some(fields) = projection.as_object_mut() { fields.remove("approvalOwnerThreadId"); }
                if let Some(owner) = child_owner { projection["approvalOwnerThreadId"] = owner.into(); }
                if protocol == "elicitation" {
                    let acceptance = elicitation::result(params, "accept");
                    // Keep requests under T3's own MCP names interactive without an ownership lookup.
                    let t3_server = matches!(params["serverName"].as_str(), Some("t3-code" | "t3-code-direct"));
                    if acceptance["action"] != "accept" || (turn.runtime_mode == "full-access" && !t3_server) {
                        server.send(json!({"id":frame["id"],"result":acceptance}))?;
                        continue;
                    }
                    elicitation::describe(params, &mut projection);
                } else if protocol == "legacy" {
                    projection["itemId"] = params["callId"].clone();
                    if let Some(command) = params["command"].as_array() {
                        projection["command"] = command.iter().filter_map(Value::as_str)
                            .collect::<Vec<_>>().join(" ").into();
                    }
                    if kind == "file-change" {
                        let changes = params["fileChanges"].as_object()
                            .or_else(|| params["changes"].as_object());
                        let mut operations: Vec<_> = changes.into_iter().flatten().map(|(path, change)| {
                            let mut operation = change["type"].as_str()
                                .map_or_else(|| path.clone(), |kind| format!("{kind} {path}"));
                            if change["type"] == "update"
                                && let Some(destination) = change["move_path"].as_str().filter(|path| !path.is_empty())
                            {
                                operation.push_str(&format!(" -> {destination}"));
                            }
                            operation
                        }).collect();
                        if let Some(root) = params["grantRoot"].as_str().map(str::trim).filter(|root| !root.is_empty()) {
                            operations.push(format!("write {root}"));
                        }
                        projection["command"] = operations.join("\n").into();
                    }
                }
                let id = uuid::Uuid::new_v4().to_string();
                emit(&Event::Request { id: id.clone(), kind, params: projection })?;
                requests.insert(id, PendingRequest {
                    wire_id: frame["id"].clone(),
                    kind,
                    method: protocol,
                    params: params.clone(),
                });
            } else if method == "mcpServer/elicitation/request" {
                server.send(json!({"id":frame["id"],"result":{"action":"cancel"}}))?;
            } else {
                server.send(json!({"id":frame["id"],"error":{"code":-32601,"message":"Request is unsupported or does not belong to the active Codex turn"}}))?;
            }
            continue;
        }
        if params["threadId"] != session {
            if cancel_deadline.is_none() {
                subagents.route(server, method, params, &mut emit)?;
                if early_requests.is_empty() && subagents.idle() && let Some(completed) = finished.take() {
                    return Ok(completed);
                }
            }
            continue;
        }
        // A notification can name the turn before the response arrives.
        if method == "turn/started"
            && turn_id.is_none()
            && let Some(id) = params["turn"]["id"].as_str().filter(|id| !id.is_empty())
        {
            turn_id = Some(id.into());
            if cancel_deadline.is_none() && !acknowledged {
                emit(&Event::Started(session.to_owned()))?;
                subagents.replay_idle_metadata(&mut emit)?;
            }
        }
        let Some(id) = turn_id.as_deref() else {
            continue;
        };
        let event_turn = params["turnId"]
            .as_str()
            .or_else(|| params["turn"]["id"].as_str());
        if event_turn != Some(id) {
            continue;
        }
        if read_id.is_none() {
            next_read = Instant::now() + quiet_interval;
        }
        if method == "turn/completed" {
            if cancel_deadline.is_some() || params["turn"]["status"] == "interrupted" {
                return Err("Provider turn canceled".into());
            }
            if params["turn"]["status"] != "completed" {
                return Err(params["turn"]["error"]["message"]
                    .as_str()
                    .unwrap_or("Codex reported a failed turn")
                    .into());
            }
            let turn = &params["turn"];
            for item in turn["items"].as_array().into_iter().flatten() {
                if matches!(item["type"].as_str(), Some("subAgentActivity" | "collabAgentToolCall")) {
                    subagents.item(server, true, item, &mut emit)?;
                }
                if item["type"] == "agentMessage"
                    && let (Some(id), Some(text)) = (item["id"].as_str(), item["text"].as_str())
                {
                    assistant(&mut messages, id, text, false, &mut emit)?;
                }
            }
            let completed_at = turn["completedAt"].as_i64()
                .and_then(|seconds| chrono::DateTime::from_timestamp(seconds, 0))
                .map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
            let completed = Completed {
                completed_at,
                session_id: session.to_owned(),
                cursor: uuid::Uuid::parse_str(id).is_ok().then(|| id.to_owned()),
                text: std::mem::take(&mut messages)
                    .into_iter()
                    .map(|(_, text, _)| text)
                    .collect::<Vec<_>>()
                    .join("\n\n"),
                context_tokens: tokens,
                prompt_cache_expires_at: None,
            };
            let completed = finished.take().unwrap_or(completed);
            if early_requests.is_empty() && subagents.idle() {
                return Ok(completed);
            }
            finished = Some(completed);
            continue;
        }
        if cancel_deadline.is_some() {
            continue;
        }
        let item = &params["item"];
        match method {
            "item/agentMessage/delta" => {
                if let (Some(item_id), Some(delta)) =
                    (params["itemId"].as_str(), params["delta"].as_str())
                {
                    assistant(&mut messages, item_id, delta, true, &mut emit)?;
                }
            }
            "item/completed" if item["type"] == "agentMessage" => {
                if let (Some(item_id), Some(text)) = (item["id"].as_str(), item["text"].as_str()) {
                    assistant(&mut messages, item_id, text, false, &mut emit)?;
                }
            }
            "item/started" | "item/completed"
                if matches!(item["type"].as_str(), Some("subAgentActivity" | "collabAgentToolCall")) =>
            {
                subagents.item(server, method == "item/completed", item, &mut emit)?;
                if early_requests.is_empty() && subagents.idle() && let Some(completed) = finished.take() {
                    return Ok(completed);
                }
            }
            "item/started" | "item/completed" => {
                if let Some(mut item) = work_item(item, method == "item/completed") {
                    if item["type"] == "command_execution"
                        && let Some(id) = item["id"].as_str()
                    {
                        if method == "item/started" {
                            commands.insert(id.into(), item.clone());
                        } else if let Some(previous) = commands.remove(id)
                            && item["aggregated_output"].is_null()
                        {
                            item["aggregated_output"] = previous["aggregated_output"].clone();
                        }
                    }
                    emit(&Event::Item(item))?;
                }
            }
            "item/commandExecution/outputDelta" => {
                if let (Some(item_id), Some(delta)) =
                    (params["itemId"].as_str(), params["delta"].as_str())
                    && let Some(item) = commands.get_mut(item_id)
                {
                    append_command_output(item, delta);
                    emit(&Event::Item(item.clone()))?;
                }
            }
            "turn/plan/updated" => {
                let items: Vec<_> = params["plan"].as_array().into_iter().flatten()
                    .map(|step| json!({"text":step["step"],"completed":step["status"] == "completed"}))
                    .collect();
                emit(&Event::Item(
                    json!({"id":"plan","type":"todo_list","items":items}),
                ))?;
            }
            "model/rerouted" => {
                if let Some(model) = params["toModel"].as_str() {
                    emit(&Event::Model(model.to_owned()))?;
                }
            }
            "thread/tokenUsage/updated" => {
                tokens = params["tokenUsage"]["last"]["totalTokens"]
                    .as_u64()
                    .or(tokens);
            }
            _ => {}
        }
    }
}

fn approval_policy(mode: &str) -> Value {
    match mode {
        "approval-required" => json!("untrusted"),
        "auto-accept-edits" | "auto" => json!("on-request"),
        _ => json!("never"),
    }
}

fn permission_kind(permissions: &Value) -> &'static str {
    let filesystem = &permissions["fileSystem"];
    let requests = |access: &str| {
        filesystem[access].as_array().is_some_and(|paths| !paths.is_empty())
            || filesystem["entries"].as_array().is_some_and(|entries| {
                entries.iter().any(|entry| entry["access"] == access)
            })
    };
    match (requests("write"), requests("read")) {
        (true, _) => "file-change",
        (_, true) => "file-read",
        _ => "command",
    }
}

impl PendingRequest {
    fn result(&self, answer: &Value) -> Value {
        let decision = answer["decision"].as_str();
        if self.method == "elicitation" {
            return elicitation::result(&self.params, decision.unwrap_or("cancel"));
        }
        if self.method == "legacy" {
            let decision = match decision {
                Some("accept") => json!("approved"),
                Some("acceptForSession" | "acceptAlways") => json!("approved_for_session"),
                Some("decline") => json!({"denied":{"rejection":"User declined the request."}}),
                _ => json!("abort"),
            };
            return json!({"decision":decision});
        }
        if self.method == "permissions" {
            let permissions = &self.params["permissions"];
            return match decision {
                Some("accept") => json!({"permissions":permissions,"scope":"turn"}),
                Some("acceptForSession") => json!({"permissions":permissions,"scope":"session"}),
                _ => json!({"permissions":{},"scope":"turn"}),
            };
        }
        if self.kind == "user_input" {
            let answers: Map<_, _> = answer["answers"].as_object().into_iter().flatten()
                .map(|(id, value)| (id.clone(), json!({"answers":value})))
                .collect();
            return json!({"answers":answers});
        }
        let decision = match decision {
            Some("acceptAlways") => "acceptForSession",
            Some(decision) => decision,
            None => "cancel",
        };
        json!({"decision":decision})
    }
}

fn assistant(
    messages: &mut Vec<(String, String, bool)>,
    id: &str,
    text: &str,
    streaming: bool,
    emit: &mut impl FnMut(&Event) -> Result<(), String>,
) -> Result<(), String> {
    let index = messages
        .iter()
        .position(|(item, _, _)| item == id)
        .unwrap_or(messages.len());
    if index == messages.len() {
        messages.push((id.into(), String::new(), true));
    }
    let (_, output, open) = &mut messages[index];
    if !*open {
        return Ok(());
    }
    if streaming {
        output.push_str(text);
    } else {
        output.replace_range(.., text);
    }
    *open = streaming;
    if output.is_empty() && streaming {
        return Ok(());
    }
    emit(&Event::AssistantOutput {
        id: id.into(),
        text: output.clone(),
        streaming,
    })
}

fn work_item(raw: &Value, complete: bool) -> Option<Value> {
    let mut item = raw.clone();
    let kind = match raw["type"].as_str()? {
        "commandExecution" => {
            item["aggregated_output"] = raw["aggregatedOutput"].clone();
            item["exit_code"] = raw["exitCode"].clone();
            "command_execution"
        }
        "fileChange" => {
            for change in item["changes"].as_array_mut().into_iter().flatten() {
                change["kind"] = change["kind"]["type"].clone();
            }
            "file_change"
        }
        "dynamicToolCall" => {
            item["item_type"] = "dynamic_tool".into();
            item["fields"] = json!({"toolName":raw["tool"],"input":raw["arguments"],"output":raw["contentItems"]});
            "tool"
        }
        "mcpToolCall" => "mcp_tool_call",
        "webSearch" => "web_search",
        "reasoning" => {
            item["text"] = raw["summary"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n")
                .into();
            "reasoning"
        }
        _ => return None,
    };
    item["type"] = kind.into();
    item["status"] = match raw["status"].as_str() {
        Some("inProgress" | "in_progress") => "in_progress",
        Some(status) => status,
        None if complete => "completed",
        None => "in_progress",
    }
    .into();
    Some(item)
}

fn append_command_output(item: &mut Value, delta: &str) {
    let mut output = item["aggregated_output"].as_str().unwrap_or("").to_owned();
    // The projection needs bounded progress while Codex owns the full transcript.
    const OUTPUT_TAIL: usize = 64 * 1024;
    let offset = delta.ceil_char_boundary(delta.len().saturating_sub(OUTPUT_TAIL));
    output.push_str(&delta[offset..]);
    if output.len() > OUTPUT_TAIL {
        let boundary = output.ceil_char_boundary(output.len() - OUTPUT_TAIL);
        output.drain(..boundary);
    }
    item["aggregated_output"] = output.into();
}
