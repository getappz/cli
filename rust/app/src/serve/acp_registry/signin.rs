//! Node's `makeAcpRegistryAuth` on `ProviderAuthFlow`: sign-in method discovery, agent-method
//! sign-in and sign-out for ACP Registry instances. Every instance of one agent shares its
//! credentials, so a change on one refuses while another is changing them.
use super::{bounded_text, opaque};
use crate::provider_run::{AcpAgent, LocalAcpOptions, acp::Failure};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

pub(crate) type Error = (&'static str, String);
const TIMEOUT: Duration = Duration::from_secs(300);
const DISCOVERY: Duration = Duration::from_secs(30);
const LOGOUT: Duration = Duration::from_secs(60);
const INACTIVE: &str = "This sign-in is no longer active in this client.";
const UNAVAILABLE: &str = "This sign-in interaction is no longer available.";
const SHARED: &str =
    "Another provider instance is changing this shared sign-in. Finish or cancel it first.";
const STOP_FAILED: &str = "Could not stop all sessions for this provider. Try again.";
const MAX_METHODS: usize = 32;
const MAX_REASON: usize = 500;

#[derive(Clone, Copy, PartialEq)]
enum Operation {
    Idle,
    Auth,
    Stopping,
}

struct Flow {
    id: String,
    owner: String,
    stopped: AtomicBool,
}

struct Slot {
    owner: Option<String>,
    state: Value,
    operation: Operation,
    flow: Option<Arc<Flow>>,
    /// Answers the URL sign-in the flow shows; dropping it declines.
    consent: Option<mpsc::SyncSender<bool>>,
    /// The terminal sign-in the flow shows.
    terminal: Option<Arc<terminal::Pty>>,
    /// The instance config the advertised methods were discovered with.
    discovered: Option<String>,
    discovering: bool,
}

impl Slot {
    fn current(&self, flow: &Arc<Flow>) -> bool {
        self.flow
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, flow))
    }

    fn update(&mut self, patch: Value) {
        if let Value::Object(patch) = patch {
            for (key, value) in patch {
                self.state[key] = value;
            }
        }
    }

    /// A fresh idle state that keeps the discovered methods.
    fn reset(&mut self, instance: &str, phase: &str, message: &str) {
        let methods = self.state.get("methods").cloned();
        self.state = empty(instance);
        if let Some(methods) = methods {
            self.state["methods"] = methods;
        }
        self.update(json!({"phase":phase,"message":message}));
        self.owner = None;
        self.operation = Operation::Idle;
        self.flow = None;
        self.consent = None;
        self.terminal = None;
    }
}

/// Per-instance ACP Registry sign-in state, shared by every client of this server.
#[derive(Default)]
pub(crate) struct SignIn {
    slots: Mutex<HashMap<String, Slot>>,
}

fn empty(instance: &str) -> Value {
    json!({"instanceId":instance,"phase":"idle","flowId":null,"authorizationUrl":null,"expiresAt":null,
        "message":null,"interaction":null,"credentialOwner":"provider"})
}

fn slot<'a>(slots: &'a mut HashMap<String, Slot>, instance: &str) -> &'a mut Slot {
    slots.entry(instance.to_owned()).or_insert_with(|| Slot {
        owner: None,
        state: empty(instance),
        operation: Operation::Idle,
        flow: None,
        consent: None,
        terminal: None,
        discovered: None,
        discovering: false,
    })
}

/// Node's `agentKey`: a local command is its own agent.
fn agent_key(id: &str, entry: &Value) -> Option<String> {
    if entry["driver"] != "acpRegistry" {
        return None;
    }
    let config = &entry["config"];
    Some(if config["source"] == "local" {
        format!("local:{id}")
    } else {
        config["agentId"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_owned()
    })
}

/// The instances whose credentials `instance` shares, itself included.
fn sharing(settings: &Value, instance: &str) -> Vec<String> {
    let instances = &settings["providerInstances"];
    let Some(key) = agent_key(instance, &instances[instance]) else {
        return vec![instance.to_owned()];
    };
    let mut shared: Vec<String> = instances
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(id, entry)| agent_key(id, entry).as_ref() == Some(&key))
        .map(|(id, _)| id.clone())
        .collect();
    if !shared.iter().any(|id| id == instance) {
        shared.push(instance.to_owned());
    }
    shared
}

