//! Node's `makeCursorAuth`: Grok Build browser sign-in through the SDK worker.
use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    io::Write,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

pub(crate) type Failure = (&'static str, &'static str);
const TIMEOUT: Duration = Duration::from_secs(300);
const INACTIVE: &str = "This sign-in is no longer active in this client.";

#[derive(Clone, Copy, PartialEq)]
enum Operation {
    Idle,
    Login,
    Stopping,
}

struct Flow {
    id: String,
    owner: String,
    expires_at: Instant,
    stopped: AtomicBool,
}

struct Slot {
    owner: Option<String>,
    state: Value,
    operation: Operation,
    flow: Option<Arc<Flow>>,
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
}

/// Per-instance Grok Build sign-in state, shared by every client of this server.
#[derive(Default)]
pub(crate) struct SignIn {
    slots: Mutex<HashMap<String, Slot>>,
}

fn empty(instance: &str) -> Value {
    json!({"instanceId":instance,"phase":"idle","flowId":null,"authorizationUrl":null,"expiresAt":null,"message":null})
}

fn finite(value: &Value) -> Option<Value> {
    value
        .as_f64()
        .filter(|number| number.is_finite())
        .map(|_| value.clone())
}

/// The record Node's `makeCursorCredentialStore` accepts, without unset optional keys.
fn credentials(value: &Value) -> Option<Value> {
    if value["version"] != 1 {
        return None;
    }
    let mut saved = Map::new();
    saved.insert("version".into(), json!(1));
    for key in ["backendUrl", "apiKey"] {
        saved.insert(key.into(), json!(value[key].as_str()?));
    }
    saved.insert("createdAtMs".into(), finite(&value["createdAtMs"])?);
    if !value["apiKeyExpiresAtMs"].is_null() {
        saved.insert(
            "apiKeyExpiresAtMs".into(),
            finite(&value["apiKeyExpiresAtMs"])?,
        );
    }
    if !value["email"].is_null() {
        saved.insert("email".into(), json!(value["email"].as_str()?));
    }
    Some(Value::Object(saved))
}

fn save(dir: &Path, instance: &str, value: &Value) -> Result<(), Failure> {
    let failed = ("start", "Could not save the Grok Build sign-in. Try again.");
    let record = credentials(value).ok_or((
        "start",
        "Grok Build returned an unsupported credential format.",
    ))?;
    let path = crate::serve::usage::cursor_credential_slot(dir, instance);
    let parent = path.parent().ok_or(failed)?;
    std::fs::create_dir_all(parent).map_err(|_| failed)?;
    let mut file = tempfile::NamedTempFile::new_in(parent).map_err(|_| failed)?;
    serde_json::to_writer(&mut file, &record).map_err(|_| failed)?;
    file.flush()
        .and_then(|_| file.as_file().sync_all())
        .map_err(|_| failed)?;
    file.persist(&path).map_err(|_| failed)?;
    Ok(())
}

/// The instance settings Node reads when it builds the controller.
pub(crate) struct Instance<'a> {
    pub(crate) dir: &'a Path,
    pub(crate) id: &'a str,
    pub(crate) display_name: &'a str,
    pub(crate) enabled: bool,
    pub(crate) configured_key: bool,
}

impl SignIn {
    fn with_slot<R>(&self, instance: &str, f: impl FnOnce(&mut Slot) -> R) -> R {
        let mut slots = self.slots.lock().unwrap();
        let slot = slots.entry(instance.to_owned()).or_insert_with(|| Slot {
            owner: None,
            state: empty(instance),
            operation: Operation::Idle,
            flow: None,
        });
        f(slot)
    }

