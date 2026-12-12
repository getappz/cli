use super::*;
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD as B64},
};
use ring::signature::{self, Ed25519KeyPair, KeyPair};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{net::SocketAddr, sync::Arc};
use tokio::io::{AsyncBufReadExt, BufReader};

const SIGNING_KEY: &str = "cloud-link-ed25519-key-pair";
const MINT_KEY: &str = "cloud-mint-ed25519-public-key";
const ISSUER: &str = "cloud-relay-issuer";
const ORIGIN: &str = "cloud-endpoint-confirmed-origin";
const PRIVATE_KEY_PREFIX: &[u8] = &[
    0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20,
];
const PUBLIC_KEY_PREFIX: &[u8] = &[
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredKey {
    private_key: String,
    public_key: String,
}

struct SigningKey {
    key: Ed25519KeyPair,
    public_key: String,
}

fn pem(kind: &str, der: &[u8]) -> String {
    format!(
        "-----BEGIN {kind}-----\n{}\n-----END {kind}-----",
        STANDARD.encode(der)
    )
}

fn read_pem(pem: &str, kind: &str) -> Option<Vec<u8>> {
    let pem = pem.replace("\\n", "\n");
    let body = pem
        .trim()
        .strip_prefix(&format!("-----BEGIN {kind}-----"))?
        .strip_suffix(&format!("-----END {kind}-----"))?;
    STANDARD
        .decode(body.split_whitespace().collect::<String>())
        .ok()
}

fn public_key(pem: &str) -> Option<[u8; 32]> {
    read_pem(pem, "PUBLIC KEY")?
        .strip_prefix(PUBLIC_KEY_PREFIX)?
        .try_into()
        .ok()
}

impl SigningKey {
    fn load(secrets: &Secrets, create: bool) -> Result<Self> {
        let stored = if let Some(pair) = secrets.get(SIGNING_KEY)? {
            serde_json::from_str(&pair)?
        } else if let (Some(private_key), Some(public_key)) = (
            secrets.get("cloud-link-ed25519-private-key")?,
            secrets.get("cloud-link-ed25519-public-key")?,
        ) {
            StoredKey {
                private_key,
                public_key,
            }
        } else if create {
            let mut seed = [0; 32];
            getrandom::fill(&mut seed).map_err(|error| error.to_string())?;
            let der = [PRIVATE_KEY_PREFIX, &seed].concat();
            let key = Ed25519KeyPair::from_pkcs8_maybe_unchecked(&der)
                .map_err(|_| "Invalid Connect signing key.")?;
            let public_key = pem(
                "PUBLIC KEY",
                &[PUBLIC_KEY_PREFIX, key.public_key().as_ref()].concat(),
            );
            secrets.set(
                SIGNING_KEY,
                &serde_json::to_vec(&json!({
                    "publicKey": public_key, "privateKey": pem("PRIVATE KEY", der.as_ref())
                }))?,
            )?;
            return Ok(Self { key, public_key });
        } else {
            return Err("Missing Connect signing key.".into());
        };
        let der = read_pem(&stored.private_key, "PRIVATE KEY")
            .ok_or("Invalid Connect private key PEM.")?;
        let key = Ed25519KeyPair::from_pkcs8_maybe_unchecked(&der)
            .map_err(|_| "Invalid Connect private key.")?;
        let public = public_key(&stored.public_key).ok_or("Invalid Connect public key.")?;
        if public != key.public_key().as_ref() {
            return Err("Connect signing keys do not match.".into());
        }
        Ok(Self {
            key,
            public_key: pem("PUBLIC KEY", &[PUBLIC_KEY_PREFIX, &public].concat()),
        })
    }

    fn sign(&self, typ: &str, claims: &Value) -> Result<String> {
        let header = B64.encode(serde_json::to_vec(&json!({"alg":"EdDSA","typ":typ}))?);
        let payload = B64.encode(serde_json::to_vec(claims)?);
        let message = format!("{header}.{payload}");
        Ok(format!(
            "{message}.{}",
            B64.encode(self.key.sign(message.as_bytes()))
        ))
    }
}

pub(super) fn relay_http(timeout: Duration) -> Result<ureq::Agent> {
    use rustls::pki_types::{CertificateDer, pem::PemObject};
    let mut builder = ureq::AgentBuilder::new().redirects(0).timeout(timeout);
    if let Some(path) = env::var_os("SSL_CERT_FILE").filter(|path| !path.is_empty()) {
        let mut roots =
            rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let certificates =
            CertificateDer::pem_file_iter(path)?.collect::<std::result::Result<Vec<_>, _>>()?;
        if roots.add_parsable_certificates(certificates).0 == 0 {
            return Err("SSL_CERT_FILE contains no usable trust anchors.".into());
        }
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
        builder = builder.tls_config(Arc::new(config));
    }
    Ok(builder.build())
}

#[derive(Debug)]
struct RelayStatus {
    status: u16,
    /// The relay's `Retry-After`, capped at 15 minutes like Node's relay client.
    retry_after: Option<Duration>,
    /// Node retries only a 401 for an expired proof (clock skew); any other 401 is permanent.
    expired_proof: bool,
}

impl RelayStatus {
    fn revoked(&self) -> bool {
        self.status == 401 && !self.expired_proof
    }

    /// Node's `filterRelayResponse`: every 4xx except 408 and 429 is a rejection; the rest is unavailable.
    fn unavailable(&self) -> bool {
        !(400..500).contains(&self.status)
            || matches!(self.status, 408 | 429)
            || (self.status == 401 && self.expired_proof)
    }
}

impl std::fmt::Display for RelayStatus {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "Connect relay returned HTTP {}.", self.status)
    }
}

impl std::error::Error for RelayStatus {}

#[derive(Debug)]
struct RelayUnreachable;

impl std::fmt::Display for RelayUnreachable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Could not reach the Connect relay.")
    }
}

impl std::error::Error for RelayUnreachable {}

/// `Retry-After` as delay-seconds or an HTTP date (RFC 9110 section 10.2.3).
fn retry_after(value: &str) -> Option<Duration> {
    const MAX: Duration = Duration::from_secs(15 * 60);
    let value = value.trim();
    let wait = if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
        Duration::from_secs(value.parse().unwrap_or(u64::MAX))
    } else {
        let at = chrono::DateTime::parse_from_rfc2822(value).ok()?;
        (at.with_timezone(&chrono::Utc) - chrono::Utc::now())
            .to_std()
            .ok()?
    };
    (!wait.is_zero()).then(|| wait.min(MAX))
}