/// Node's `appendDetail`: the agent's own error text after the safe detail.
fn append(detail: &str, reason: &str) -> String {
    let reason = reason.trim();
    if reason.is_empty() {
        return detail.to_owned();
    }
    let reason = if reason.chars().count() > MAX_REASON {
        format!(
            "{}…",
            reason
                .chars()
                .take(MAX_REASON)
                .collect::<String>()
                .trim_end()
        )
    } else {
        reason.to_owned()
    };
    let detail = detail.trim_end();
    if detail.ends_with('.') {
        format!("{detail} {reason}")
    } else {
        format!("{detail}. {reason}")
    }
}

/// Node's `formatFailureDetail`: only a JSON-RPC error carries the agent's reason.
fn failure_detail(detail: &str, failure: &Failure) -> String {
    match failure {
        Failure::Error(error) => append(detail, error["message"].as_str().unwrap_or_default()),
        _ => detail.to_owned(),
    }
}

/// The methods Node's controller offers.
fn methods(initialized: &Value) -> Vec<Value> {
    initialized["authMethods"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|method| {
            let id = opaque(&method["id"], 128)?;
            let kind = match method["type"].as_str().unwrap_or("agent") {
                "agent" => "agent",
                "env_var" => "credentials",
                "terminal" => "terminal",
                _ => return None,
            };
            let name = bounded_text(&method["name"], 160);
            let description = bounded_text(&method["description"], 1_024);
            Some(
                json!({"id":id,"name":if name.is_null() { id.into() } else { name },
                "description":description,"type":kind}),
            )
        })
        .take(MAX_METHODS)
        .collect()
}

type Prepared = (PathBuf, Vec<(String, String)>, LocalAcpOptions);

/// Resolves the instance's agent; `consent` answers its requests to sign in at a URL.
fn prepare(
    dir: &Path,
    instance: &str,
    operation: &'static str,
    consent: impl Fn(&Value, &dyn Fn() -> bool) -> bool + Send + Sync + 'static,
) -> Result<Prepared, Error> {
    let (executable, environment, options) = crate::provider_jobs::acp_launch(dir, instance)
        .map_err(|_| {
            (
                operation,
                "Could not prepare the selected ACP agent.".to_owned(),
            )
        })?;
    let options = options
        .with_url_consent("t3-code-provider-auth", consent)
        .with_terminal_auth();
    Ok((executable, environment, options))
}

/// Starts the instance's agent and initializes it; `operation` names failures and `consent`
/// answers the agent's requests to sign in at a URL.
fn launch(
    dir: &Path,
    instance: &str,
    operation: &'static str,
    active: &impl Fn() -> bool,
    consent: impl Fn(&Value, &dyn Fn() -> bool) -> bool + Send + Sync + 'static,
) -> Result<AcpAgent, Error> {
    start_agent(
        &prepare(dir, instance, operation, consent)?,
        dir,
        operation,
        active,
    )
}

fn start_agent(
    (executable, environment, options): &Prepared,
    dir: &Path,
    operation: &'static str,
    active: &impl Fn() -> bool,
) -> Result<AcpAgent, Error> {
    AcpAgent::start(options, executable, environment, &cwd(dir), active).map_err(|failure| {
        match failure {
            Failure::Stopped(_) | Failure::Closed => (
                operation,
                "Could not start the selected ACP agent.".to_owned(),
            ),
            failure => (
                operation,
                failure_detail("Could not initialize the selected ACP agent.", &failure),
            ),
        }
    })
}

/// Node's `discoverMethods`.
fn discover(dir: &Path, instance: &str) -> Result<Vec<Value>, String> {
    let deadline = Instant::now() + DISCOVERY;
    let agent = launch(
        dir,
        instance,
        "methods",
        &|| Instant::now() < deadline,
        decline,
    )
    .map_err(|(_, detail)| {
        if Instant::now() >= deadline {
            "The ACP agent did not advertise sign-in methods in time.".to_owned()
        } else {
            detail
        }
    })?;
    Ok(methods(&agent.initialized))
}

fn decline(_: &Value, _: &dyn Fn() -> bool) -> bool {
    false
}

fn cwd(dir: &Path) -> std::path::PathBuf {
    std::env::current_dir().unwrap_or_else(|_| dir.to_owned())
}

impl SignIn {
    fn with_slot<R>(&self, instance: &str, f: impl FnOnce(&mut Slot) -> R) -> R {
        f(slot(&mut self.slots.lock().unwrap(), instance))
    }

