use super::{Config, Result, Secrets, TOKEN, secure_origin};
use base64::{Engine, engine::general_purpose};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::{File, OpenOptions},
    io::{self, IsTerminal, Read, Write},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use url::Url;

const REDIRECT: &str = "http://127.0.0.1:34338/callback";
const SCOPES: &str = "openid profile email offline_access";

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Token {
    pub(super) access_token: String,
    refresh_token: String,
    expires_at_epoch_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) identity: Option<String>,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    id_token: Option<String>,
    expires_in: f64,
    #[serde(rename = "token_type")]
    _token_type: String,
}

impl TokenResponse {
    fn into_token(self, old: Option<&Token>) -> Token {
        Token {
            access_token: self.access_token,
            refresh_token: self
                .refresh_token
                .or_else(|| old.map(|token| token.refresh_token.clone()))
                .unwrap_or_default(),
            expires_at_epoch_ms: now() + self.expires_in * 1000.0,
            identity: self
                .id_token
                .as_deref()
                .and_then(identity)
                .or_else(|| old.and_then(|token| token.identity.clone())),
        }
    }
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
        * 1000.0
}

fn identity(jwt: &str) -> Option<String> {
    let payload = general_purpose::URL_SAFE_NO_PAD
        .decode(jwt.split('.').nth(1)?)
        .ok()?;
    let claims: Value = serde_json::from_slice(&payload).ok()?;
    ["email", "preferred_username", "sub"]
        .into_iter()
        .find_map(|field| {
            claims[field]
                .as_str()
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        })
}

pub(super) fn http() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(Duration::from_secs(10))
        .build()
}

pub(super) fn read_json(response: ureq::Response) -> Result<Value> {
    decode_json(response)
}

fn decode_json<T: serde::de::DeserializeOwned>(response: ureq::Response) -> Result<T> {
    let mut body = Vec::new();
    response
        .into_reader()
        .take(256 * 1024 + 1)
        .read_to_end(&mut body)?;
    if body.len() > 256 * 1024 {
        return Err("Connect response exceeded the size limit.".into());
    }
    serde_json::from_slice(&body).map_err(|_| "Invalid Connect response.".into())
}

impl Config {
    fn clerk(&self) -> Result<Url> {
        let encoded = self
            .publishable_key
            .splitn(3, '_')
            .nth(2)
            .ok_or("Invalid Clerk publishable key.")?;
        let decoded = general_purpose::STANDARD
            .decode(encoded)
            .or_else(|_| general_purpose::STANDARD_NO_PAD.decode(encoded))?;
        let authority = std::str::from_utf8(&decoded)?;
        let authority = authority.strip_suffix('$').unwrap_or(authority);
        if authority.contains('/') {
            return Err("Invalid Clerk frontend API origin.".into());
        }
        secure_origin(&format!("https://{authority}"))
            .ok_or_else(|| "Invalid Clerk frontend API origin.".into())
    }
}

fn lock(secrets: &Secrets) -> Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(secrets.0.join("cloud-cli-oauth-token.lock"))?;
    file.lock()?;
    Ok(file)
}

pub(super) fn read(secrets: &Secrets) -> Result<Option<Token>> {
    secrets
        .get(TOKEN)?
        .map(|json| {
            serde_json::from_str(&json).map_err(|_| "Invalid stored T3 Connect credential.".into())
        })
        .transpose()
}

fn persist(secrets: &Secrets, token: Token) -> Result<Token> {
    secrets.set(TOKEN, &serde_json::to_vec(&token)?)?;
    Ok(token)
}

pub(super) fn clear(secrets: &Secrets) -> Result<()> {
    let _lock = lock(secrets)?;
    secrets.remove(TOKEN)?;
    Ok(())
}

