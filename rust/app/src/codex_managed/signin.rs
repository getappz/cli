//! Managed Codex ChatGPT account management, matching Node's `CodexChatGptAuth` and
//! `ProviderAuthFlow` for the saved-profile, sign-out and state-stream operations.

use super::account::{self, Lease};
use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

const SHARING: &str = "chatgpt.tokens.use.direct";
pub(super) const DISCOVERY: &str = "https://auth.openai.com/.well-known/openid-configuration";
const ISSUER: &str = "https://auth.openai.com";
const PROFILE: &str = "chatgpt-profile:";
const INVALID_REGISTRATION: &str = "The saved ChatGPT sign-in registration is invalid.";
const READ_REGISTRATION: &str = "Could not read the ChatGPT sign-in registration. Try again.";
const SAVE_REGISTRATION: &str = "Could not save the ChatGPT sign-in registration. Try again.";
const BUSY: &str = "Finish or cancel the existing sign-in first.";
const TIMEOUT: Duration = Duration::from_secs(300);

#[path = "signin/browser.rs"]
mod browser;
#[path = "signin/transfer.rs"]
mod transfer;
pub(crate) use transfer::{
    Handoff, HandoffRequest, reconnect_profile, remove_stale_handoffs, valid_profile,
    valid_transfer,
};

pub(super) type Failure = (&'static str, &'static str);

fn registration_slot(dir: &Path, instance: &str) -> PathBuf {
    account::store(dir, "codex-chatgpt-registration", instance)
}

/// Node's `RegistrationProfiles`, read with the last-used profile first and labels filled in.
#[derive(Debug, PartialEq)]
pub(super) struct Registrations {
    pub(super) profiles: Vec<Map<String, Value>>,
    pub(super) last_client_id: Option<String>,
}

fn client_id(profile: &Map<String, Value>) -> &str {
    profile
        .get("clientId")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

pub(super) fn registrations(dir: &Path, instance: &str) -> Result<Registrations, Failure> {
    let invalid = ("registration", INVALID_REGISTRATION);
    let mut bytes = Vec::new();
    match File::open(registration_slot(dir, instance)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(Registrations {
                profiles: Vec::new(),
                last_client_id: None,
            });
        }
        Err(_) => return Err(("registration", READ_REGISTRATION)),
        Ok(file) => {
            file.take(1024 * 1024 + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| ("registration", READ_REGISTRATION))?;
        }
    }
    let saved: Value = serde_json::from_slice(&bytes).map_err(|_| invalid)?;
    let (profiles, last) = match saved.get("profiles") {
        Some(profiles) => (
            profiles.as_array().ok_or(invalid)?.clone(),
            saved.get("lastClientId").ok_or(invalid)?.clone(),
        ),
        None => (vec![saved.clone()], saved["clientId"].clone()),
    };
    let last_client_id = match last {
        Value::Null => None,
        Value::String(id) => Some(id),
        _ => return Err(invalid),
    };
    let mut profiles = profiles
        .into_iter()
        .enumerate()
        .map(|(index, profile)| {
            let Value::Object(mut profile) = profile else {
                return Err(invalid);
            };
            if !profile
                .get("clientId")
                .and_then(Value::as_str)
                .is_some_and(|id| id.starts_with("oaiapp_"))
            {
                return Err(invalid);
            }
            if profile.get("connectionLabel").is_none() {
                profile.insert(
                    "connectionLabel".into(),
                    json!(format!("Connection {}", index + 1)),
                );
            }
            Ok(profile)
        })
        .collect::<Result<Vec<_>, _>>()?;
    if let Some(index) = profiles
        .iter()
        .position(|profile| Some(client_id(profile)) == last_client_id.as_deref())
    {
        let last = profiles.remove(index);
        profiles.insert(0, last);
    }
    Ok(Registrations {
        profiles,
        last_client_id,
    })
}

fn write_registrations(
    dir: &Path,
    instance: &str,
    saved: &Registrations,
    failure: Failure,
) -> Result<(), Failure> {
    let value = json!({"profiles":saved.profiles,"lastClientId":saved.last_client_id});
    account::write_slot(&registration_slot(dir, instance), &value).map_err(|_| failure)
}