    fn patch(&self, instance: &str, flow: &Arc<Flow>, patch: Value) {
        self.with_slot(instance, |slot| {
            if slot.current(flow) {
                slot.update(patch);
            }
        });
    }

    /// The state this client may see; another client's flow is hidden.
    fn view(&self, instance: &str, owner: &str) -> Value {
        self.with_slot(instance, |slot| {
            let mut state = slot.state.clone();
            if slot
                .owner
                .as_deref()
                .is_some_and(|current| current != owner)
            {
                for key in ["interaction", "flowId", "authorizationUrl", "expiresAt"] {
                    state[key] = Value::Null;
                }
                if slot.flow.is_some() {
                    state["message"] = json!("Sign-in is in progress in another client.");
                }
            }
            state
        })
    }

    /// Node's `subscribe`, which also discovers the methods once per instance config.
    pub(crate) fn watch(self: &Arc<Self>, dir: &Path, instance: &str, owner: &str) -> Value {
        let config =
            crate::serve::rpc_config::get_settings(dir)["providerInstances"][instance]["config"]
                .to_string();
        let stale = self.with_slot(instance, |slot| {
            let stale = !slot.discovering && slot.discovered.as_deref() != Some(&config);
            slot.discovering |= stale;
            stale
        });
        if stale {
            let (sign_in, dir, instance) = (self.clone(), dir.to_owned(), instance.to_owned());
            // fire-and-forget: the result lands in the slot the subscription polls.
            std::thread::spawn(move || {
                let result = discover(&dir, &instance);
                sign_in.with_slot(&instance, |slot| {
                    slot.discovering = false;
                    slot.discovered = Some(config);
                    match result {
                        Ok(methods) => slot.state["methods"] = json!(methods),
                        Err(detail) => {
                            if slot.state.get("methods").is_none() {
                                slot.state["methods"] = json!([]);
                            }
                            if slot.operation == Operation::Idle {
                                slot.state["message"] = json!(detail);
                            }
                        }
                    }
                });
            });
        }
        self.view(instance, owner)
    }

    /// Node's `checkSharedBinding`, under the lock that then claims this instance.
    fn refuse(
        slots: &HashMap<String, Slot>,
        instance: &str,
        shared: &[String],
        operation: &'static str,
    ) -> Result<(), Error> {
        let busy = shared.iter().filter(|id| *id != instance).any(|id| {
            slots
                .get(id)
                .is_some_and(|slot| slot.operation != Operation::Idle)
        });
        if busy {
            Err((operation, SHARED.to_owned()))
        } else {
            Ok(())
        }
    }

    /// Node's `stopSessions` over the shared binding, then `invalidate` on the other instances.
    fn stop_shared(
        &self,
        instance: &str,
        shared: &[String],
        stop_sessions: &impl Fn(&str) -> bool,
    ) -> Result<(), Error> {
        if !shared.iter().all(|id| stop_sessions(id)) {
            return Err(("stopSessions", STOP_FAILED.to_owned()));
        }
        let mut slots = self.slots.lock().unwrap();
        for id in shared.iter().filter(|id| *id != instance) {
            if let Some(slot) = slots.get_mut(id)
                && slot.operation == Operation::Idle
            {
                slot.reset(id, "idle", "This provider's shared sign-in changed.");
            }
        }
        Ok(())
    }