fn exchange(
    agent: &ureq::Agent,
    clerk: &Url,
    params: &[(&str, &str)],
    old: Option<&Token>,
) -> Result<Token> {
    let response = agent
        .post(clerk.join("oauth/token")?.as_str())
        .send_form(params)
        .map_err(|_| "T3 Connect token exchange failed.")?;
    Ok(decode_json::<TokenResponse>(response)?.into_token(old))
}

fn refresh(config: &Config, secrets: &Secrets, token: Token) -> Result<Token> {
    if token.expires_at_epoch_ms - 300_000.0 > now() {
        return Ok(token);
    }
    let refreshed = exchange(
        &http(),
        &config.clerk()?,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", &token.refresh_token),
            ("client_id", &config.client_id),
        ],
        Some(&token),
    )?;
    persist(secrets, refreshed)
}

pub(super) fn existing(config: &Config, secrets: &Secrets) -> Result<Option<Token>> {
    let _lock = lock(secrets)?;
    read(secrets)?
        .map(|token| refresh(config, secrets, token))
        .transpose()
}

#[derive(Deserialize)]
struct DeviceAuthorization {
    device_code: String,
    user_code: String,
    verification_uri: String,
    verification_uri_complete: Option<String>,
    expires_in: f64,
    interval: Option<f64>,
}

fn device_login(config: &Config, clerk: &Url, agent: &ureq::Agent) -> Result<Token> {
    let response = agent
        .post(clerk.join("oauth/device_authorization")?.as_str())
        .send_form(&[("client_id", &config.client_id), ("scope", SCOPES)])
        .map_err(|_| "Could not start T3 Connect device authorization.")?;
    let authorization: DeviceAuthorization = decode_json(response)?;
    let ttl = Duration::try_from_secs_f64(authorization.expires_in)?.min(Duration::from_secs(3600));
    let mut interval = Duration::try_from_secs_f64(authorization.interval.unwrap_or(5.0))?
        .max(Duration::from_millis(100))
        .min(ttl);
    println!(
        "Sign in to T3 Connect. Open on any device:\n  {}\nCode: {}\nWaiting for approval. Expires in {} min. Ctrl+C cancels.",
        authorization
            .verification_uri_complete
            .as_deref()
            .unwrap_or(&authorization.verification_uri),
        authorization.user_code,
        (ttl.as_secs_f64() / 60.0).round().max(1.0)
    );
    let deadline = Instant::now() + ttl;
    let endpoint = clerk.join("oauth/token")?;
    let params = [
        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
        ("device_code", authorization.device_code.as_str()),
        ("client_id", config.client_id.as_str()),
    ];
    loop {
        std::thread::sleep(interval.min(deadline.saturating_duration_since(Instant::now())));
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("T3 Connect authorization timed out.".into());
        }
        match agent
            .post(endpoint.as_str())
            .timeout(left.min(Duration::from_secs(10)))
            .send_form(&params)
        {
            Ok(response) => return Ok(decode_json::<TokenResponse>(response)?.into_token(None)),
            Err(ureq::Error::Status(status, response)) if status < 500 => {
                let body = read_json(response)?;
                match body["error"].as_str() {
                    Some("authorization_pending") => (),
                    Some("slow_down") => interval = interval.saturating_add(Duration::from_secs(5)),
                    Some("expired_token") => {
                        return Err("T3 Connect authorization timed out.".into());
                    }
                    Some("access_denied") => {
                        return Err("T3 Connect authorization was denied.".into());
                    }
                    _ => return Err("T3 Connect device authorization failed.".into()),
                }
            }
            Err(_) => interval = interval.saturating_add(Duration::from_secs(5)),
        }
    }
}

fn random_urlsafe<const N: usize>() -> Result<String> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|_| "Could not generate OAuth randomness.")?;
    Ok(general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

fn hosted_connect() -> Result<Url> {
    let value = super::configured_value("T3CODE_HOSTED_APP_URL", None)
        .unwrap_or_else(|| "https://app.t3.codes".into());
    let url = Url::parse(&value)?;
    let loopback = url.scheme() == "http"
        && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    if (secure_origin(&value).is_none() && !loopback)
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(
            "Hosted app URL must be an absolute HTTPS origin (or HTTP loopback origin).".into(),
        );
    }
    Ok(url.join("connect")?)
}