/// Node's `saveRegistration`: keeps an existing label, otherwise picks the next free one.
pub(super) fn save_registration(
    dir: &Path,
    instance: &str,
    mut profile: Map<String, Value>,
) -> Result<(), Failure> {
    let mut saved = registrations(dir, instance)?;
    let id = client_id(&profile).to_owned();
    let mut number = saved.profiles.len() + 1;
    while saved
        .profiles
        .iter()
        .any(|entry| entry.get("connectionLabel") == Some(&json!(format!("Connection {number}"))))
    {
        number += 1;
    }
    let label = saved
        .profiles
        .iter()
        .find(|entry| client_id(entry) == id)
        .and_then(|entry| entry.get("connectionLabel").cloned())
        .or_else(|| profile.get("connectionLabel").cloned())
        .unwrap_or_else(|| json!(format!("Connection {number}")));
    profile.insert("connectionLabel".into(), label);
    saved.profiles.retain(|entry| client_id(entry) != id);
    saved.profiles.insert(0, profile);
    saved.last_client_id = Some(id);
    write_registrations(dir, instance, &saved, ("registration", SAVE_REGISTRATION))
}

fn profile_method_id(client_id: &str) -> String {
    format!("{PROFILE}{client_id}")
}

/// The sign-in methods Node advertises for a managed Codex instance.
pub(super) fn methods(dir: &Path, instance: &str) -> Result<Vec<Value>, Failure> {
    let saved = registrations(dir, instance)?;
    let (active_id, sessions) =
        account::sessions(&account::slot(dir, instance)).map_err(|detail| ("read", detail))?;
    let active = sessions
        .iter()
        .find(|session| Some(session.client_id()) == active_id.as_deref());
    let selected = active
        .map(|session| session.client_id().to_owned())
        .or(saved.last_client_id.clone());
    let current = saved
        .profiles
        .iter()
        .find(|profile| Some(client_id(profile)) == selected.as_deref());
    let mut profiles: Vec<&Map<String, Value>> = current.into_iter().collect();
    profiles.extend(
        saved.profiles.iter().filter(|profile| {
            Some(client_id(profile)) != current.map(|current| client_id(current))
        }),
    );
    let email = current.and_then(|profile| profile.get("email").and_then(Value::as_str));
    let mut default = json!({"id":"chatgpt","name":"Sign in with ChatGPT",
        "description":email.map(|email| format!("Reconnect {email}.")),"type":"agent"});
    if let Some(email) = email {
        default["accountEmail"] = json!(email);
    }
    let mut methods = vec![
        default,
        json!({"id":"chatgpt-change-account","name":"Use a different ChatGPT account",
            "description":"Register a connection for another ChatGPT account.","type":"agent"}),
    ];
    for profile in profiles.into_iter().take(30) {
        let id = client_id(profile);
        let email = profile.get("email").and_then(Value::as_str);
        let mut method = json!({
            "id":profile_method_id(id),
            "canRemove":profile.get("subject").is_none()
                && !sessions.iter().any(|session| session.client_id() == id),
            "name":format!("{} · {}", email.unwrap_or("ChatGPT account"),
                profile.get("connectionLabel").and_then(Value::as_str).unwrap_or_default()),
            "description":"Reuse this account's original sign-in registration.",
            "type":"agent"
        });
        if let Some(email) = email {
            method["accountEmail"] = json!(email);
        }
        methods.push(method);
    }
    Ok(methods)
}

fn remove_method(dir: &Path, instance: &str, method: &str) -> Result<(), Failure> {
    let failure = (
        "removeMethod",
        "Only incomplete ChatGPT connections can be removed.",
    );
    let credentials = account::slot(dir, instance);
    let _lease = lease(&credentials)?;
    let mut saved = registrations(dir, instance)?;
    let Some(index) = saved
        .profiles
        .iter()
        .position(|entry| profile_method_id(client_id(entry)) == method)
    else {
        return Err(failure);
    };
    let id = client_id(&saved.profiles[index]).to_owned();
    let (_, sessions) = account::sessions(&credentials).map_err(|detail| ("read", detail))?;
    if saved.profiles[index].get("subject").is_some()
        || sessions.iter().any(|session| session.client_id() == id)
    {
        return Err(failure);
    }
    saved.profiles.remove(index);
    if saved.last_client_id.as_deref() == Some(id.as_str()) {
        saved.last_client_id = saved
            .profiles
            .first()
            .map(|profile| client_id(profile).to_owned());
    }
    write_registrations(
        dir,
        instance,
        &saved,
        (
            "removeMethod",
            "Could not remove the saved ChatGPT connection. Try again.",
        ),
    )
}