    /// Node's `start`: one sign-in per instance, owned by its client.
    pub(crate) fn start(
        self: &Arc<Self>,
        dir: &Path,
        instance: &str,
        owner: &str,
        method: Option<&str>,
        stop_sessions: impl Fn(&str) -> bool + Send + 'static,
        changed: impl FnOnce(&str) + Send + 'static,
    ) -> Result<Value, Error> {
        let settings = crate::serve::rpc_config::get_settings(dir);
        let entry = settings["providerInstances"][instance].clone();
        let shared = sharing(&settings, instance);
        let flow = {
            let mut slots = self.slots.lock().unwrap();
            Self::refuse(&slots, instance, &shared, "start")?;
            let slot = slot(&mut slots, instance);
            if slot.operation == Operation::Auth
                && slot.flow.as_ref().is_some_and(|flow| flow.owner == owner)
            {
                None
            } else if slot.operation != Operation::Idle {
                return Err(("start", "Provider setup is already in progress.".to_owned()));
            } else {
                let id = uuid::Uuid::new_v4().to_string();
                let expires = chrono::Utc::now() + TIMEOUT;
                let flow = Arc::new(Flow {
                    id: id.clone(),
                    owner: owner.to_owned(),
                    stopped: AtomicBool::new(false),
                });
                slot.update(json!({"phase":"starting","flowId":id,"authorizationUrl":null,"interaction":null,
                    "expiresAt":expires.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                    "message":"Starting sign-in."}));
                if slot.state.get("methods").is_none() {
                    slot.state["methods"] = json!([]);
                }
                (slot.owner, slot.operation, slot.flow) =
                    (Some(owner.to_owned()), Operation::Auth, Some(flow.clone()));
                Some(flow)
            }
        };
        let Some(flow) = flow else {
            return Ok(self.view(instance, owner));
        };
        let (sign_in, dir, id) = (self.clone(), dir.to_owned(), instance.to_owned());
        let method = method.map(str::to_owned);
        // fire-and-forget: the flow ends on success, failure, cancellation or expiry.
        std::thread::spawn(move || {
            let expires = Instant::now() + TIMEOUT;
            let result = sign_in.authenticate(
                &dir,
                &id,
                &entry,
                &flow,
                expires,
                method,
                &shared,
                &stop_sessions,
            );
            let result = match result {
                Err(_) if Instant::now() >= expires => {
                    Err(("start", "Sign-in expired. Start again.".to_owned()))
                }
                result => result,
            };
            let succeeded = result.is_ok();
            if succeeded {
                crate::provider_status::acp_auth_state::set(&dir, &id, true);
                changed(&id);
            }
            flow.stopped.store(true, Ordering::Release);
            sign_in.with_slot(&id, |slot| {
                if !slot.current(&flow) {
                    return;
                }
                let (phase, message) = match &result {
                    Ok(()) => ("succeeded", "Sign-in complete."),
                    Err((_, detail)) => ("failed", detail.as_str()),
                };
                slot.update(json!({"phase":phase,"interaction":null,"authorizationUrl":null,"expiresAt":null,"message":message}));
                slot.operation = Operation::Idle;
                slot.flow = None;
                slot.consent = None;
                slot.terminal = None;
            });
        });
        Ok(self.view(instance, owner))
    }

    #[allow(clippy::too_many_arguments)]
    fn authenticate(
        self: &Arc<Self>,
        dir: &Path,
        instance: &str,
        entry: &Value,
        flow: &Arc<Flow>,
        expires: Instant,
        selected: Option<String>,
        shared: &[String],
        stop_sessions: &impl Fn(&str) -> bool,
    ) -> Result<(), Error> {
        let active = || !flow.stopped.load(Ordering::Acquire) && Instant::now() < expires;
        let consent = {
            let (sign_in, instance, flow) = (self.clone(), instance.to_owned(), flow.clone());
            move |params: &Value, active: &dyn Fn() -> bool| {
                sign_in.consent(&instance, &flow, params, active)
            }
        };
        let prepared = prepare(dir, instance, "start", consent)?;
        let mut agent = start_agent(&prepared, dir, "start", &active)?;
        let advertised = methods(&agent.initialized);
        self.patch(instance, flow, json!({"methods":advertised}));
        let preferred = entry["config"]["authMethodId"]
            .as_str()
            .map(str::trim)
            .filter(|id| !id.is_empty());
        let method = selected
            .as_deref()
            .or(preferred)
            .or_else(|| advertised.first().and_then(|method| method["id"].as_str()))
            .and_then(|id| advertised.iter().find(|method| method["id"] == id))
            .ok_or((
                "start",
                "The provider did not advertise this sign-in method.".to_owned(),
            ))?;
        self.stop_shared(instance, shared, stop_sessions)?;
        if entry["enabled"] == false || entry["config"]["enabled"] == false {
            return Err((
                "start",
                "Enable this provider before signing in.".to_owned(),
            ));
        }
        if method["type"] == "terminal" {
            return self.terminal(
                dir,
                instance,
                flow,
                &prepared,
                agent,
                &method["id"],
                &active,
            );
        }
        // Credential methods use the secret-backed environment in the provider's settings, so
        // their ID is never sent to `authenticate`.
        if method["type"] == "agent" {
            agent.extend(expires);
            agent
                .call("authenticate", json!({"methodId":method["id"]}), &active)
                .map_err(|failure| {
                    (
                        "start",
                        failure_detail("The ACP agent could not complete sign-in.", &failure),
                    )
                })?;
        }
        self.patch(
            instance,
            flow,
            json!({"phase":"verifying","interaction":null,"authorizationUrl":null,
            "message":"Checking provider sign-in."}),
        );
        agent
            .call(
                "session/new",
                json!({"cwd":cwd(dir),"mcpServers":[]}),
                &active,
            )
            .map_err(|failure| {
                (
                    "verify",
                    failure_detail(
                        "The provider could not create a session after sign-in.",
                        &failure,
                    ),
                )
            })?;
        Ok(())
    }

