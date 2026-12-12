//! Node's `AcpRegistryRuntimeCoordinator` URL sign-in: an ACP Registry agent's `url` elicitation
//! waits for the user to accept it in provider settings, which show it as the instance's
//! `auth.action`. A newer request declines the one before it, and each lapses after ten minutes.
use crate::serve::acp_registry::{opaque, web_url};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        LazyLock, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

const TTL: Duration = Duration::from_secs(10 * 60);
const METHODS: [&str; 3] = [
    "elicitation/create",
    "session/elicitation",
    "_session/elicitation",
];

struct Pending {
    id: u64,
    action: Value,
    expires: Instant,
    consent: mpsc::SyncSender<bool>,
}

static PENDING: LazyLock<Mutex<BTreeMap<super::Key, Pending>>> = LazyLock::new(Mutex::default);
static NEXT: AtomicU64 = AtomicU64::new(0);

fn pending() -> MutexGuard<'static, BTreeMap<super::Key, Pending>> {
    PENDING.lock().unwrap_or_else(|error| error.into_inner())
}

pub(crate) fn is_elicitation(method: &str) -> bool {
    METHODS.contains(&method)
}

/// The action a `url` elicitation asks for, or `None` when it must be declined.
pub(crate) fn action(params: &Value) -> Option<Value> {
    if params["mode"] != "url" {
        return None;
    }
    let url = web_url(&params["url"])?;
    let id = opaque(&params["elicitationId"], 128)?;
    let message: String = params["message"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .chars()
        .take(1_024)
        .collect();
    Some(json!({"elicitationId":id,"url":url,"message":message}))
}

/// Shows `action` on `instance` and waits for the user: false when declined, replaced, expired
/// or no longer `active`.
pub(crate) fn request(
    dir: &Path,
    instance: &str,
    mut action: Value,
    active: &dyn Fn() -> bool,
) -> bool {
    let format =
        |at: chrono::DateTime<chrono::Utc>| at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let now = chrono::Utc::now();
    action["createdAt"] = format(now).into();
    action["expiresAt"] = format(now + chrono::Duration::from_std(TTL).unwrap_or_default()).into();
    let (consent, answer) = mpsc::sync_channel(1);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let key = (dir.to_owned(), instance.to_owned());
    let expires = Instant::now() + TTL;
    let previous = pending().insert(
        key.clone(),
        Pending {
            id,
            action,
            expires,
            consent,
        },
    );
    if let Some(previous) = previous {
        let _ = previous.consent.try_send(false);
    }
    super::changed();
    let accepted = loop {
        let wait = expires.saturating_duration_since(Instant::now());
        if !active() || wait.is_zero() {
            break false;
        }
        match answer.recv_timeout(wait.min(Duration::from_millis(250))) {
            Ok(accepted) => break accepted,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break false,
        }
    };
    let mut map = pending();
    if map.get(&key).is_some_and(|pending| pending.id == id) {
        map.remove(&key);
        drop(map);
        super::changed();
    }
    accepted
}

/// `server.acceptAcpRegistryUrlAuth`: whether the named pending request was accepted.
pub(crate) fn accept(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let (Some(instance), Some(elicitation)) = (
        payload["instanceId"].as_str(),
        payload["elicitationId"].as_str(),
    ) else {
        return Err(Value::Null);
    };
    let map = pending();
    let accepted = map
        .get(&(dir.to_owned(), instance.to_owned()))
        .filter(|pending| pending.action["elicitationId"] == elicitation)
        .is_some_and(|pending| {
            let live = Instant::now() < pending.expires;
            pending.consent.try_send(live).is_ok() && live
        });
    Ok(json!({"accepted":accepted}))
}

/// The pending action `instance` shows, if any.
pub(super) fn current(dir: &Path, instance: &str) -> Option<Value> {
    pending()
        .get(&(PathBuf::from(dir), instance.to_owned()))
        .map(|pending| pending.action.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_url_request_waits_for_its_own_acceptance() {
        let dir = Path::new("url-auth-test");
        let params = json!({"mode":"url","elicitationId":"e1","url":"https://login.test/x",
            "message":" Sign in "});
        let action = action(&params).unwrap();
        assert_eq!(
            action,
            json!({"elicitationId":"e1","url":"https://login.test/x","message":"Sign in"})
        );
        assert!(super::action(&json!({"mode":"form"})).is_none());
        assert!(
            super::action(&json!({"mode":"url","elicitationId":"e","url":"file:///x"})).is_none()
        );

        let waiting = std::thread::spawn(move || request(dir, "fake", action, &|| true));
        while current(dir, "fake").is_none() {
            std::thread::yield_now();
        }
        assert_eq!(current(dir, "fake").unwrap()["url"], "https://login.test/x");
        let answer =
            |id: &str| accept(dir, &json!({"instanceId":"fake","elicitationId":id})).unwrap();
        assert_eq!(answer("other"), json!({"accepted":false}));
        assert_eq!(answer("e1"), json!({"accepted":true}));
        assert!(waiting.join().unwrap());
        assert!(current(dir, "fake").is_none());
        assert_eq!(answer("e1"), json!({"accepted":false}));
    }

    #[test]
    fn a_newer_request_declines_the_one_before_it() {
        let dir = Path::new("url-auth-replace-test");
        let action =
            |id: &str| json!({"elicitationId":id,"url":"https://login.test/","message":""});
        let first = std::thread::spawn(move || request(dir, "fake", action("a"), &|| true));
        while current(dir, "fake").is_none() {
            std::thread::yield_now();
        }
        let second = std::thread::spawn(move || request(dir, "fake", action("b"), &|| true));
        assert!(!first.join().unwrap());
        while current(dir, "fake").is_none_or(|action| action["elicitationId"] != "b") {
            std::thread::yield_now();
        }
        accept(dir, &json!({"instanceId":"fake","elicitationId":"b"})).unwrap();
        assert!(second.join().unwrap());
        assert!(!request(dir, "fake", action("c"), &|| false));
    }
}