fn lease(credentials: &Path) -> Result<Lease, Failure> {
    let parent = credentials
        .parent()
        .ok_or(("save", "Could not save the ChatGPT connection."))?;
    std::fs::create_dir_all(parent)
        .map_err(|_| ("save", "Could not save the ChatGPT connection."))?;
    Lease::acquire(credentials).map_err(|detail| ("save", detail))
}

/// The first half of Node's `remove`: remembers the account's identity on its registration.
pub(super) fn remember(
    dir: &Path,
    instance: &str,
    active: &account::Account,
) -> Result<(), Failure> {
    let saved = registrations(dir, instance)?;
    if let Some(profile) = saved
        .profiles
        .iter()
        .find(|profile| client_id(profile) == active.client_id())
        && (profile.get("subject").is_none() || profile.get("email").is_none())
    {
        let mut profile = profile.clone();
        profile.insert("subject".into(), json!(active.subject()));
        profile.insert("email".into(), json!(active.email));
        save_registration(dir, instance, profile)?;
    }
    Ok(())
}

/// Node's `remove`: remembers the account on its registration, then clears its tokens.
fn remove(dir: &Path, instance: &str, lease: &Lease) -> Result<(), Failure> {
    let credentials = account::slot(dir, instance);
    let (active_id, sessions) =
        account::sessions(&credentials).map_err(|detail| ("read", detail))?;
    if let Some(active) = sessions
        .iter()
        .find(|session| Some(session.client_id()) == active_id.as_deref())
    {
        remember(dir, instance, active)?;
    }
    account::clear_active(&credentials, lease).map_err(|detail| ("disconnect", detail))?;
    Ok(())
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new().redirects(0).build()
}

/// OpenID metadata. Only the default URL is held to OpenAI's issuer, as in Node.
pub(super) fn discover(url: &str) -> Result<Value, Failure> {
    let failure = ("discover", "Could not reach ChatGPT sign-in. Try again.");
    let response = agent()
        .get(url)
        .timeout(Duration::from_secs(10))
        .call()
        .map_err(|_| failure)?;
    let metadata: Value =
        serde_json::from_reader(response.into_reader().take(256 * 1024)).map_err(|_| failure)?;
    let endpoints = ["authorization_endpoint", "token_endpoint", "jwks_uri"];
    if metadata["issuer"].as_str().is_none()
        || endpoints
            .iter()
            .any(|key| metadata[*key].as_str().is_none())
    {
        return Err(failure);
    }
    if url == DISCOVERY {
        let issuer = metadata["issuer"].as_str().unwrap_or_default();
        let foreign = endpoints
            .iter()
            .filter_map(|key| metadata[*key].as_str())
            .chain(metadata["revocation_endpoint"].as_str())
            .any(|endpoint| {
                url::Url::parse(endpoint)
                    .map_or(true, |url| url.origin().ascii_serialization() != issuer)
            });
        if issuer != ISSUER || foreign {
            return Err((
                "discover",
                "ChatGPT sign-in configuration could not be verified.",
            ));
        }
    }
    Ok(metadata)
}

/// Node's `logout`: tries to revoke the refresh token, then forgets the connection locally.
fn logout(dir: &Path, instance: &str, discovery: &str) -> Result<Option<&'static str>, Failure> {
    let credentials = account::slot(dir, instance);
    let lease = lease(&credentials)?;
    let (active_id, sessions) =
        account::sessions(&credentials).map_err(|detail| ("read", detail))?;
    let active = sessions
        .iter()
        .find(|session| Some(session.client_id()) == active_id.as_deref());
    let mut confirmed = active.and_then(|account| account.refresh_token()).is_none();
    if let Some(account) = active
        && let Some(token) = account.refresh_token()
    {
        for attempt in 0..3 {
            let (accepted, retry) = match discover(discovery) {
                Ok(metadata) => match metadata["revocation_endpoint"].as_str() {
                    None => (false, false),
                    Some(endpoint) => match agent()
                        .post(endpoint)
                        .timeout(Duration::from_secs(10))
                        .send_form(&[
                            ("token", token),
                            ("token_type_hint", "refresh_token"),
                            ("client_id", account.client_id()),
                        ]) {
                        Ok(response) => (response.status() == 200, false),
                        Err(ureq::Error::Status(status, _)) => (false, status >= 500),
                        Err(_) => (false, true),
                    },
                },
                Err(_) => (false, true),
            };
            confirmed = accepted;
            if confirmed || !retry || attempt == 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(if attempt == 0 { 250 } else { 1000 }));
        }
    }
    remove(dir, instance, &lease)?;
    Ok((!confirmed).then_some(
        "Signed out locally. Remote revocation could not be confirmed. Disconnect the app in ChatGPT Settings.",
    ))
}