    /// Node's terminal login: the agent's own command in a PTY, then a fresh agent, which reads
    /// the credentials the login saved, opens a session.
    #[allow(clippy::too_many_arguments)]
    fn terminal(
        &self,
        dir: &Path,
        instance: &str,
        flow: &Arc<Flow>,
        prepared: &Prepared,
        agent: AcpAgent,
        id: &Value,
        active: &impl Fn() -> bool,
    ) -> Result<(), Error> {
        let method = agent.initialized["authMethods"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|method| &method["id"] == id)
            .cloned()
            .unwrap_or_default();
        drop(agent);
        let command = prepared
            .2
            .command(&prepared.0, &prepared.1, active)
            .map_err(|_| {
                (
                    "start",
                    "Could not prepare the selected ACP agent.".to_owned(),
                )
            })?;
        let result = terminal::run(
            &command,
            &method,
            &cwd(dir),
            active,
            |pty, output, offset| {
                self.with_slot(instance, |slot| {
                if !slot.current(flow) {
                    return;
                }
                if pty.is_some() {
                    slot.terminal = pty;
                }
                slot.update(json!({"phase":"waiting","authorizationUrl":null,
                    "interaction":{"type":"terminal","id":"terminal","output":output,"outputOffset":offset},
                    "message":"Complete sign-in to continue."}));
            });
            },
        );
        self.with_slot(instance, |slot| slot.terminal = None);
        result?;
        let failed = "The provider could not create a session after terminal sign-in.";
        let mut agent = start_agent(prepared, dir, "verify", active)
            .map_err(|_| ("verify", failed.to_owned()))?;
        self.patch(
            instance,
            flow,
            json!({"phase":"verifying","interaction":null,"authorizationUrl":null,
            "message":"Checking provider sign-in."}),
        );
        agent
            .call(
                "session/new",
                json!({"cwd":cwd(dir),"mcpServers":[]}),
                active,
            )
            .map_err(|failure| ("verify", failure_detail(failed, &failure)))?;
        Ok(())
    }

    /// The client's active flow, as Node's `requireFlow`.
    fn require_flow(slot: &Slot, owner: &str, flow_id: &str) -> Result<(), Error> {
        let live = slot.operation == Operation::Auth
            && slot
                .flow
                .as_ref()
                .is_some_and(|flow| flow.owner == owner && flow.id == flow_id);
        if live {
            Ok(())
        } else {
            Err(("respond", INACTIVE.to_owned()))
        }
    }

    pub(crate) fn cancel(
        &self,
        instance: &str,
        owner: &str,
        flow_id: &str,
    ) -> Result<Value, Error> {
        self.with_slot(instance, |slot| {
            Self::require_flow(slot, owner, flow_id)?;
            if let Some(flow) = slot.flow.take() {
                flow.stopped.store(true, Ordering::Release);
            }
            slot.consent = None;
            slot.terminal = None;
            slot.operation = Operation::Idle;
            slot.update(json!({"phase":"cancelled","interaction":null,"authorizationUrl":null,"expiresAt":null,
                "message":"Sign-in cancelled."}));
            Ok::<(), Error>(())
        })?;
        Ok(self.view(instance, owner))
    }