fn loopback_code(verifier: &str) -> Result<Option<String>> {
    use axum::{Router, extract::RawQuery, http::StatusCode, response::Html, routing::get};
    use std::sync::{Arc, Mutex};
    let state = random_urlsafe::<16>()?;
    let challenge = general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let mut url = hosted_connect()?;
    let fragment = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("state", &state)
        .append_pair("challenge", &challenge)
        .append_pair("port", "34338")
        .finish();
    url.set_fragment(Some(&fragment));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 34338)).await?;
        let (code_tx, mut code_rx) = tokio::sync::mpsc::channel(1);
        let code_tx = Arc::new(Mutex::new(Some(code_tx)));
        let router = Router::new().route("/callback", get(move |RawQuery(query): RawQuery| {
            let state = state.clone();
            let code_tx = code_tx.clone();
            async move {
                let mut params = url::form_urlencoded::parse(query.as_deref().unwrap_or_default().as_bytes());
                let code = params.clone().find(|(key, _)| key == "code").map(|(_, code)| code.into_owned()).filter(|code| !code.is_empty());
                let matches = params.find(|(key, _)| key == "state").is_some_and(|(_, candidate)| candidate == state);
                let Some(code) = code.filter(|_| matches) else {
                    return (StatusCode::BAD_REQUEST, Html("Invalid T3 Connect authorization callback."));
                };
                if let Some(tx) = code_tx.lock().unwrap().take() {
                    let _ = tx.try_send(code);
                }
                (StatusCode::OK, Html("<!doctype html><title>T3 Connect</title><p>Authorization received. Return to your terminal.</p>"))
            }
        }));
        println!("Sign in to T3 Connect:\n  {url}\nPress Enter to open the browser, or type h and press Enter to sign in on another device.");
        let (input_tx, mut input_rx) = tokio::sync::mpsc::channel(1);
        std::thread::spawn(move || {
            let mut input = String::new();
            if io::stdin().read_line(&mut input).is_ok_and(|count| count > 0) {
                let _ = input_tx.blocking_send(input);
            }
        });
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            axum::serve(listener, router).with_graceful_shutdown(async { let _ = shutdown_rx.await; }).await
        });
        io::stdout().flush()?;
        let deadline = tokio::time::sleep(Duration::from_secs(600));
        tokio::pin!(deadline);
        let result = tokio::select! {
            code = code_rx.recv() => Ok(code),
            input = input_rx.recv() => {
                if input.as_deref().is_some_and(|line| line.trim().eq_ignore_ascii_case("h")) {
                    Ok(None)
                } else {
                    if input.is_some() { crate::serve::open_browser(url.as_str()); }
                    tokio::select! {
                        code = code_rx.recv() => Ok(code),
                        _ = &mut deadline => Err("T3 Connect authorization timed out.".into()),
                    }
                }
            }
            _ = &mut deadline => Err("T3 Connect authorization timed out.".into()),
        };
        let _ = shutdown_tx.send(());
        let _ = tokio::time::timeout(Duration::from_secs(1), server).await;
        result
    })
}