    /// The state this client may see; another client's flow is hidden.
    pub(crate) fn watch(&self, instance: &str, owner: &str) -> Value {
        self.with_slot(instance, |slot| {
            let mut state = slot.state.clone();
            state["credentialOwner"] = json!("t3");
            state["methods"] =
                json!([{"id":"browser","name":"Sign in with Grok Build","description":null,"type":"agent"}]);
            state["interaction"] = match (state["phase"].as_str(), &state["authorizationUrl"], &state["flowId"]) {
                (Some("waiting"), Value::String(url), Value::String(id)) if !url.is_empty() && !id.is_empty() => {
                    json!({"type":"browser","id":id,"url":url,"requiresConsent":false})
                }
                _ => Value::Null,
            };
            if slot.owner.as_deref().is_some_and(|current| current != owner) {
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

    /// Node's `start`: one browser sign-in per instance, owned by its client.
    pub(crate) fn start(
        self: &Arc<Self>,
        instance: Instance,
        owner: &str,
        stop_sessions: impl FnOnce() -> Result<(), Failure> + Send + 'static,
    ) -> Result<Value, Failure> {
        if !instance.enabled {
            return Err(("start", "Enable Grok Build before signing in."));
        }
        if instance.configured_key {
            return Err((
                "start",
                "Remove CURSOR_API_KEY from this provider's environment before using browser sign-in.",
            ));
        }
        let flow = self.with_slot(instance.id, |slot| {
            if slot.operation == Operation::Login
                && slot.flow.as_ref().is_some_and(|flow| flow.owner == owner)
            {
                return Ok(None);
            }
            if slot.operation != Operation::Idle {
                return Err(("start", "Grok Build setup is already in progress."));
            }
            let id = uuid::Uuid::new_v4().to_string();
            let expires = chrono::Utc::now() + TIMEOUT;
            let flow = Arc::new(Flow {
                id: id.clone(),
                owner: owner.to_owned(),
                expires_at: Instant::now() + TIMEOUT,
                stopped: AtomicBool::new(false),
            });
            let mut state = empty(instance.id);
            state["phase"] = json!("starting");
            state["flowId"] = json!(id);
            state["expiresAt"] =
                json!(expires.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
            state["message"] = json!("Starting Grok Build sign-in.");
            *slot = Slot {
                owner: Some(owner.to_owned()),
                state,
                operation: Operation::Login,
                flow: Some(flow.clone()),
            };
            Ok(Some(flow))
        })?;
        let Some(flow) = flow else {
            return Ok(self.watch(instance.id, owner));
        };
        let (sign_in, dir, id) = (
            self.clone(),
            instance.dir.to_owned(),
            instance.id.to_owned(),
        );
        let key_name = format!("T3 Code - {}", instance.display_name);
        // fire-and-forget: the flow ends on success, failure, cancellation or expiry.
        std::thread::spawn(move || {
            let result = stop_sessions().and_then(|()| {
                let live = || !flow.stopped.load(Ordering::Acquire);
                let credentials = super::login(&key_name, flow.expires_at, live, |url| {
                    sign_in.patch(&id, &flow, json!({"phase":"waiting","authorizationUrl":url,
                        "message":"Open the Grok Build sign-in page and finish signing in. This page updates automatically."}));
                })
                .map_err(|detail| ("start", detail))?;
                sign_in.commit(&dir, &id, &flow, &credentials)
            });
            sign_in.finish(&id, &flow, result);
        });
        Ok(self.watch(instance.id, owner))
    }

    fn patch(&self, instance: &str, flow: &Arc<Flow>, patch: Value) {
        self.with_slot(instance, |slot| {
            if slot.current(flow) {
                slot.update(patch);
            }
        });
    }

    /// Saves under the lock, so a cancelled flow never writes a late result.
    fn commit(
        &self,
        dir: &Path,
        instance: &str,
        flow: &Arc<Flow>,
        credentials: &Value,
    ) -> Result<(), Failure> {
        self.with_slot(instance, |slot| {
            if !slot.current(flow) {
                return Ok(());
            }
            slot.update(json!({"phase":"verifying","authorizationUrl":null,"message":"Checking Grok Build sign-in."}));
            save(dir, instance, credentials)
        })
    }

    fn finish(&self, instance: &str, flow: &Arc<Flow>, result: Result<(), Failure>) {
        flow.stopped.store(true, Ordering::Release);
        self.with_slot(instance, |slot| {
            if !slot.current(flow) {
                return;
            }
            let (phase, message) = match result {
                Ok(()) => ("succeeded", "Signed in with Grok Build."),
                Err((_, detail)) => ("failed", detail),
            };
            slot.update(
                json!({"phase":phase,"authorizationUrl":null,"expiresAt":null,"message":message}),
            );
            slot.operation = Operation::Idle;
            slot.flow = None;
        });
    }

    pub(crate) fn cancel(
        &self,
        instance: &str,
        owner: &str,
        flow_id: &str,
    ) -> Result<Value, Failure> {
        self.with_slot(instance, |slot| {
            let flow = slot
                .flow
                .take_if(|flow| flow.owner == owner && flow.id == flow_id)
                .ok_or(("cancel", INACTIVE))?;
            flow.stopped.store(true, Ordering::Release);
            slot.operation = Operation::Idle;
            slot.update(
                json!({"phase":"cancelled","authorizationUrl":null,"expiresAt":null,
                "message":"Grok Build sign-in was cancelled."}),
            );
            Ok::<(), Failure>(())
        })?;
        Ok(self.watch(instance, owner))
    }

    pub(crate) fn complete(&self) -> Result<Value, Failure> {
        Err((
            "complete",
            "Finish signing in on the page that opened. No redirect URL is needed.",
        ))
    }

    /// Node's `logout`: ends any sign-in, stops sessions, then clears the saved credential.
    pub(crate) fn logout(
        &self,
        instance: Instance,
        stop_sessions: impl FnOnce() -> Result<(), Failure>,
    ) -> Result<Value, Failure> {
        self.with_slot(instance.id, |slot| {
            if instance.configured_key {
                return Err((
                    "logout",
                    "Remove CURSOR_API_KEY from this provider's environment to disconnect it.",
                ));
            }
            if slot.operation == Operation::Stopping {
                return Err(("logout", "Grok Build setup is already stopping."));
            }
            slot.operation = Operation::Stopping;
            if let Some(flow) = slot.flow.take() {
                flow.stopped.store(true, Ordering::Release);
            }
            Ok(())
        })?;
        let slot = crate::serve::usage::cursor_credential_slot(instance.dir, instance.id);
        let result = stop_sessions().and_then(|()| match std::fs::remove_file(slot) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err((
                "logout",
                "Could not clear the Grok Build sign-in. Try again.",
            )),
            _ => Ok(()),
        });
        let mut state = empty(instance.id);
        if result.is_ok() {
            state["message"] = json!("Signed out of Grok Build.");
        } else {
            state["phase"] = json!("failed");
            state["message"] = json!("Grok Build sign-out failed. Try again.");
        }
        self.with_slot(instance.id, |slot| {
            *slot = Slot {
                owner: None,
                state,
                operation: Operation::Idle,
                flow: None,
            };
        });
        result.map(|()| self.watch(instance.id, ""))
    }
}

#[cfg(test)]
#[path = "cursor_signin_tests.rs"]
mod tests;
