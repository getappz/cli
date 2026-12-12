use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const SHARING: &str = "chatgpt.tokens.use.direct";
const SIGN_IN: &str = "Sign in with ChatGPT to use managed Codex.";
const READ_ERROR: &str = "The saved ChatGPT connection could not be read. Sign in again.";
const SAVE_ERROR: &str = "Could not save the ChatGPT connection.";
const RENEW_ERROR: &str = "Could not renew the ChatGPT connection. Retry, or sign in again.";
const LOCK_ERROR: &str = "Could not lock the ChatGPT connection for an update. Try again.";

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Account {
    client_id: String,
    pub(super) access_token: String,
    refresh_token: Option<String>,
    expires_at: f64,
    earliest_refresh_at: Option<f64>,
    scopes: Vec<String>,
    subject: String,
    pub(super) email: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    id_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    issuer: Option<String>,
}

impl Account {
    pub(super) fn profile_key(&self) -> String {
        let selector = json!([self.client_id, self.subject, self.id_token]);
        format!("{:x}", Sha256::digest(selector.to_string()))
    }

    pub(super) fn client_id(&self) -> &str {
        &self.client_id
    }

    pub(super) fn sharing(&self) -> bool {
        self.scopes.iter().any(|scope| scope == SHARING)
    }

    pub(super) fn subject(&self) -> &str {
        &self.subject
    }

    pub(super) fn id_token(&self) -> Option<&str> {
        self.id_token.as_deref()
    }

    pub(super) fn expires_at(&self) -> f64 {
        self.expires_at
    }

    pub(super) fn issuer(&self) -> Option<&str> {
        self.issuer.as_deref()
    }

    pub(super) fn refresh_token(&self) -> Option<&str> {
        self.refresh_token
            .as_deref()
            .filter(|token| !token.is_empty())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Sessions {
    active_client_id: Option<String>,
    sessions: Vec<Account>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Stored {
    Sessions(Sessions),
    Legacy(Account),
}

pub(super) fn slot(dir: &Path, instance: &str) -> PathBuf {
    store(dir, "codex-chatgpt", instance)
}

pub(super) fn store(dir: &Path, driver: &str, instance: &str) -> PathBuf {
    // ProviderCredentialStore hashes the driver length, driver and binding as a tuple.
    let key = Sha256::digest(format!("{}:{driver}{instance}", driver.len()));
    dir.join("secrets")
        .join(format!("provider-auth-{key:x}.bin"))
}

/// Writes a secret slot the way Node's ServerSecretStore does: a private file replaced atomically.
pub(super) fn write_slot(path: &Path, value: &impl Serialize) -> Result<(), ()> {
    let parent = path.parent().ok_or(())?;
    fs::create_dir_all(parent).map_err(drop)?;
    let mut file = tempfile::NamedTempFile::new_in(parent).map_err(drop)?;
    serde_json::to_writer(&mut file, value).map_err(drop)?;
    file.flush()
        .and_then(|_| file.as_file().sync_all())
        .map_err(drop)?;
    file.persist(path).map_err(drop)?;
    Ok(())
}

/// The active client id and every saved session; a missing slot has none.
pub(super) fn sessions(path: &Path) -> Result<(Option<String>, Vec<Account>), &'static str> {
    match read(path) {
        Ok(saved) => Ok((saved.active_client_id, saved.sessions)),
        Err(SIGN_IN) => Ok((None, Vec::new())),
        Err(error) => Err(error),
    }
}

/// Node's `save`: replaces this client's session and makes it active when asked.
pub(super) fn store_session(
    path: &Path,
    lease: &Lease,
    record: Value,
    activate: bool,
) -> Result<(), &'static str> {
    let account: Account = serde_json::from_value(record).map_err(|_| SAVE_ERROR)?;
    let mut saved = match read(path) {
        Err(SIGN_IN) => Sessions {
            active_client_id: None,
            sessions: Vec::new(),
        },
        saved => saved?,
    };
    if activate {
        saved.active_client_id = Some(account.client_id.clone());
    }
    saved
        .sessions
        .retain(|session| session.client_id != account.client_id);
    saved.sessions.push(account);
    lease.check()?;
    saved.save(path)
}

/// Node's `clearTokens`: drops the active session and keeps the others inactive.
pub(super) fn clear_active(path: &Path, lease: &Lease) -> Result<Option<Account>, &'static str> {
    let mut saved = match read(path) {
        Err(SIGN_IN) => return Ok(None),
        saved => saved?,
    };
    let Ok(index) = saved.active() else {
        return Ok(None);
    };
    let account = saved.sessions.remove(index);
    saved.active_client_id = None;
    lease.check()?;
    saved
        .save(path)
        .map_err(|_| "Could not clear the ChatGPT connection. Try again.")?;
    Ok(Some(account))
}