fn relay_post(
    relay: &Url,
    path: &str,
    token: &str,
    payload: &Value,
    timeout: u64,
) -> Result<Value> {
    let response = relay_http(Duration::from_secs(timeout))?
        .post(relay.join(path)?.as_str())
        .set("Authorization", &format!("Bearer {token}"))
        .set("Content-Type", "application/json")
        .send_string(&serde_json::to_string(payload)?)
        .map_err(|error| -> Box<dyn std::error::Error> {
            match error {
                ureq::Error::Status(status, response) => {
                    // Node reads Retry-After only from unavailable responses, never from a 401.
                    let retry_after = (status != 401)
                        .then(|| response.header("retry-after").and_then(retry_after))
                        .flatten();
                    let expired_proof = status == 401
                        && oauth::read_json(response).is_ok_and(|body| {
                            body["_tag"] == "RelayEnvironmentLinkProofExpiredError"
                        });
                    RelayStatus {
                        status,
                        retry_after,
                        expired_proof,
                    }
                    .into()
                }
                ureq::Error::Transport(_) => RelayUnreachable.into(),
            }
        })?;
    if !(200..300).contains(&response.status()) {
        return Err(RelayStatus {
            status: response.status(),
            retry_after: None,
            expired_proof: false,
        }
        .into());
    }
    oauth::read_json(response)
}

fn field<'a>(value: &'a Value, name: &str) -> Result<&'a str> {
    value[name]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("Missing Connect field {name}.").into())
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn claims(issuer: &str, audience: &str, subject: &str, issued: i64, expires: i64) -> Value {
    json!({"iss":issuer,"aud":audience,"sub":subject,"iat":issued,"exp":expires,"jti":uuid::Uuid::new_v4().to_string()})
}

#[derive(PartialEq, Eq)]
pub(crate) struct ActivityLink {
    relay: Url,
    issuer: String,
    credential: String,
}

impl ActivityLink {
    pub(crate) fn load(dir: &Path) -> Result<Option<Self>> {
        let secrets = Secrets(dir.join("secrets"));
        if secrets.get(PUBLISH)?.as_deref() != Some("true") || secrets.get(REVOKED)?.is_some() {
            return Ok(None);
        }
        require_allowed()?;
        let Some(relay) = secrets.get(RELAY_URL)?.as_deref().and_then(secure_origin) else {
            return Ok(None);
        };
        let Some(credential) = secrets
            .get(RELAY_CREDENTIAL)?
            .filter(|value| !value.is_empty())
        else {
            return Ok(None);
        };
        let issuer = secrets
            .get(ISSUER)?
            .and_then(|value| secure_origin(value.trim()))
            .unwrap_or_else(|| relay.clone())
            .origin()
            .ascii_serialization();
        Ok(Some(Self {
            relay,
            issuer,
            credential,
        }))
    }

    pub(crate) fn publish(
        &self,
        dir: &Path,
        environment: &str,
        thread: &str,
        state: &Value,
    ) -> Result<bool> {
        if Self::load(dir)?.as_ref() != Some(self) {
            return Ok(false);
        }
        let key = SigningKey::load(&Secrets(dir.join("secrets")), false)?;
        let issued = now();
        let mut proof = claims(
            &format!("t3-env:{environment}"),
            &self.issuer,
            environment,
            issued,
            issued + 300,
        );
        proof["environmentId"] = environment.into();
        proof["threadId"] = thread.into();
        proof["state"] = state.clone();
        let proof = key.sign("t3-env-activity+jwt", &proof)?;
        let mut url = self.relay.clone();
        url.path_segments_mut()
            .expect("HTTPS origin")
            .pop_if_empty()
            .extend([
                "v1",
                "environments",
                environment,
                "threads",
                thread,
                "agent-activity",
            ]);
        let reply = relay_post(
            &self.relay,
            url.path(),
            &self.credential,
            &json!({"state": state, "proof": proof}),
            10,
        )?;
        Ok(reply["ok"] == true)
    }
}

pub(super) fn lock(secrets: &Secrets) -> io::Result<fs::File> {
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(secrets.0.join("cloud-native-link.lock"))?;
    lock.lock()?;
    Ok(lock)
}

pub(crate) fn start(
    dir: &Path,
    address: SocketAddr,
    descriptor: &Value,
) -> Result<Option<Connector>> {
    let Some(config) = Config::load() else {
        return Ok(None);
    };
    let secrets = Secrets(dir.join("secrets"));
    let Some(mode) = secrets.get(DESIRED)? else {
        return Ok(None);
    };
    if secrets.get(REVOKED)?.is_some() {
        return Ok(None);
    }
    require_allowed()?;
    if !address.ip().is_loopback() {
        return Err("T3 Connect requires a local loopback origin.".into());
    }
    let managed = mode != "publish_only";
    let executable = if managed {
        Some(available_executable(dir)?)
    } else {
        None
    };
    let key = {
        let _guard = lock(&secrets)?;
        SigningKey::load(&secrets, true)?
    };
    let id = field(descriptor, "environmentId")?;
    let issuer = config.relay.origin().ascii_serialization();
    let origin = json!({
        "localHttpHost": match address { SocketAddr::V4(_) => "127.0.0.1", SocketAddr::V6(_) => "[::1]" },
        "localHttpPort": address.port()
    });
    if let Some(executable) = &executable
        && let Some(tunnel) = secrets.get(TUNNEL)?
    {
        return resume(
            &config,
            &secrets,
            &key,
            id,
            &origin,
            executable.clone(),
            &tunnel,
        );
    }
    let token = oauth::existing(&config, &secrets)?
        .ok_or("Run t3 connect login to authorize this environment.")?;
    let options = json!({"notificationsEnabled":true,"liveActivitiesEnabled":true,"managedTunnelsEnabled":managed});
    let challenge = relay_post(
        &config.relay,
        "/v1/client/environment-link-challenges",
        &token.access_token,
        &options,
        10,
    )?;
    let challenge = field(&challenge, "challenge")?;
    let issued = challenge
        .split('.')
        .nth(1)
        .and_then(|payload| B64.decode(payload).ok())
        .and_then(|payload| serde_json::from_slice::<Value>(&payload).ok())
        .and_then(|payload| payload["iat"].as_i64())
        .filter(|iat| (1..=9_007_199_254_740_991).contains(iat))
        .unwrap_or_else(now);
    let mut proof = claims(&format!("t3-env:{id}"), &issuer, id, issued, issued + 300);
    proof["challenge"] = json!(challenge);
    proof["descriptor"] = descriptor.clone();
    proof["environmentId"] = json!(id);
    proof["environmentPublicKey"] = json!(key.public_key);
    proof["endpoint"] = json!({
        "httpBaseUrl": format!("http://{address}"), "wsBaseUrl": format!("ws://{address}"),
        "providerKind": if managed { "cloudflare_tunnel" } else { "manual" }
    });
    proof["origin"] = origin.clone();
    proof["scopes"] = if managed {
        json!(["agent_activity_notifications", "managed_tunnels"])
    } else {
        json!(["agent_activity_notifications"])
    };
    let mut request = options;
    request["proof"] = json!(key.sign("t3-env-link+jwt", &proof)?);
    let link = relay_post(
        &config.relay,
        "/v1/client/environment-links",
        &token.access_token,
        &request,
        120,
    )?;
    let cloud_user = field(&link, "cloudUserId")?;
    let relay_issuer = field(&link, "relayIssuer")?;
    let credential = field(&link, "environmentCredential")?;
    let mint_key = field(&link, "cloudMintPublicKey")?;
    if link["ok"] != true
        || link["environmentId"] != id
        || secure_origin(relay_issuer).is_none()
        || public_key(mint_key).is_none()
    {
        return Err("Invalid Connect provisioning response.".into());
    }
    let connector = match executable {
        Some(executable) => Some(Connector::new(
            executable,
            link["endpointRuntime"].clone(),
            origin.clone(),
            RecoveryLink {
                relay: config.relay.clone(),
                user: cloud_user.into(),
                credential: credential.into(),
                issuer: relay_issuer.into(),
            },
        )?),
        None if link.get("endpointRuntime").is_some_and(Value::is_null) => None,
        None => return Err("Invalid publish-only Connect provisioning response.".into()),
    };
    let _guard = lock(&secrets)?;
    if secrets.get(DESIRED)?.as_deref() != Some(&mode) || secrets.get(REVOKED)?.is_some() {
        return Ok(None);
    }
    if secrets
        .get(LINKED)?
        .is_some_and(|previous| previous != cloud_user)
    {
        return Err("This environment is linked to a different T3 Connect account.".into());
    }
    secrets.remove(TUNNEL)?;
    secrets.remove(ORIGIN)?;
    secrets.set(RELAY_URL, issuer.as_bytes())?;
    secrets.set(ISSUER, relay_issuer.as_bytes())?;
    secrets.set(RELAY_CREDENTIAL, credential.as_bytes())?;
    secrets.set(MINT_KEY, mint_key.as_bytes())?;
    secrets.set(LINKED, cloud_user.as_bytes())?;
    if let Some(connector) = &connector {
        connector.save(&secrets)?;
    }
    Ok(connector)
}