pub(super) fn authorize(config: &Config, secrets: &Secrets, headless: bool) -> Result<Token> {
    let _lock = lock(secrets)?;
    let headless = headless
        || env::var_os("SSH_CONNECTION").is_some()
        || env::var_os("SSH_TTY").is_some()
        || !io::stdin().is_terminal()
        || !io::stdout().is_terminal();
    match read(secrets)?
        .map(|token| refresh(config, secrets, token))
        .transpose()
    {
        Ok(Some(token)) => return Ok(token),
        Err(_) if headless => println!("T3 Connect sign-in expired. Sign in again."),
        _ => (),
    }
    let clerk = config.clerk()?;
    let agent = http();
    if !headless {
        let verifier = random_urlsafe::<32>()?;
        if let Some(code) = loopback_code(&verifier)? {
            let token = exchange(
                &agent,
                &clerk,
                &[
                    ("grant_type", "authorization_code"),
                    ("code", &code),
                    ("redirect_uri", REDIRECT),
                    ("client_id", &config.client_id),
                    ("code_verifier", &verifier),
                ],
                None,
            )?;
            return persist(secrets, token);
        }
    }
    persist(secrets, device_login(config, &clerk, &agent)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, extract::Form, http::StatusCode, routing::post};
    use std::{
        collections::HashMap,
        sync::atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn device_authorization_retries_pending_and_stores_the_approved_token() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let listener = runtime
            .block_on(tokio::net::TcpListener::bind(("127.0.0.1", 0)))
            .unwrap();
        let clerk = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let polls = std::sync::Arc::new(AtomicUsize::new(0));
        let poll_count = polls.clone();
        let routes = Router::new()
            .route(
                "/oauth/device_authorization",
                post(|Form(form): Form<HashMap<String, String>>| async move {
                    assert_eq!(form["client_id"], "test-client");
                    assert_eq!(form["scope"], SCOPES);
                    Json(serde_json::json!({
                        "device_code": "pending-device",
                        "user_code": "CODE",
                        "verification_uri": "https://clerk.example.invalid/device",
                        "expires_in": 10,
                        "interval": 0
                    }))
                }),
            )
            .route(
                "/oauth/token",
                post(move |Form(form): Form<HashMap<String, String>>| {
                    let count = poll_count.clone();
                    async move {
                        assert_eq!(
                            form["grant_type"],
                            "urn:ietf:params:oauth:grant-type:device_code"
                        );
                        assert_eq!(form["device_code"], "pending-device");
                        assert_eq!(form["client_id"], "test-client");
                        if count.fetch_add(1, Ordering::Relaxed) == 0 {
                            (
                                StatusCode::BAD_REQUEST,
                                Json(serde_json::json!({"error":"authorization_pending"})),
                            )
                        } else {
                            (
                                StatusCode::OK,
                                Json(serde_json::json!({
                                    "access_token":"approved",
                                    "refresh_token":"refresh",
                                    "expires_in":3600,
                                    "token_type":"Bearer"
                                })),
                            )
                        }
                    }
                }),
            );
        let server = runtime.spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let config = Config {
            relay: Url::parse("https://relay.example.invalid").unwrap(),
            publishable_key: String::new(),
            client_id: "test-client".into(),
        };
        let temp = tempfile::tempdir().unwrap();
        let secrets = Secrets::open(temp.path()).unwrap();
        let token = device_login(&config, &clerk, &http()).unwrap();
        persist(&secrets, token).unwrap();
        assert_eq!(read(&secrets).unwrap().unwrap().access_token, "approved");
        assert_eq!(polls.load(Ordering::Relaxed), 2);
        clear(&secrets).unwrap();
        assert!(read(&secrets).unwrap().is_none());
        server.abort();
    }

    #[test]
    fn refresh_keeps_identity_and_refresh_token_when_they_are_omitted() {
        let old = Token {
            access_token: "old-access".into(),
            refresh_token: "old-refresh".into(),
            expires_at_epoch_ms: 0.0,
            identity: Some("owner@example.invalid".into()),
        };
        let response: TokenResponse = serde_json::from_value(serde_json::json!({
            "access_token": "new-access",
            "expires_in": 3600,
            "token_type": "Bearer"
        }))
        .unwrap();
        let new = response.into_token(Some(&old));
        assert_eq!(new.access_token, "new-access");
        assert_eq!(new.refresh_token, old.refresh_token);
        assert_eq!(new.identity, old.identity);
        assert!(new.expires_at_epoch_ms > now());
    }
}