fn read(path: &Path) -> Result<Sessions, &'static str> {
    let file = File::open(path).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            SIGN_IN
        } else {
            READ_ERROR
        }
    })?;
    if !file
        .metadata()
        .is_ok_and(|meta| meta.is_file() && meta.len() <= 1024 * 1024)
    {
        return Err(READ_ERROR);
    }
    match serde_json::from_reader(file.take(1024 * 1024)).map_err(|_| READ_ERROR)? {
        Stored::Sessions(saved) => Ok(saved),
        Stored::Legacy(account) => Ok(Sessions {
            active_client_id: Some(account.client_id.clone()),
            sessions: vec![account],
        }),
    }
}

impl Sessions {
    fn active(&self) -> Result<usize, &'static str> {
        self.sessions
            .iter()
            .position(|account| Some(&account.client_id) == self.active_client_id.as_ref())
            .ok_or(SIGN_IN)
    }

    fn save(&self, path: &Path) -> Result<(), &'static str> {
        if self.sessions.is_empty() {
            return match fs::remove_file(path) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => Err(SAVE_ERROR),
                _ => Ok(()),
            };
        }
        write_slot(path, self).map_err(|_| SAVE_ERROR)
    }

    fn disconnect(
        &mut self,
        index: usize,
        path: &Path,
        remember: impl FnOnce(&Account),
    ) -> Result<Account, &'static str> {
        remember(&self.sessions[index]);
        self.sessions.remove(index);
        self.active_client_id = None;
        self.save(path)?;
        Err("Your ChatGPT connection expired or was disconnected. Sign in again.")
    }
}

pub(super) fn inspect(path: &Path) -> Result<Account, &'static str> {
    let mut saved = read(path)?;
    let index = saved.active()?;
    Ok(saved.sessions.swap_remove(index))
}

// Match Node's proper-lockfile lock directory. Its two-minute stale threshold exceeds
// the renewal deadline, so a Rust process never needs to heartbeat an owned lease.
pub(super) struct Lease {
    path: PathBuf,
    created: SystemTime,
}

impl Lease {
    fn stamp(path: &Path) -> io::Result<SystemTime> {
        let metadata = fs::symlink_metadata(path)?;
        if !metadata.is_dir() {
            return Err(io::Error::other("Invalid credential lock"));
        }
        metadata.modified()
    }

    pub(super) fn acquire(path: &Path) -> Result<Self, &'static str> {
        let path = path.with_extension("bin.lock");
        let deadline = Instant::now() + Duration::from_secs(40);
        loop {
            match fs::create_dir(&path) {
                Ok(()) => {
                    let created = Self::stamp(&path).map_err(|_| LOCK_ERROR)?;
                    return Ok(Self { path, created });
                }
                Err(error)
                    if error.kind() == io::ErrorKind::AlreadyExists
                        && Instant::now() < deadline =>
                {
                    let stale = Self::stamp(&path).is_ok_and(|time| {
                        time.elapsed()
                            .is_ok_and(|age| age >= Duration::from_secs(120))
                            && Self::stamp(&path).is_ok_and(|current| current == time)
                    });
                    if !stale || fs::remove_dir(&path).is_err() {
                        std::thread::sleep(Duration::from_millis(500));
                    }
                }
                Err(_) => return Err(LOCK_ERROR),
            }
        }
    }

    fn check(&self) -> Result<(), &'static str> {
        Self::stamp(&self.path)
            .is_ok_and(|stamp| stamp == self.created)
            .then_some(())
            .ok_or(LOCK_ERROR)
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if self.check().is_ok() {
            let _ = fs::remove_dir(&self.path);
        }
    }
}