#[derive(Clone)]
struct RelayExecutable {
    path: PathBuf,
    outdated_managed: bool,
}

fn executable_path(client: &Value) -> Result<PathBuf> {
    client["executablePath"]
        .as_str()
        .map(PathBuf::from)
        .ok_or_else(|| {
            "Install a compatible cloudflared relay client before linking this environment.".into()
        })
}

fn available_executable(dir: &Path) -> Result<RelayExecutable> {
    let client = install::acquire(dir, false)?.expect("configured managed tunnel");
    Ok(RelayExecutable {
        path: executable_path(&client)?,
        outdated_managed: client["source"] == "managed" && client["version"] != PINNED,
    })
}

#[derive(Clone)]
pub(crate) struct Connector {
    executable: RelayExecutable,
    config: Value,
    origin: Value,
    link: RecoveryLink,
    /// Startup could not reach the relay to register this origin, so the supervisor keeps
    /// registering it in the background, as Node's `retryManagedTunnelRegistration`.
    registration_pending: bool,
}

struct ChildConnector {
    process: tokio::process::Child,
    output: tokio::io::Lines<BufReader<tokio::process::ChildStderr>>,
    started: tokio::time::Instant,
    facts: reachability::ConnectorFacts,
}

impl Connector {
    fn new(
        executable: RelayExecutable,
        config: Value,
        origin: Value,
        link: RecoveryLink,
    ) -> Result<Self> {
        if config["providerKind"] != "cloudflare_tunnel" {
            return Err("Unsupported Connect tunnel provider.".into());
        }
        field(&config, "connectorToken")?;
        Ok(Self {
            executable,
            config,
            origin,
            link,
            registration_pending: false,
        })
    }

    fn confirmed_origin(&self) -> Value {
        json!({"config":self.config,"origin":self.origin})
    }

    fn save(&self, secrets: &Secrets) -> Result<()> {
        secrets.set(ORIGIN, &serde_json::to_vec(&self.confirmed_origin())?)?;
        secrets.set(TUNNEL, &serde_json::to_vec(&self.config)?)?;
        Ok(())
    }

    fn unchanged(&self, secrets: &Secrets) -> Result<bool> {
        Ok(secrets
            .get(DESIRED)?
            .is_some_and(|mode| mode != "publish_only")
            && secrets.get(REVOKED)?.is_none()
            && secrets
                .get(TUNNEL)?
                .and_then(|config| serde_json::from_str::<Value>(&config).ok())
                .as_ref()
                == Some(&self.config)
            && secrets
                .get(ORIGIN)?
                .and_then(|origin| serde_json::from_str::<Value>(&origin).ok())
                .as_ref()
                == Some(&self.confirmed_origin())
            && RecoveryLink::load(secrets, &self.link.relay).ok().as_ref() == Some(&self.link))
    }

    fn spawn(&self, path: &Path, secrets: &Secrets) -> Result<Option<ChildConnector>> {
        let mut command = tokio::process::Command::new(path);
        command
            .args([
                "tunnel",
                "--no-autoupdate",
                "--loglevel",
                "info",
                "--output",
                "default",
                "--metrics",
                "127.0.0.1:0",
                "run",
            ])
            .env("TUNNEL_TOKEN", field(&self.config, "connectorToken")?)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if configured_value("TUNNEL_POST_QUANTUM", None).is_none() {
            command.env("TUNNEL_POST_QUANTUM", "true");
        }
        #[cfg(windows)]
        command.creation_flags(0x08000000);
        // A logout or a superseding link can arrive while a launch is pending.
        let _guard = lock(secrets)?;
        if !self.unchanged(secrets)? {
            return Ok(None);
        }
        let mut process = command.spawn()?;
        let output =
            BufReader::new(process.stderr.take().expect("piped cloudflared stderr")).lines();
        Ok(Some(ChildConnector {
            process,
            output,
            started: tokio::time::Instant::now(),
            facts: Default::default(),
        }))
    }

    async fn upgrade(
        &self,
        dir: &Path,
        secrets: &Secrets,
        next_attempt: &mut tokio::time::Instant,
    ) -> Option<(PathBuf, ChildConnector)> {
        loop {
            tokio::time::sleep_until(*next_attempt).await;
            *next_attempt = tokio::time::Instant::now() + Duration::from_secs(10 * 60);
            let folder = dir.to_owned();
            let attempt = async {
                let (result, installed) = tokio::sync::oneshot::channel();
                // The bounded installer must not hold the server runtime open at shutdown.
                std::thread::Builder::new()
                    .name("connect-cloudflared-install".into())
                    .spawn(move || {
                        let _ = result
                            .send(install::pinned(&folder).map_err(|error| error.to_string()));
                    })?;
                let client = installed.await??;
                let path = executable_path(&client)?;
                let Some(mut child) = self.spawn(&path, secrets)? else {
                    return Ok::<_, Box<dyn std::error::Error>>(None);
                };
                // Keep the old tunnel live while the candidate registers.
                tokio::time::timeout(Duration::from_secs(180), async {
                    while let Some(line) = child.output.next_line().await? {
                        child.facts.observe(&line);
                        if child.facts.registered {
                            return Ok(());
                        }
                    }
                    Err(io::Error::other("cloudflared exited before registering"))
                })
                .await??;
                Ok(Some((path, child)))
            };
            match attempt.await {
                Ok(candidate) => return candidate,
                Err(error) => eprintln!("T3 Connect cloudflared upgrade failed: {error}"),
            }
        }
    }