struct Slot {
    owner: Option<String>,
    state: Value,
    busy: bool,
    flow: Option<Arc<browser::Flow>>,
}

impl Slot {
    fn new(dir: &Path, instance: &str) -> Self {
        Self {
            owner: None,
            state: with_methods(dir, instance, empty(instance), &Value::Null),
            busy: false,
            flow: None,
        }
    }

    fn current(&self, flow: &Arc<browser::Flow>) -> bool {
        self.flow
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, flow))
    }
}

/// Per-instance sign-in state, shared by every client of this server.
#[derive(Default)]
pub(crate) struct SignIn {
    slots: Mutex<HashMap<String, Slot>>,
    discovery: Option<String>,
    keys: Mutex<Option<(Value, std::time::Instant)>>,
}

fn empty(instance: &str) -> Value {
    json!({"instanceId":instance,"phase":"idle","flowId":null,"authorizationUrl":null,
        "expiresAt":null,"message":null,"interaction":null,"credentialOwner":"t3"})
}

fn with_methods(dir: &Path, instance: &str, mut state: Value, previous: &Value) -> Value {
    match methods(dir, instance) {
        Ok(methods) => state["methods"] = json!(methods),
        Err((_, detail)) => {
            state["methods"] = previous
                .get("methods")
                .cloned()
                .unwrap_or_else(|| json!([]));
            state["message"] = json!(detail);
        }
    }
    state
}

const INACTIVE: Failure = (
    "respond",
    "This sign-in is no longer active in this client.",
);

impl SignIn {
    #[cfg(test)]
    pub(super) fn with_discovery(url: String) -> Self {
        Self {
            discovery: Some(url),
            ..Self::default()
        }
    }

    fn discovery(&self) -> &str {
        self.discovery.as_deref().unwrap_or(DISCOVERY)
    }

    /// The state this client may see; another client's flow is hidden.
    pub(crate) fn watch(&self, dir: &Path, instance: &str, owner: &str) -> Value {
        let mut slots = self.slots.lock().unwrap();
        let slot = slots
            .entry(instance.to_owned())
            .or_insert_with(|| Slot::new(dir, instance));
        let mut state = slot.state.clone();
        if slot
            .owner
            .as_deref()
            .is_some_and(|current| current != owner)
        {
            for key in ["flowId", "authorizationUrl", "interaction", "expiresAt"] {
                state[key] = Value::Null;
            }
            if slot.flow.is_some() {
                state["message"] = json!("Sign-in is in progress in another client.");
            }
        }
        state
    }