pub(super) fn access(
    path: &Path,
    expected_profile: Option<&str>,
    renew: impl FnOnce(&str, &str) -> Result<Renewed, RenewalError>,
    remember: impl FnOnce(&Account),
) -> Result<Account, &'static str> {
    if !path.parent().is_some_and(Path::is_dir) {
        return Err(SIGN_IN);
    }
    let lease = Lease::acquire(path)?;
    let mut saved = read(path)?;
    let index = saved.active()?;
    let account = &mut saved.sessions[index];
    if expected_profile.is_some_and(|profile| profile != account.profile_key()) {
        return Err("The ChatGPT connection changed. Start a new session.");
    }
    if !account.sharing() {
        return Err("Token sharing is disabled. Sign in with ChatGPT and enable token sharing.");
    }
    let now = time_ms();
    if account.expires_at - now > 60_000.0 {
        return Ok(saved.sessions.swap_remove(index));
    }
    if account.earliest_refresh_at.is_some_and(|at| at > now) {
        return if account.expires_at > now {
            Ok(saved.sessions.swap_remove(index))
        } else {
            Err("ChatGPT cannot renew this connection yet. Try again shortly.")
        };
    }
    let Some(refresh) = account
        .refresh_token
        .as_deref()
        .filter(|value| !value.is_empty())
    else {
        lease.check()?;
        return saved.disconnect(index, path, remember);
    };
    let renewed = match renew(&account.client_id, refresh) {
        Ok(renewed)
            if !renewed.access_token.is_empty()
                && !renewed.refresh_token.is_empty()
                && renewed.expires_in > 0
                && renewed.token_type.eq_ignore_ascii_case("bearer") =>
        {
            renewed
        }
        Ok(_) => return Err("ChatGPT returned an invalid renewal. Sign in again."),
        Err(RenewalError::Disconnected) => {
            lease.check()?;
            return saved.disconnect(index, path, remember);
        }
        Err(RenewalError::InvalidClient) => {
            return Err(
                "OpenAI rejected this app's client registration. Reconnect in Appz Studio.",
            );
        }
        Err(RenewalError::Temporary) => return Err(RENEW_ERROR),
    };
    account.access_token = renewed.access_token;
    account.refresh_token = Some(renewed.refresh_token);
    account.expires_at = time_ms() + renewed.expires_in as f64 * 1000.0;
    account.earliest_refresh_at = match renewed.earliest_refresh_at {
        Value::Number(number) => number
            .as_f64()
            .map(|seconds| seconds * 1000.0)
            .filter(|ms| ms.is_finite()),
        Value::String(date) => chrono::DateTime::parse_from_rfc3339(&date)
            .ok()
            .map(|date| date.timestamp_millis() as f64),
        _ => None,
    };
    account.scopes = renewed
        .scope
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    lease.check()?;
    saved.save(path)?;
    let account = saved.sessions.swap_remove(index);
    if !account.sharing() {
        return Err("ChatGPT token sharing is no longer enabled. Sign in again.");
    }
    Ok(account)
}

fn time_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
        * 1000.0
}

#[derive(Deserialize)]
pub(super) struct Renewed {
    access_token: String,
    refresh_token: String,
    token_type: String,
    expires_in: u64,
    scope: String,
    #[serde(default)]
    earliest_refresh_at: Value,
}

pub(super) enum RenewalError {
    Disconnected,
    InvalidClient,
    Temporary,
}

fn json_body<T: serde::de::DeserializeOwned>(response: ureq::Response) -> Result<T, RenewalError> {
    serde_json::from_reader(response.into_reader().take(128 * 1024))
        .map_err(|_| RenewalError::Temporary)
}

pub(super) fn renew(client: &str, refresh: &str) -> Result<Renewed, RenewalError> {
    const ISSUER: &str = "https://auth.openai.com";
    let deadline = Instant::now() + Duration::from_secs(20);
    let agent = ureq::AgentBuilder::new().redirects(0).build();
    let metadata: Value = json_body(
        agent
            .get(&format!("{ISSUER}/.well-known/openid-configuration"))
            .timeout(deadline.saturating_duration_since(Instant::now()))
            .call()
            .map_err(|_| RenewalError::Temporary)?,
    )?;
    let endpoint = metadata["token_endpoint"]
        .as_str()
        .ok_or(RenewalError::Temporary)?;
    let url = url::Url::parse(endpoint).map_err(|_| RenewalError::Temporary)?;
    if metadata["issuer"] != ISSUER
        || url.origin().ascii_serialization() != ISSUER
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(RenewalError::Temporary);
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(RenewalError::Temporary);
    }
    match agent
        .post(url.as_str())
        .timeout(remaining)
        .set("Accept", "application/json")
        .send_form(&[
            ("grant_type", "refresh_token"),
            ("client_id", client),
            ("refresh_token", refresh),
            ("resource", "https://api.openai.com/v1"),
        ]) {
        Ok(response) if (200..300).contains(&response.status()) => json_body(response),
        Err(ureq::Error::Status(_, response)) => {
            let body: Value = json_body(response)?;
            Err(match body["error"].as_str() {
                Some(
                    "invalid_grant"
                    | "invalid_refresh_token"
                    | "token_expired"
                    | "refresh_token_expired"
                    | "refresh_token_invalidated"
                    | "refresh_token_reused",
                ) => RenewalError::Disconnected,
                Some("invalid_client") => RenewalError::InvalidClient,
                _ => RenewalError::Temporary,
            })
        }
        _ => Err(RenewalError::Temporary),
    }
}