    pub(crate) async fn run(
        &mut self,
        dir: &Path,
        state: &reachability::ConnectorState,
        id: &str,
    ) -> Result<()> {
        const BASE_DELAY: Duration = Duration::from_secs(1);
        const MAX_DELAY: Duration = Duration::from_secs(60);
        const STABLE_UPTIME: Duration = Duration::from_secs(30);
        let secrets = Secrets(dir.join("secrets"));
        let mut recovery = RuntimeRecovery::default();
        let mut executable = self.executable.clone();
        let mut replacement = None;
        let mut next_upgrade = tokio::time::Instant::now();
        let mut restart_delay = Duration::ZERO;
        let mut readiness_threshold = reachability::INITIAL_READINESS_THRESHOLD;
        let mut check = tokio::time::interval(Duration::from_secs(1));
        check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        if std::mem::take(&mut self.registration_pending) {
            recovery.register(true);
        }
        // Node's watchManagedTunnelOrigin: only this server runs the connector, so an ingress
        // naming another origin is a dead registration.
        let local_origin = url_origin(&format!(
            "http://{}:{}",
            self.origin["localHttpHost"].as_str().unwrap_or_default(),
            self.origin["localHttpPort"]
        ));
        let mut origin_wait = ORIGIN_CHECK_INTERVAL;
        let mut next_origin_check = tokio::time::Instant::now() + origin_wait;
        'supervise: loop {
            recovery.advance(self, &secrets, id)?;
            let child = match replacement.take() {
                Some(candidate) => Ok(Some(candidate)),
                None => self.spawn(&executable.path, &secrets),
            };
            let stable = match child {
                Ok(Some(ChildConnector {
                    mut process,
                    mut output,
                    started,
                    facts,
                })) => {
                    let facts = state.started(facts);
                    let mut output_open = true;
                    let mut rejected_registrations = 0;
                    let health = facts.wait_until_unready(&mut readiness_threshold);
                    tokio::pin!(health);
                    let upgrade_config = self.clone();
                    let upgrade = upgrade_config.upgrade(dir, &secrets, &mut next_upgrade);
                    tokio::pin!(upgrade);
                    loop {
                        tokio::select! {
                            result = process.wait() => {
                                match result {
                                    Ok(status) => eprintln!("T3 Connect cloudflared exited with {status}."),
                                    Err(error) => eprintln!("Could not wait for T3 Connect cloudflared: {error}"),
                                }
                                recovery.requested = true;
                                break;
                            }
                            line = output.next_line(), if output_open => match line {
                                Ok(Some(line)) => {
                                    facts.observe(&line);
                                    if REGISTERED.is_match(&line) {
                                        rejected_registrations = 0;
                                    } else if REJECTED_REGISTRATION.is_match(&line) {
                                        rejected_registrations += 1;
                                        if rejected_registrations == 4 {
                                            recovery.requested = true;
                                            rejected_registrations = 0;
                                        }
                                    }
                                }
                                Ok(None) | Err(_) => output_open = false,
                            },
                            _ = check.tick() => {
                                if !self.unchanged(&secrets)? {
                                    process.kill().await?;
                                    return Ok(());
                                }
                                if recovery.advance(self, &secrets, id)? {
                                    process.kill().await?;
                                    restart_delay = Duration::ZERO;
                                    continue 'supervise;
                                }
                            },
                            () = tokio::time::sleep_until(next_origin_check) => {
                                // An unreadable ingress says nothing and keeps the running backoff.
                                if let Some(ingress) = facts.ingress_origin().await {
                                    let ingress = url_origin(&ingress);
                                    if ingress.is_some() && ingress == local_origin {
                                        origin_wait = ORIGIN_CHECK_INTERVAL;
                                    } else {
                                        eprintln!(
                                            "T3 Connect routes this server's tunnel to {}; registering this server again.",
                                            ingress.as_deref().unwrap_or("an unparseable origin")
                                        );
                                        recovery.register(false);
                                        origin_wait = (origin_wait * 2).min(RECOVERY_MAX_COOLDOWN);
                                    }
                                }
                                next_origin_check = tokio::time::Instant::now() + origin_wait;
                            }
                            () = &mut health => {
                                eprintln!("T3 Connect cloudflared has no live tunnel connection; restarting it.");
                                process.kill().await?;
                                recovery.requested = true;
                                break;
                            }
                            candidate = &mut upgrade, if executable.outdated_managed => {
                                process.kill().await?;
                                let Some((path, upgraded)) = candidate else { return Ok(()) };
                                if !self.unchanged(&secrets)? {
                                    return Ok(());
                                }
                                executable = RelayExecutable { path, outdated_managed: false };
                                replacement = Some(upgraded);
                                restart_delay = Duration::ZERO;
                                break;
                            }
                        }
                    }
                    started.elapsed() >= STABLE_UPTIME && facts.registered()
                }
                Ok(None) => return Ok(()),
                Err(error) => {
                    eprintln!("T3 Connect could not start cloudflared: {error}");
                    recovery.requested = true;
                    false
                }
            };
            // Like Node's applyConfig, a replaced tunnel credential restarts without backoff.
            if replacement.is_none() && recovery.advance(self, &secrets, id)? {
                restart_delay = Duration::ZERO;
            }
            if stable || restart_delay.is_zero() {
                restart_delay = BASE_DELAY;
            } else {
                eprintln!(
                    "T3 Connect cloudflared restart delayed by {} seconds.",
                    restart_delay.as_secs()
                );
                let delay = tokio::time::sleep(restart_delay);
                tokio::pin!(delay);
                loop {
                    tokio::select! {
                        () = &mut delay => break,
                        _ = check.tick() => {
                            if !self.unchanged(&secrets)? {
                                return Ok(());
                            }
                            if recovery.advance(self, &secrets, id)? {
                                restart_delay = Duration::ZERO;
                                break;
                            }
                        },
                    }
                }
                restart_delay = (restart_delay * 2).min(MAX_DELAY);
            }
        }
    }

    pub(crate) fn release(&self, dir: &Path) -> Result<()> {
        let Some(base) = dir.parent() else {
            return Ok(());
        };
        let runtime = base.join("runtime");
        let updating = crate::service_state::read_selection(base)?
            .is_some_and(|state| state.pending.is_some())
            && !runtime.join(".service-stopping").exists();
        let desktop_updating = fs::metadata(runtime.join("desktop-update-restart"))
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|time| time.elapsed().ok())
            .is_some_and(|elapsed| elapsed < Duration::from_secs(60));
        if updating || desktop_updating {
            return Ok(());
        }
        let Some(config) = Config::load() else {
            return Ok(());
        };
        let secrets = Secrets(dir.join("secrets"));
        let _guard = lock(&secrets)?;
        if !self.unchanged(&secrets)?
            || secrets.get(RELAY_URL)?.as_deref().and_then(secure_origin)
                != Some(config.relay.clone())
        {
            return Ok(());
        }
        let Some(token) = oauth::existing(&config, &secrets)? else {
            return Ok(());
        };
        let id = crate::environment_id::load(&dir.join("environment-id"))?;
        let mut endpoint = config.relay;
        endpoint
            .path_segments_mut()
            .expect("HTTPS origin")
            .pop_if_empty()
            .extend(["v1", "client", "environment-links", &id, "tunnel"]);
        let result = relay_http(Duration::from_secs(10))?
            .delete(endpoint.as_str())
            .set("Authorization", &format!("Bearer {}", token.access_token))
            .call()
            .map_err(|_| "Connect relay could not release the tunnel.")?;
        if (200..300).contains(&result.status()) && oauth::read_json(result)?["ok"] == true {
            secrets.remove(TUNNEL)?;
            secrets.remove(ORIGIN)?;
        }
        Ok(())
    }
}