    /// Node's `handleElicitation`: shows the agent's URL as a browser interaction and waits for
    /// `provider.auth.respond`; false when declined or the flow ends.
    fn consent(
        &self,
        instance: &str,
        flow: &Arc<Flow>,
        params: &Value,
        active: &dyn Fn() -> bool,
    ) -> bool {
        let id = params["elicitationId"]
            .as_str()
            .map(str::trim)
            .filter(|id| !id.is_empty() && id.len() <= 128);
        let (Some(url), Some(id)) = (super::web_url(&params["url"]), id) else {
            return false;
        };
        if params["mode"] != "url" {
            return false;
        }
        let (sender, answer) = mpsc::sync_channel(1);
        let shown = self.with_slot(instance, |slot| {
            if !slot.current(flow) {
                return false;
            }
            slot.consent = Some(sender);
            slot.update(json!({"phase":"waiting","authorizationUrl":url,
                "interaction":{"type":"browser","id":id,"url":url,"requiresConsent":true},
                "message":"Complete sign-in to continue."}));
            true
        });
        while shown && active() {
            match answer.recv_timeout(Duration::from_millis(250)) {
                Ok(accepted) => return accepted,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        false
    }

    /// Node's `respond`: answers the URL sign-in or types into the terminal this client's flow shows.
    pub(crate) fn respond(
        &self,
        instance: &str,
        owner: &str,
        flow_id: &str,
        interaction: &str,
        response: &Value,
    ) -> Result<Value, Error> {
        self.with_slot(instance, |slot| {
            Self::require_flow(slot, owner, flow_id)?;
            let shown = &slot.state["interaction"];
            let unavailable = || ("respond", UNAVAILABLE.to_owned());
            if shown["id"] != interaction || shown["type"] != response["type"] {
                return Err(unavailable());
            }
            match (&slot.consent, &slot.terminal) {
                (Some(consent), _) if response["type"] == "browser" => {
                    let _ = consent.try_send(response["action"] == "accept");
                    Ok(())
                }
                (_, Some(pty)) if response["type"] == "terminal" => pty.respond(response),
                _ => Err(unavailable()),
            }
        })?;
        Ok(self.view(instance, owner))
    }

    pub(crate) fn complete(
        &self,
        instance: &str,
        owner: &str,
        flow_id: &str,
    ) -> Result<Value, Error> {
        self.with_slot(instance, |slot| Self::require_flow(slot, owner, flow_id))?;
        Err((
            "complete",
            "This sign-in does not accept a redirect URL.".to_owned(),
        ))
    }

    /// Node's `logout`: ends any sign-in, stops the shared sessions, then asks the agent to sign out.
    pub(crate) fn logout(
        &self,
        dir: &Path,
        instance: &str,
        stop_sessions: impl Fn(&str) -> bool,
        changed: impl FnOnce(&str),
    ) -> Result<Value, Error> {
        let shared = sharing(&crate::serve::rpc_config::get_settings(dir), instance);
        {
            let mut slots = self.slots.lock().unwrap();
            Self::refuse(&slots, instance, &shared, "logout")?;
            let slot = slot(&mut slots, instance);
            if slot.operation == Operation::Stopping {
                return Err(("logout", "Provider setup is already stopping.".to_owned()));
            }
            slot.operation = Operation::Stopping;
            if let Some(flow) = slot.flow.take() {
                flow.stopped.store(true, Ordering::Release);
            }
        }
        let deadline = Instant::now() + LOGOUT;
        let result = self
            .stop_shared(instance, &shared, &stop_sessions)
            .and_then(|()| {
                let active = || Instant::now() < deadline;
                let timed_out = || {
                    (
                        "logout",
                        "The ACP agent did not finish signing out in time.".to_owned(),
                    )
                };
                let mut agent =
                    launch(dir, instance, "start", &active, decline).map_err(|error| {
                        if Instant::now() >= deadline {
                            timed_out()
                        } else {
                            error
                        }
                    })?;
                let refused =
                    "This ACP agent could not sign out. It may not advertise logout support.";
                if !agent.supports("/auth/logout") {
                    return Err((
                        "logout",
                        append(refused, "ACP agent does not advertise logout support"),
                    ));
                }
                agent.call("logout", json!({}), &active).map(drop).map_err(
                    |failure| match failure {
                        Failure::TimedOut => timed_out(),
                        _ if Instant::now() >= deadline => timed_out(),
                        failure => ("logout", failure_detail(refused, &failure)),
                    },
                )
            });
        let (phase, message) = if result.is_ok() {
            ("idle", "Signed out.")
        } else {
            ("failed", "Could not sign out. Try again.")
        };
        self.with_slot(instance, |slot| slot.reset(instance, phase, message));
        result?;
        crate::provider_status::acp_auth_state::set(dir, instance, false);
        changed(instance);
        Ok(self.view(instance, ""))
    }
}

#[path = "signin_terminal.rs"]
mod terminal;

#[cfg(test)]
#[path = "signin_tests.rs"]
mod tests;
