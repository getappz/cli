//! ChatGPT profile transfer between environments, matching Node's `reconnectProfile`,
//! `importProfile`, `exportProfile` and `subscribeChatGptHandoff`.

use super::*;

pub(super) const IMPORT_INVALID: Failure = (
    "import",
    "The transferred ChatGPT connection is invalid or expired.",
);
const INCOMPLETE: Failure = (
    "export",
    "Complete ChatGPT sign-in before transferring this connection.",
);
const PROFILE_KEYS: [&str; 6] = [
    "clientId",
    "subject",
    "email",
    "redirectUri",
    "connectionLabel",
    "sharingEnabled",
];

/// The `ChatGptReconnectProfile` fields of a saved registration.
fn public(profile: &Map<String, Value>) -> Map<String, Value> {
    profile
        .iter()
        .filter(|(key, _)| PROFILE_KEYS.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// Checks a `ChatGptReconnectProfile` payload as the RPC schema decodes it.
pub(crate) fn valid_profile(value: &Value) -> Option<&Map<String, Value>> {
    let profile = value.as_object()?;
    let text = |key: &str| profile.get(key).is_none_or(Value::is_string);
    let redirect =
        regex::Regex::new(r"^http://(?:127\.0\.0\.1|localhost):[1-9]\d{0,4}/auth/callback$")
            .unwrap();
    let valid = profile
        .get("clientId")
        .and_then(Value::as_str)
        .is_some_and(|id| browser::client_pattern().is_match(id))
        && text("subject")
        && text("connectionLabel")
        && profile
            .get("email")
            .is_none_or(|email| email.is_string() || email.is_null())
        && profile
            .get("redirectUri")
            .is_none_or(|uri| uri.as_str().is_some_and(|uri| redirect.is_match(uri)))
        && profile.get("sharingEnabled").is_none_or(Value::is_boolean)
        && profile
            .get("idTokenHint")
            .is_none_or(|hint| hint.as_str().is_some_and(|hint| hint.len() <= 16_384));
    valid.then_some(profile)
}

/// Checks a `ChatGptTransferredProfile` payload as the RPC schema decodes it.
pub(crate) fn valid_transfer(value: &Value) -> bool {
    let credentials = &value["credentials"];
    let bounded = |key: &str, empty: bool| {
        credentials[key]
            .as_str()
            .is_some_and(|text| text.len() <= 16_384 && (empty || !text.is_empty()))
    };
    let finite = |value: &Value| value.as_f64().is_some_and(f64::is_finite);
    valid_profile(&value["registration"]).is_some()
        && bounded("accessToken", false)
        && bounded("idToken", false)
        && (credentials["refreshToken"].is_null() && credentials.get("refreshToken").is_some()
            || bounded("refreshToken", true))
        && ["clientId", "issuer", "subject"]
            .iter()
            .all(|key| credentials[*key].is_string())
        && finite(&credentials["expiresAt"])
        && credentials
            .get("earliestRefreshAt")
            .is_some_and(|at| at.is_null() || finite(at))
        && credentials["scopes"]
            .as_array()
            .is_some_and(|scopes| scopes.iter().all(Value::is_string))
        && credentials
            .get("email")
            .is_some_and(|email| email.is_null() || email.is_string())
}

/// Node's `reconnectProfile`: the saved registration a handoff signs in with again.
pub(crate) fn reconnect_profile(
    dir: &Path,
    instance: &str,
    method: &str,
) -> Result<Value, Failure> {
    if method == "chatgpt-change-account" {
        return Ok(Value::Null);
    }
    let saved = registrations(dir, instance)?;
    let (active_id, sessions) =
        account::sessions(&account::slot(dir, instance)).map_err(|detail| ("read", detail))?;
    let active = sessions
        .iter()
        .find(|session| Some(session.client_id()) == active_id.as_deref());
    let id = match method.strip_prefix(PROFILE) {
        Some(id) => Some(id.to_owned()),
        None => active
            .map(|session| session.client_id().to_owned())
            .or(saved.last_client_id),
    };
    let Some(registration) = saved
        .profiles
        .iter()
        .find(|profile| Some(client_id(profile)) == id.as_deref())
    else {
        return match method.starts_with(PROFILE) {
            true => Err(("export", "This saved connection is no longer available.")),
            false => Ok(Value::Null),
        };
    };
    let mut profile = public(registration);
    let hint = sessions
        .iter()
        .find(|session| Some(session.client_id()) == id.as_deref())
        .and_then(|session| session.id_token());
    if let Some(hint) = hint.filter(|hint| !hint.is_empty()) {
        profile.insert("idTokenHint".into(), json!(hint));
    }
    Ok(Value::Object(profile))
}

/// Node's `exportProfile`: the completed sign-in with the registration it used.
fn export(dir: &Path, instance: &str) -> Result<Value, Failure> {
    let credentials = account::inspect(&account::slot(dir, instance)).map_err(|_| INCOMPLETE)?;
    if credentials.id_token().is_none() || credentials.issuer().is_none() {
        return Err(INCOMPLETE);
    }
    let registration = registrations(dir, instance)?
        .profiles
        .into_iter()
        .find(|profile| client_id(profile) == credentials.client_id())
        .ok_or(INCOMPLETE)?;
    Ok(json!({"registration":public(&registration),"credentials":credentials}))
}

impl SignIn {
    /// Node's `importProfile` validation: the issuer, sharing scope, lifetime and identity.
    fn check_transfer(
        &self,
        profile: &Value,
        credentials: &account::Account,
    ) -> Result<(), Failure> {
        let endpoints = discover(self.discovery())?;
        let registration = &profile["registration"];
        let issuer = endpoints["issuer"].as_str().unwrap_or_default();
        if registration["clientId"] != credentials.client_id()
            || credentials.issuer() != Some(issuer)
            || !credentials.sharing()
            || credentials.expires_at() <= browser::now_ms()
        {
            return Err(IMPORT_INVALID);
        }
        let claims = browser::id_claims(
            credentials.id_token().unwrap_or_default(),
            credentials.client_id(),
            issuer,
            endpoints["jwks_uri"].as_str().unwrap_or_default(),
            &self.keys,
        )
        .map_err(|()| {
            (
                "import",
                "The transferred ChatGPT identity could not be verified.",
            )
        })?;
        let email = json!(credentials.email);
        if claims["sub"] != credentials.subject()
            || registration["subject"] != credentials.subject()
            || claims.get("email").unwrap_or(&Value::Null) != &email
            || registration
                .get("email")
                .is_some_and(|saved| saved != &email)
        {
            return Err((
                "import",
                "The transferred ChatGPT identity does not match its profile.",
            ));
        }
        Ok(())
    }

    /// Node's `importProfile`: stops the instance's sessions, then saves and activates the transfer.
    pub(crate) fn import_profile(
        &self,
        dir: &Path,
        instance: &str,
        profile: &Value,
        stop_sessions: impl FnOnce() -> Result<(), Failure>,
    ) -> Result<Value, Failure> {
        let credentials: account::Account =
            serde_json::from_value(profile["credentials"].clone()).map_err(|_| IMPORT_INVALID)?;
        self.check_transfer(profile, &credentials)?;
        let previous = self
            .claim(dir, instance)
            .map_err(|detail| ("import", detail))?;
        let result = stop_sessions().and_then(|()| {
            let slot = account::slot(dir, instance);
            let lease = lease(&slot)?;
            let mut registration = profile["registration"]
                .as_object()
                .cloned()
                .unwrap_or_default();
            registration.remove("idTokenHint");
            let existing = registrations(dir, instance)?;
            if existing.profiles.iter().any(|saved| {
                client_id(saved) == credentials.client_id()
                    && saved
                        .get("subject")
                        .and_then(Value::as_str)
                        .is_some_and(|subject| subject != credentials.subject())
            }) {
                return Err((
                    "import",
                    "The transferred identity conflicts with the saved ChatGPT connection.",
                ));
            }
            save_registration(dir, instance, registration)?;
            let record = serde_json::to_value(&credentials)
                .map_err(|_| ("save", "Could not save the ChatGPT connection."))?;
            account::store_session(&slot, &lease, record, true).map_err(|detail| ("save", detail))
        });
        let mut state = empty(instance);
        state["phase"] = json!(if result.is_ok() {
            "succeeded"
        } else {
            "failed"
        });
        if let Err((_, detail)) = result {
            state["message"] = json!(detail);
        }
        let state = self.settle(instance, with_methods(dir, instance, state, &previous));
        result.map(|()| state)
    }

    /// Node's `subscribeChatGptHandoff`: a sign-in kept in a private, temporary store until exported.
    pub(crate) fn handoff(&self, dir: &Path, request: HandoffRequest) -> Result<Handoff, Failure> {
        let failed = ("start", "Could not start sign-in. Try again.");
        let secrets = dir.join("secrets");
        std::fs::create_dir_all(&secrets).map_err(|_| failed)?;
        let home = tempfile::Builder::new()
            .prefix(HANDOFF_PREFIX)
            .tempdir_in(secrets)
            .map_err(|_| failed)?;
        let lock = std::fs::File::create(home.path().join(HANDOFF_LOCK)).map_err(|_| failed)?;
        lock.try_lock().map_err(|_| failed)?;
        let sign_in = Arc::new(SignIn {
            discovery: self.discovery.clone(),
            ..SignIn::default()
        });
        let hint = request
            .profile
            .as_ref()
            .and_then(|profile| profile.get("idTokenHint"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        if let Some(mut registration) = request.profile {
            registration.remove("idTokenHint");
            save_registration(home.path(), &request.instance, registration)?;
        }
        sign_in.begin(
            home.path(),
            &request.instance,
            &request.owner,
            Some("chatgpt"),
            Some(&request.return_url),
            false,
            // The handoff signs in to its own temporary store, so no session uses it yet.
            Some(request.environment_id),
            hint,
            || Ok(()),
        )?;
        Ok(Handoff {
            sign_in,
            _lock: lock,
            home,
            instance: request.instance,
            owner: request.owner,
        })
    }
}

const HANDOFF_PREFIX: &str = "chatgpt-handoff-";
const HANDOFF_LOCK: &str = ".handoff.lock";

/// Removes handoff stores a crash left behind. A live handoff holds its lock, so it is skipped;
/// a store without a lock file is skipped while young, since its handoff may still be creating it.
pub(crate) fn remove_stale_handoffs(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir.join("secrets")) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry
            .file_name()
            .to_string_lossy()
            .starts_with(HANDOFF_PREFIX)
            || !entry.file_type().is_ok_and(|kind| kind.is_dir())
        {
            continue;
        }
        let path = entry.path();
        let stale = match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path.join(HANDOFF_LOCK))
        {
            // A handoff only locks the store it just created, so an unlocked one never becomes live again.
            Ok(lock) => lock.try_lock().is_ok(),
            Err(_) => entry
                .metadata()
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age > std::time::Duration::from_secs(60)),
        };
        if stale {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

pub(crate) struct HandoffRequest {
    pub(crate) instance: String,
    pub(crate) owner: String,
    pub(crate) environment_id: String,
    pub(crate) return_url: String,
    pub(crate) profile: Option<Map<String, Value>>,
}

pub(crate) struct Handoff {
    sign_in: Arc<SignIn>,
    // Declared before `home` so the lock closes before the store is deleted.
    _lock: std::fs::File,
    home: tempfile::TempDir,
    instance: String,
    owner: String,
}

impl Handoff {
    /// The current `ChatGptHandoffState`; the stream ends after a finished, failed or cancelled one.
    pub(crate) fn poll(&self) -> Result<Value, Failure> {
        let state = self
            .sign_in
            .watch(self.home.path(), &self.instance, &self.owner);
        if state["phase"] == "succeeded" {
            return Ok(
                json!({"phase":"finished","profile":export(self.home.path(), &self.instance)?}),
            );
        }
        Ok(json!({"phase":"auth","state":state}))
    }

    pub(crate) fn instance(&self) -> &str {
        &self.instance
    }

    pub(crate) fn ends(state: &Value) -> bool {
        state["phase"] == "finished"
            || matches!(
                state["state"]["phase"].as_str(),
                Some("failed" | "cancelled")
            )
    }
}

impl Drop for Handoff {
    fn drop(&mut self) {
        self.sign_in.stop(&self.instance);
    }
}