#[derive(Clone, PartialEq, Eq)]
struct RecoveryLink {
    relay: Url,
    user: String,
    credential: String,
    issuer: String,
}

impl RecoveryLink {
    fn load(secrets: &Secrets, expected_relay: &Url) -> Result<Self> {
        let relay = secrets
            .get(RELAY_URL)?
            .as_deref()
            .and_then(secure_origin)
            .filter(|url| url == expected_relay)
            .ok_or("Stored Connect link belongs to a different relay.")?;
        let user = secrets
            .get(LINKED)?
            .ok_or("Missing linked Connect account.")?;
        let credential = secrets
            .get(RELAY_CREDENTIAL)?
            .ok_or("Missing Connect environment credential.")?;
        let issuer = secrets
            .get(ISSUER)?
            .unwrap_or_else(|| relay.origin().ascii_serialization());
        Ok(Self {
            relay,
            user,
            credential,
            issuer,
        })
    }

    fn request(
        &self,
        signer: &SigningKey,
        id: &str,
        origin: &Value,
        action: &str,
        tunnel_id: Option<&str>,
    ) -> Result<Value> {
        let now = now();
        let user = &self.user;
        let mut payload = json!({"cloudUserId":user,"origin":origin});
        let mut proof = claims(
            &format!("t3-env:{id}"),
            self.issuer.trim().trim_end_matches('/'),
            id,
            now,
            now + 60,
        );
        proof["action"] = json!(action);
        proof["environmentId"] = json!(id);
        proof["cloudUserId"] = json!(user);
        proof["origin"] = origin.clone();
        if let Some(tunnel_id) = tunnel_id {
            payload["tunnelId"] = json!(tunnel_id);
            proof["tunnelId"] = json!(tunnel_id);
        }
        payload["proof"] = json!(signer.sign("t3-env-managed-tunnel-recovery+jwt", &proof)?);
        let id = url::form_urlencoded::byte_serialize(id.as_bytes()).collect::<String>();
        let (suffix, timeout) = if action == "register" {
            ("/recovery", 10)
        } else {
            ("", 120)
        };
        relay_post(
            &self.relay,
            &format!("/v1/environments/{id}/tunnel{suffix}"),
            &self.credential,
            &payload,
            timeout,
        )
    }
}

static REGISTERED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"(?i)\bRegistered tunnel connection\b").unwrap()
});
static REJECTED_REGISTRATION: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(
        r#"(?i)\bRegister tunnel error from server side\b.*error="(?:Unauthorized:[^"]*|Failed to get tunnel|Tunnel not found|Record for tunnel not found|Invalid tunnel secret)""#,
    ).unwrap()
});

/// Why a recovery request failed, as Node's managed tunnel recovery classifies it.
enum RecoveryFailure {
    /// A 401 the relay did not attribute to an expired proof: the link was revoked.
    Revoked,
    /// The relay was unavailable or unreachable, or answered unusably; retry after the wait.
    Retry(Option<Duration>),
    /// The relay rejected the request; wait for the next runtime failure.
    Rejected,
}

impl RecoveryFailure {
    fn of(error: &(dyn std::error::Error + 'static)) -> Self {
        match error.downcast_ref::<RelayStatus>() {
            Some(status) if status.revoked() => Self::Revoked,
            Some(status) if status.unavailable() => Self::Retry(status.retry_after),
            Some(_) => Self::Rejected,
            // Node retries every failure that is not a relay rejection or a permanent link error.
            None => Self::Retry(None),
        }
    }
}

type RecoveryReply = std::result::Result<Connector, (RecoveryFailure, String)>;

/// Node's `MANAGED_TUNNEL_RECOVERY_COOLDOWN`: retries and new requests stay at least this far apart.
const RECOVERY_COOLDOWN: Duration = Duration::from_secs(2 * 60);

/// Node's `managedTunnelRecoveryRetrySchedule`: jittered exponential backoff from one second,
/// capped at five minutes, never sooner than `Retry-After` or the recovery cooldown.
fn recovery_retry_delay(attempt: u32, retry_after: Option<Duration>, random: f64) -> Duration {
    relay_retry_delay(attempt, retry_after, random).max(RECOVERY_COOLDOWN)
}

/// Node's `relayRetrySchedule`: jittered exponential backoff from one second, capped at five
/// minutes, never sooner than the relay's `Retry-After`.
fn relay_retry_delay(attempt: u32, retry_after: Option<Duration>, random: f64) -> Duration {
    const MAX: Duration = Duration::from_secs(5 * 60);
    let backoff = Duration::from_secs(1u64 << attempt.min(20));
    let jittered = backoff.mul_f64(0.8 * (1.0 - random) + 1.2 * random);
    jittered.min(MAX).max(retry_after.unwrap_or_default())
}

/// Node's `MANAGED_TUNNEL_ORIGIN_CHECK_INTERVAL`.
const ORIGIN_CHECK_INTERVAL: Duration = Duration::from_secs(60);
/// Node's `MANAGED_TUNNEL_RECOVERY_MAX_COOLDOWN`, which also caps the origin watch's backoff.
const RECOVERY_MAX_COOLDOWN: Duration = Duration::from_secs(30 * 60);

fn url_origin(url: &str) -> Option<String> {
    Url::parse(url)
        .ok()
        .map(|url| url.origin().ascii_serialization())
        .filter(|origin| origin != "null")
}

type RegistrationReply = std::result::Result<Value, (RecoveryFailure, String)>;

/// Re-registers this server's origin for the stored tunnel off the runtime, like Node's
/// `registerManagedTunnelRecovery`. Startup retries it on the relay schedule while the relay
/// stays unavailable; the origin watch makes a single attempt.
#[derive(Default)]
struct Registration {
    at: Option<tokio::time::Instant>,
    retries: bool,
    attempts: u32,
    reply: Option<tokio::sync::oneshot::Receiver<RegistrationReply>>,
}

fn jitter() -> f64 {
    use std::hash::{BuildHasher, Hasher};
    let bits = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    (bits >> 11) as f64 / (1u64 << 53) as f64
}

#[derive(Default)]
struct RuntimeRecovery {
    requested: bool,
    reply: Option<tokio::sync::oneshot::Receiver<RecoveryReply>>,
    /// When the in-progress recovery calls the relay again.
    retry: Option<tokio::time::Instant>,
    /// Relay calls that failed so far in the in-progress recovery.
    attempts: u32,
    last_finished: Option<tokio::time::Instant>,
    cooldown: Duration,
    registration: Registration,
}

impl RuntimeRecovery {
    /// Schedules a registration now; `retries` keeps retrying it while the relay is unavailable.
    fn register(&mut self, retries: bool) {
        if self.registration.reply.is_none() {
            self.registration.at = Some(tokio::time::Instant::now());
            self.registration.retries = retries;
            self.registration.attempts = 0;
        }
    }