    /// Claims the instance for a credential change, as Node's `operation` guard does.
    fn claim(&self, dir: &Path, instance: &str) -> Result<Value, &'static str> {
        let mut slots = self.slots.lock().unwrap();
        let slot = slots
            .entry(instance.to_owned())
            .or_insert_with(|| Slot::new(dir, instance));
        if slot.busy {
            return Err(BUSY);
        }
        slot.busy = true;
        Ok(slot.state.clone())
    }

    fn settle(&self, instance: &str, state: Value) -> Value {
        let mut slots = self.slots.lock().unwrap();
        if let Some(slot) = slots.get_mut(instance) {
            slot.owner = None;
            slot.state = state.clone();
            slot.busy = false;
        }
        state
    }

    pub(crate) fn logout(
        &self,
        dir: &Path,
        instance: &str,
        stop_sessions: impl FnOnce() -> Result<(), Failure>,
    ) -> Result<Value, Failure> {
        // Signing out ends an in-progress sign-in, as Node's logout interrupts its flow.
        self.stop(instance);
        let previous = self
            .claim(dir, instance)
            .map_err(|detail| ("logout", detail))?;
        if let Err(error) = stop_sessions() {
            self.settle(instance, previous);
            return Err(error);
        }
        let result = logout(dir, instance, self.discovery());
        let mut state = empty(instance);
        match result {
            Ok(message) => state["message"] = json!(message.unwrap_or("Signed out.")),
            Err(_) => {
                state["phase"] = json!("failed");
                state["message"] = json!("Could not sign out. Try again.");
            }
        }
        let state = self.settle(instance, with_methods(dir, instance, state, &previous));
        result.map(|_| state)
    }

    fn stop(&self, instance: &str) {
        if let Some(slot) = self.slots.lock().unwrap().get_mut(instance)
            && let Some(flow) = slot.flow.take()
        {
            flow.stopped
                .store(true, std::sync::atomic::Ordering::Release);
            slot.busy = false;
        }
    }

    pub(crate) fn remove_method(
        &self,
        dir: &Path,
        instance: &str,
        method: &str,
    ) -> Result<Value, Failure> {
        let previous = self
            .claim(dir, instance)
            .map_err(|detail| ("removeMethod", detail))?;
        let result = remove_method(dir, instance, method).and_then(|()| methods(dir, instance));
        match result {
            Ok(methods) => {
                let mut state = empty(instance);
                state["methods"] = json!(methods);
                Ok(self.settle(instance, state))
            }
            Err(error) => {
                self.settle(instance, previous);
                Err(error)
            }
        }
    }

    /// Node's `ProviderAuthFlow.start`: one browser sign-in per instance, owned by its client.
    pub(crate) fn start(
        self: &Arc<Self>,
        dir: &Path,
        instance: &str,
        owner: &str,
        method: Option<&str>,
        return_url: Option<&str>,
        client_callback: bool,
        stop_sessions: impl FnOnce() -> Result<(), Failure> + Send + 'static,
    ) -> Result<Value, Failure> {
        self.begin(
            dir,
            instance,
            owner,
            method,
            return_url,
            client_callback,
            None,
            None,
            stop_sessions,
        )
    }

    /// Starts a flow; a handoff supplies the destination environment and a saved ID token hint.
    #[allow(clippy::too_many_arguments)]
    fn begin(
        self: &Arc<Self>,
        dir: &Path,
        instance: &str,
        owner: &str,
        method: Option<&str>,
        return_url: Option<&str>,
        client_callback: bool,
        environment_id: Option<String>,
        id_token_hint: Option<String>,
        stop_sessions: impl FnOnce() -> Result<(), Failure> + Send + 'static,
    ) -> Result<Value, Failure> {
        let mut slots = self.slots.lock().unwrap();
        let slot = slots
            .entry(instance.to_owned())
            .or_insert_with(|| Slot::new(dir, instance));
        if slot.flow.as_ref().is_some_and(|flow| flow.owner == owner) {
            return Ok(slot.state.clone());
        }
        if slot.busy {
            return Err(("start", "Provider setup is already in progress."));
        }
        let environment_id = match environment_id {
            Some(id) => id,
            None => crate::environment_id::load(&dir.join("environment-id"))
                .map_err(|_| ("start", "Could not start sign-in. Try again."))?,
        };
        let id = uuid::Uuid::new_v4().to_string();
        let flow = Arc::new(browser::Flow::new(
            id.clone(),
            owner.to_owned(),
            std::time::Instant::now() + TIMEOUT,
        ));
        let expires = chrono::Utc::now() + TIMEOUT;
        let mut state = empty(instance);
        state["methods"] = slot
            .state
            .get("methods")
            .cloned()
            .unwrap_or_else(|| json!([]));
        state["phase"] = json!("starting");
        state["flowId"] = json!(id);
        state["expiresAt"] = json!(expires.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
        state["message"] = json!("Starting sign-in.");
        *slot = Slot {
            owner: Some(owner.to_owned()),
            state: state.clone(),
            busy: true,
            flow: Some(flow.clone()),
        };
        drop(slots);
        let (sign_in, dir, instance) = (self.clone(), dir.to_owned(), instance.to_owned());
        let (method, return_url) = (method.map(str::to_owned), return_url.map(str::to_owned));
        // fire-and-forget: the flow ends on success, failure, cancellation or expiry.
        std::thread::spawn(move || {
            let publish = |patch: Value| sign_in.patch(&instance, &flow, patch);
            let result = methods(&dir, &instance).and_then(|methods| {
                publish(json!({"methods":methods}));
                let method = method.unwrap_or_else(|| "chatgpt".into());
                if !methods.iter().any(|entry| entry["id"] == method.as_str()) {
                    return Err((
                        "start",
                        "The provider did not advertise this sign-in method.",
                    ));
                }
                stop_sessions()?;
                browser::authenticate(
                    &dir,
                    &instance,
                    &method,
                    browser::Context {
                        flow: &flow,
                        return_url,
                        client_callback,
                        environment_id,
                        id_token_hint,
                        discovery: sign_in.discovery(),
                        keys: &sign_in.keys,
                        publish: &publish,
                    },
                )
            });
            flow.stopped
                .store(true, std::sync::atomic::Ordering::Release);
            sign_in.finish(&dir, &instance, &flow, result);
        });
        Ok(state)
    }

    fn patch(&self, instance: &str, flow: &Arc<browser::Flow>, patch: Value) {
        let mut slots = self.slots.lock().unwrap();
        if let Some(slot) = slots.get_mut(instance).filter(|slot| slot.current(flow))
            && let Value::Object(patch) = patch
        {
            for (key, value) in patch {
                slot.state[key] = value;
            }
        }
    }

    fn finish(
        &self,
        dir: &Path,
        instance: &str,
        flow: &Arc<browser::Flow>,
        result: Result<bool, Failure>,
    ) {
        let mut slots = self.slots.lock().unwrap();
        let Some(slot) = slots.get_mut(instance).filter(|slot| slot.current(flow)) else {
            return;
        };
        let (phase, message) = match result {
            Ok(true) => ("succeeded", "Sign-in complete."),
            Ok(false) => ("failed", "Sign-in expired. Start again."),
            Err((_, detail)) => ("failed", detail),
        };
        let mut state = with_methods(dir, instance, slot.state.clone(), &slot.state);
        for (key, value) in [
            ("phase", json!(phase)),
            ("interaction", Value::Null),
            ("authorizationUrl", Value::Null),
            ("expiresAt", Value::Null),
            ("message", json!(message)),
        ] {
            state[key] = value;
        }
        slot.state = state;
        slot.busy = false;
        slot.flow = None;
    }

    fn require(
        &self,
        instance: &str,
        owner: &str,
        flow_id: &str,
    ) -> Result<Arc<browser::Flow>, Failure> {
        let slots = self.slots.lock().unwrap();
        slots
            .get(instance)
            .and_then(|slot| slot.flow.clone())
            .filter(|flow| {
                flow.owner == owner
                    && flow.id == flow_id
                    && std::time::Instant::now() < flow.expires_at
            })
            .ok_or(INACTIVE)
    }

    /// Accepts the redirect URL a person pasted from their browser.
    pub(crate) fn complete(
        &self,
        dir: &Path,
        instance: &str,
        owner: &str,
        flow_id: &str,
        callback: &str,
    ) -> Result<Value, Failure> {
        let flow = self.require(instance, owner, flow_id)?;
        let state = self.watch(dir, instance, owner);
        if state["phase"] != "waiting"
            || state["interaction"]["type"] != "browser"
            || state["interaction"]["acceptsCallback"] != true
        {
            return Err(("complete", "This sign-in does not accept a redirect URL."));
        }
        flow.complete(callback)?;
        Ok(self.watch(dir, instance, owner))
    }

    pub(crate) fn cancel(
        &self,
        instance: &str,
        owner: &str,
        flow_id: &str,
    ) -> Result<Value, Failure> {
        let flow = self.require(instance, owner, flow_id)?;
        let mut slots = self.slots.lock().unwrap();
        let slot = slots
            .get_mut(instance)
            .filter(|slot| slot.current(&flow))
            .ok_or(INACTIVE)?;
        for (key, value) in [
            ("phase", json!("cancelled")),
            ("interaction", Value::Null),
            ("authorizationUrl", Value::Null),
            ("expiresAt", Value::Null),
            ("message", json!("Sign-in cancelled.")),
        ] {
            slot.state[key] = value;
        }
        slot.flow = None;
        slot.busy = false;
        flow.stopped
            .store(true, std::sync::atomic::Ordering::Release);
        Ok(slot.state.clone())
    }
}

#[cfg(test)]
#[path = "signin/tests.rs"]
mod tests;