    fn advance_registration(
        &mut self,
        connector: &Connector,
        secrets: &Secrets,
        id: &str,
    ) -> Result<()> {
        use tokio::sync::oneshot::error::TryRecvError;
        let registration = &mut self.registration;
        if let Some(reply) = &mut registration.reply {
            let outcome = match reply.try_recv() {
                Ok(outcome) => outcome,
                Err(TryRecvError::Empty) => return Ok(()),
                Err(TryRecvError::Closed) => Err((
                    RecoveryFailure::Rejected,
                    "Connect registration worker stopped.".into(),
                )),
            };
            registration.reply = None;
            let _guard = lock(secrets)?;
            if !connector.unchanged(secrets)? {
                registration.at = None;
                return Ok(());
            }
            match outcome {
                Ok(response) => match response["status"].as_str() {
                    Some("ready") => {}
                    Some("recovery_required") => self.requested = true,
                    _ => eprintln!("T3 Connect registration failed: invalid relay response."),
                },
                Err((RecoveryFailure::Retry(retry_after), error)) if registration.retries => {
                    let wait = relay_retry_delay(registration.attempts, retry_after, jitter());
                    registration.attempts += 1;
                    eprintln!(
                        "T3 Connect registration failed: {error} Retrying in {} seconds.",
                        wait.as_secs()
                    );
                    registration.at = Some(tokio::time::Instant::now() + wait);
                }
                Err((RecoveryFailure::Revoked, _)) => secrets.set(REVOKED, b"true")?,
                Err((_, error)) => eprintln!("T3 Connect registration failed: {error}"),
            }
            return Ok(());
        }
        let Some(at) = registration.at else {
            return Ok(());
        };
        if tokio::time::Instant::now() < at {
            return Ok(());
        }
        registration.at = None;
        let _guard = lock(secrets)?;
        if !connector.unchanged(secrets)? {
            return Ok(());
        }
        let Ok(tunnel_id) = field(&connector.config, "tunnelId").map(str::to_owned) else {
            // Without a tunnel id the relay cannot register this origin; Node asks for recovery.
            self.requested = true;
            return Ok(());
        };
        let signer = SigningKey::load(secrets, false)?;
        let (link, origin, id) = (
            connector.link.clone(),
            connector.origin.clone(),
            id.to_owned(),
        );
        let (complete, reply) = tokio::sync::oneshot::channel();
        // Bounded by the request timeout and applied only by the supervisor, like recovery.
        std::thread::Builder::new()
            .name("connect-tunnel-registration".into())
            .spawn(move || {
                let result = link
                    .request(&signer, &id, &origin, "register", Some(&tunnel_id))
                    .map_err(|error| (RecoveryFailure::of(error.as_ref()), error.to_string()));
                let _ = complete.send(result);
            })?;
        registration.reply = Some(reply);
        Ok(())
    }

    fn advance(&mut self, connector: &mut Connector, secrets: &Secrets, id: &str) -> Result<bool> {
        use tokio::sync::oneshot::error::TryRecvError;
        const MAX: Duration = RECOVERY_MAX_COOLDOWN;
        const SETTLED: Duration = Duration::from_secs(10 * 60);
        self.advance_registration(connector, secrets, id)?;

        if let Some(reply) = &mut self.reply {
            let outcome = match reply.try_recv() {
                Ok(outcome) => outcome,
                Err(TryRecvError::Empty) => return Ok(false),
                Err(TryRecvError::Closed) => Err((
                    RecoveryFailure::Rejected,
                    "Connect recovery worker stopped.".into(),
                )),
            };
            self.reply = None;
            let _guard = lock(secrets)?;
            if !connector.unchanged(secrets)? {
                self.last_finished = Some(tokio::time::Instant::now());
                return Ok(false);
            }
            match outcome {
                Err((RecoveryFailure::Retry(retry_after), error)) => {
                    // Like Node, retries stay inside this recovery and do not grow the cooldown.
                    let wait = recovery_retry_delay(self.attempts, retry_after, jitter());
                    self.attempts += 1;
                    eprintln!(
                        "T3 Connect tunnel recovery failed: {error} Retrying in {} seconds.",
                        wait.as_secs()
                    );
                    self.retry = Some(tokio::time::Instant::now() + wait);
                    return Ok(false);
                }
                Ok(replacement) if connector.config != replacement.config => {
                    self.last_finished = Some(tokio::time::Instant::now());
                    replacement.save(secrets)?;
                    connector.config = replacement.config;
                    self.requested = false;
                    return Ok(true);
                }
                Ok(_) => {}
                Err((RecoveryFailure::Revoked, _)) => secrets.set(REVOKED, b"true")?,
                Err((RecoveryFailure::Rejected, error)) => {
                    eprintln!("T3 Connect tunnel recovery failed: {error}");
                }
            }
            self.last_finished = Some(tokio::time::Instant::now());
            return Ok(false);
        }

        if let Some(at) = self.retry {
            if tokio::time::Instant::now() < at {
                return Ok(false);
            }
            self.retry = None;
            // Measured from the end, like Node: a recovery that retried must not look settled.
            if !self.request(connector, secrets, id)? {
                self.last_finished = Some(tokio::time::Instant::now());
            }
            return Ok(false);
        }

        if !self.requested {
            return Ok(false);
        }
        let cooldown = match self.last_finished.map(|finished| finished.elapsed()) {
            Some(elapsed) if elapsed < self.cooldown + SETTLED => {
                let next = (self.cooldown * 2).min(MAX);
                if elapsed < next {
                    return Ok(false);
                }
                next
            }
            _ => RECOVERY_COOLDOWN,
        };
        if self.request(connector, secrets, id)? {
            self.attempts = 0;
            self.cooldown = cooldown;
            self.requested = false;
        }
        Ok(false)
    }

    /// Calls the relay off the runtime; false when the stored link no longer matches this connector.
    fn request(&mut self, connector: &Connector, secrets: &Secrets, id: &str) -> Result<bool> {
        let _guard = lock(secrets)?;
        if !connector.unchanged(secrets)? {
            return Ok(false);
        }
        let signer = SigningKey::load(secrets, false)?;
        let connector = connector.clone();
        let id = id.to_owned();
        let (complete, reply) = tokio::sync::oneshot::channel();
        // Bound the blocking HTTP request without tying it to the server's shutdown.
        // Only the supervisor can apply a reply, and it rechecks link ownership.
        std::thread::Builder::new()
            .name("connect-tunnel-recovery".into())
            .spawn(move || {
                let result = connector
                    .link
                    .request(&signer, &id, &connector.origin, "recover", None)
                    .and_then(|response| {
                        Connector::new(
                            connector.executable,
                            response["endpointRuntime"].clone(),
                            connector.origin,
                            connector.link,
                        )
                    })
                    .map_err(|error| (RecoveryFailure::of(error.as_ref()), error.to_string()));
                let _ = complete.send(result);
            })?;
        self.reply = Some(reply);
        Ok(true)
    }
}

fn resume(
    config: &Config,
    secrets: &Secrets,
    signer: &SigningKey,
    id: &str,
    origin: &Value,
    executable: RelayExecutable,
    stored: &str,
) -> Result<Option<Connector>> {
    let link = RecoveryLink::load(secrets, &config.relay)?;
    let connector = Connector::new(
        executable.clone(),
        serde_json::from_str(stored)?,
        origin.clone(),
        link.clone(),
    )?;
    // Like Node's startManagedTunnelIfOriginConfirmed, a tunnel whose origin the relay already
    // confirmed starts without waiting for the relay.
    let confirmed = {
        let _guard = lock(secrets)?;
        connector.unchanged(secrets)?
    };
    let mut attempts = 0;
    loop {
        let outcome = (|| {
            if let Ok(tunnel_id) = field(&connector.config, "tunnelId") {
                match link.request(signer, id, origin, "register", Some(tunnel_id))?["status"]
                    .as_str()
                {
                    Some("ready") => return Ok(connector.clone()),
                    Some("recovery_required") => {}
                    _ => return Err("Invalid Connect tunnel registration response.".into()),
                }
            }
            let response = link.request(signer, id, origin, "recover", None)?;
            Connector::new(
                executable.clone(),
                response["endpointRuntime"].clone(),
                origin.clone(),
                link.clone(),
            )
        })();
        let guard = lock(secrets)?;
        if secrets
            .get(DESIRED)?
            .is_none_or(|mode| mode == "publish_only")
            || secrets.get(TUNNEL)?.as_deref() != Some(stored)
            || secrets.get(REVOKED)?.is_some()
            || RecoveryLink::load(secrets, &config.relay).ok().as_ref() != Some(&link)
        {
            return Ok(None);
        }
        let error = match outcome {
            Ok(connector) => {
                connector.save(secrets)?;
                return Ok(Some(connector));
            }
            Err(error) => error,
        };
        match RecoveryFailure::of(error.as_ref()) {
            RecoveryFailure::Revoked => {
                secrets.set(REVOKED, b"true")?;
                return Ok(None);
            }
            RecoveryFailure::Rejected => return Err(error),
            RecoveryFailure::Retry(_) if confirmed => {
                eprintln!(
                    "T3 Connect registration failed: {error} Starting the confirmed tunnel and registering in the background."
                );
                return Ok(Some(Connector {
                    registration_pending: true,
                    ..connector
                }));
            }
            // Node's retryManagedTunnelRegistration keeps retrying while the relay is unavailable.
            RecoveryFailure::Retry(retry_after) => {
                drop(guard);
                let wait = relay_retry_delay(attempts, retry_after, jitter());
                attempts += 1;
                eprintln!(
                    "T3 Connect registration failed: {error} Retrying in {} seconds.",
                    wait.as_secs()
                );
                std::thread::sleep(wait);
            }
        }
    }
}

fn verify_proof(
    token: &str,
    typ: &str,
    scope: &str,
    key: &[u8],
    issuer: &str,
    user: &str,
    id: &str,
) -> Option<Value> {
    let (signed, sig) = token.rsplit_once('.')?;
    let (header, payload) = signed.split_once('.')?;
    let header: Value = serde_json::from_slice(&B64.decode(header).ok()?).ok()?;
    if header["alg"] != "EdDSA"
        || header["typ"] != typ
        || header.get("crit").is_some()
        || header.get("b64").is_some()
    {
        return None;
    }
    signature::UnparsedPublicKey::new(&signature::ED25519, key)
        .verify(signed.as_bytes(), &B64.decode(sig).ok()?)
        .ok()?;
    let value: Value = serde_json::from_slice(&B64.decode(payload).ok()?).ok()?;
    let current = now();
    let iat = value["iat"].as_i64()?;
    let exp = value["exp"].as_i64()?;
    let audience = format!("t3-env:{id}");
    if field(&value, "jti").is_err()
        || field(&value, "nonce").is_err()
        || value["iss"] != issuer
        || value["aud"] != audience
        || value["sub"] != user
        || value["environmentId"] != id
        || value["scope"] != json!([scope])
        || !(current - 360..=current + 60).contains(&iat)
        || exp <= current - 60
        || !(1..=300).contains(&exp.saturating_sub(iat))
        || value
            .get("nbf")
            .is_some_and(|value| value.as_i64().is_none_or(|nbf| nbf > current + 60))
    {
        return None;
    }
    Some(value)
}

const REPLAY_PREFIXES: [&str; 4] = [
    "cloud-health-jti-",
    "cloud-health-nonce-",
    "cloud-mint-jti-",
    "cloud-mint-nonce-",
];

fn replay(secrets: &Secrets, purpose: &str, proof: &Value) -> Result<bool> {
    use std::io::Write;
    let timestamp = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let mut fresh = true;
    for kind in ["jti", "nonce"] {
        let digest = Sha256::digest(field(proof, kind)?.as_bytes());
        let name = format!("cloud-{purpose}-{kind}-{digest:x}");
        let mut options = fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(secrets.path(&name)) {
            Ok(mut file) => file.write_all(timestamp.as_bytes())?,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => fresh = false,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(fresh)
}

pub(crate) fn prune_replay_markers(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir.join("secrets")) else {
        return;
    };
    for file in entries.flatten() {
        let name = file.file_name();
        let Some(name) = name.to_str().and_then(|name| name.strip_suffix(".bin")) else {
            continue;
        };
        let relay_marker = REPLAY_PREFIXES.iter().any(|prefix| {
            name.strip_prefix(prefix).is_some_and(|hash| {
                hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
        });
        let dpop_marker = name.strip_prefix("dpop-proof-").is_some_and(|hash| {
            hash.len() == 43
                && hash
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        });
        if (relay_marker || dpop_marker)
            && file
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age > Duration::from_secs(86_400))
        {
            let _ = fs::remove_file(file.path());
        }
    }
}

pub(crate) enum Reply {
    Ok(Value),
    Rejected,
    Replayed,
    Unlinked,
}

pub(crate) fn signed_request(
    dir: &Path,
    descriptor: &Value,
    token: &str,
    mint: bool,
    require_approval: bool,
) -> Result<Reply> {
    require_allowed()?;
    let secrets = Secrets(dir.join("secrets"));
    if !secrets.0.is_dir() {
        return Ok(Reply::Unlinked);
    }
    let _guard = lock(&secrets)?;
    let (Some(user), Some(issuer), Some(key)) = (
        secrets.get(LINKED)?,
        secrets.get(ISSUER)?.or(secrets.get(RELAY_URL)?),
        secrets.get(MINT_KEY)?,
    ) else {
        return Ok(Reply::Unlinked);
    };
    // Like Node, the revoked mark does not refuse relay-signed requests: a clock-skew 401 can
    // mark a live link revoked, and the relay's own signature already gates these requests.
    let key = public_key(&key).ok_or("Invalid Connect relay signing key.")?;
    let issuer = issuer.trim().trim_end_matches('/');
    let id = field(descriptor, "environmentId")?;
    let (purpose, request_typ, scope) = if mint {
        ("mint", "t3-cloud-mint+jwt", "environment:connect")
    } else {
        ("health", "t3-cloud-health+jwt", "environment:status")
    };
    let Some(proof) = verify_proof(token, request_typ, scope, &key, issuer, &user, id) else {
        return Ok(Reply::Rejected);
    };
    let thumbprint = if mint {
        let Ok(key) = field(&proof, "clientProofKeyThumbprint") else {
            return Ok(Reply::Rejected);
        };
        if proof["cnf"]["jkt"] != key {
            return Ok(Reply::Rejected);
        }
        Some(key)
    } else {
        None
    };
    let signer = SigningKey::load(&secrets, false)?;
    if !replay(&secrets, purpose, &proof)? {
        return Ok(Reply::Replayed);
    }
    let issued = now();
    let mut response = claims(&format!("t3-env:{id}"), issuer, id, issued, issued + 300);
    response["environmentId"] = json!(id);
    response["requestNonce"] = json!(field(&proof, "nonce")?);
    let result = if let Some(thumbprint) = thumbprint {
        use rusqlite::{Connection, OpenFlags, TransactionBehavior};
        let mut db = Connection::open_with_flags(
            dir.join("statev2.sqlite"),
            OpenFlags::SQLITE_OPEN_READ_WRITE,
        )?;
        db.busy_timeout(Duration::from_secs(5))?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (credential, expires_at) =
            crate::serve::auth::issue_connect_code(&tx, thumbprint, require_approval)?;
        response["exp"] = json!(chrono::DateTime::parse_from_rfc3339(&expires_at)?.timestamp());
        response["clientProofKeyThumbprint"] = json!(thumbprint);
        response["credential"] = json!(credential);
        let proof = signer.sign("t3-env-mint+jwt", &response)?;
        tx.commit()?;
        json!({"credential":credential,"expiresAt":expires_at,"proof":proof})
    } else {
        let checked_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        response["descriptor"] = descriptor.clone();
        response["status"] = json!("online");
        response["checkedAt"] = json!(checked_at);
        json!({"environmentId":id,"status":"online","descriptor":descriptor,"checkedAt":checked_at,"proof":signer.sign("t3-env-health+jwt",&response)?})
    };
    Ok(Reply::Ok(result))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(status: u16, expired_proof: bool) -> RelayStatus {
        RelayStatus {
            status,
            retry_after: (status != 401).then_some(Duration::from_secs(7)),
            expired_proof,
        }
    }

    #[test]
    fn classifies_recovery_failures_like_node() {
        let class = |error: Box<dyn std::error::Error>| match RecoveryFailure::of(error.as_ref()) {
            RecoveryFailure::Revoked => "revoked".to_owned(),
            RecoveryFailure::Retry(after) => format!("retry {after:?}"),
            RecoveryFailure::Rejected => "rejected".to_owned(),
        };
        assert_eq!(class(status(401, false).into()), "revoked");
        assert_eq!(class(status(401, true).into()), "retry None");
        for unavailable in [302, 408, 429, 500, 503] {
            assert_eq!(class(status(unavailable, false).into()), "retry Some(7s)");
        }
        for rejected in [400, 403, 404, 409] {
            assert_eq!(class(status(rejected, false).into()), "rejected");
        }
        assert_eq!(class(RelayUnreachable.into()), "retry None");
        assert_eq!(
            class("Missing Connect field endpointRuntime.".into()),
            "retry None"
        );
    }

    #[test]
    fn retries_recovery_on_nodes_schedule() {
        let minutes = |minutes: u64| Duration::from_secs(minutes * 60);
        // The two-minute cooldown is the floor until the backoff passes it.
        assert_eq!(recovery_retry_delay(0, None, 1.0), minutes(2));
        assert_eq!(recovery_retry_delay(6, None, 1.0), minutes(2));
        assert_eq!(recovery_retry_delay(7, None, 0.5), Duration::from_secs(128));
        assert_eq!(
            recovery_retry_delay(8, None, 0.0),
            Duration::from_secs(256).mul_f64(0.8)
        );
        assert_eq!(recovery_retry_delay(8, None, 1.0), minutes(5));
        assert_eq!(recovery_retry_delay(30, None, 0.0), minutes(5));
        assert_eq!(recovery_retry_delay(0, Some(minutes(9)), 0.5), minutes(9));
        assert!((0.0..1.0).contains(&jitter()));
    }

    #[test]
    fn retries_registration_on_the_relay_schedule_without_the_recovery_floor() {
        assert_eq!(relay_retry_delay(0, None, 0.5), Duration::from_secs(1));
        assert_eq!(
            relay_retry_delay(3, None, 0.0),
            Duration::from_secs(8).mul_f64(0.8)
        );
        assert_eq!(relay_retry_delay(12, None, 0.5), Duration::from_secs(300));
        assert_eq!(
            relay_retry_delay(0, Some(Duration::from_secs(30)), 0.5),
            Duration::from_secs(30)
        );
    }

    #[test]
    fn compares_ingress_and_local_origins_like_node() {
        let local = url_origin("http://127.0.0.1:3773");
        assert_eq!(local.as_deref(), Some("http://127.0.0.1:3773"));
        assert_eq!(url_origin("http://127.0.0.1:3773/"), local);
        assert_ne!(url_origin("http://127.0.0.1:4000"), local);
        assert_eq!(url_origin("not a url"), None);
        assert_eq!(url_origin("unix:/tmp/socket"), None);
    }

    #[test]
    fn parses_retry_after() {
        assert_eq!(retry_after(" 30 "), Some(Duration::from_secs(30)));
        assert_eq!(retry_after("0"), None);
        assert_eq!(
            retry_after("99999999999999999999999"),
            Some(Duration::from_secs(15 * 60))
        );
        assert_eq!(retry_after("Sun, 06 Nov 1994 08:49:37 GMT"), None);
        let soon = (chrono::Utc::now() + chrono::Duration::seconds(90)).to_rfc2822();
        let wait = retry_after(&soon).unwrap();
        assert!(wait > Duration::from_secs(80) && wait <= Duration::from_secs(90));
        assert_eq!(retry_after("soon"), None);
    }
}
