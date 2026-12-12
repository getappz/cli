//! Node's `CodexChatGptAuth.authenticate`: a PKCE browser sign-in answered on a loopback
//! callback or by a pasted redirect URL.

use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use ring::signature::{self, RsaPublicKeyComponents, UnparsedPublicKey};
use sha2::{Digest, Sha256};
use std::{
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};

const RESOURCE: &str = "https://api.openai.com/v1";
const SCOPE: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const JWKS_TTL: Duration = Duration::from_secs(600);
const FOREIGN: &str = "This redirect URL does not belong to the current sign-in.";

pub(super) struct Callback {
    url: url::Url,
    stream: Option<TcpStream>,
}

/// The redirect a waiting sign-in accepts, shared by its loopback listener and `complete`.
pub(super) struct Pending {
    redirect_uri: String,
    state: String,
    used: bool,
    sender: mpsc::Sender<Callback>,
}

pub(crate) struct Flow {
    pub(super) id: String,
    pub(super) owner: String,
    pub(super) expires_at: Instant,
    pub(super) stopped: AtomicBool,
    pub(super) pending: Mutex<Option<Pending>>,
}

impl Flow {
    pub(super) fn new(id: String, owner: String, expires_at: Instant) -> Self {
        Self {
            id,
            owner,
            expires_at,
            stopped: AtomicBool::new(false),
            pending: Mutex::new(None),
        }
    }

    fn live(&self) -> bool {
        !self.stopped.load(Ordering::Acquire) && Instant::now() < self.expires_at
    }

    /// Accepts a pasted redirect for this sign-in, once.
    pub(super) fn complete(&self, callback: &str) -> Result<(), Failure> {
        let failure = (
            "complete",
            "This redirect URL does not belong to the active ChatGPT sign-in.",
        );
        let mut pending = self.pending.lock().unwrap();
        let pending = pending.as_mut().ok_or(failure)?;
        let url = codex_callback_url(callback, &pending.redirect_uri, &pending.state)
            .map_err(|_| failure)?;
        if pending.used {
            return Err(failure);
        }
        pending.used = true;
        pending
            .sender
            .send(Callback { url, stream: None })
            .map_err(|_| failure)
    }
}

/// Node's `oauthCallbackUrl` with Codex's client-id rule.
pub(super) fn codex_callback_url(
    value: &str,
    redirect_uri: &str,
    state: &str,
) -> Result<url::Url, &'static str> {
    let expected = url::Url::parse(redirect_uri).map_err(|_| FOREIGN)?;
    let pasted = value.trim();
    let scheme = regex::Regex::new(r"(?i)^[a-z][a-z\d+.-]*://").unwrap();
    let callback = if scheme.is_match(pasted) {
        url::Url::parse(pasted)
    } else {
        url::Url::parse(&format!("{}://{pasted}", expected.scheme()))
    }
    .map_err(|_| FOREIGN)?;
    let all = |key: &str| {
        callback
            .query_pairs()
            .filter(|(name, _)| name == key)
            .map(|(_, value)| value.into_owned())
            .collect::<Vec<_>>()
    };
    let (states, codes, errors, clients) =
        (all("state"), all("code"), all("error"), all("client_id"));
    let answered = (codes.len() == 1 && !codes[0].is_empty() && errors.is_empty())
        || (errors.len() == 1 && !errors[0].is_empty() && codes.is_empty());
    if value.len() > 16_384
        || callback.origin() != expected.origin()
        || callback.path() != expected.path()
        || !callback.username().is_empty()
        || callback.password().is_some()
        || callback.fragment().is_some()
        || states.len() != 1
        || states[0] != state
        || !answered
        || clients.len() > 1
        || clients
            .first()
            .is_some_and(|client| !client_pattern().is_match(client))
    {
        return Err(FOREIGN);
    }
    Ok(callback)
}

pub(super) fn client_pattern() -> regex::Regex {
    regex::Regex::new(r"^oaiapp_[\w-]+$").unwrap()
}

/// Node's `providerAuthReturnUrl`: only Appz Studio's own settings or welcome pages.
pub(super) fn return_url(value: Option<&str>) -> Option<String> {
    let mut url = url::Url::parse(value?).ok()?;
    let desktop = matches!(url.scheme(), "t3code" | "t3code-dev") && url.host_str() == Some("app");
    let loopback = match url.host() {
        Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    let web = matches!(url.scheme(), "http" | "https")
        && (loopback || url.origin().ascii_serialization() == "https://app.t3.codes");
    let path = url.path().to_owned();
    if !url.username().is_empty()
        || url.password().is_some()
        || (!desktop && !web)
        || (path != "/welcome" && path != "/settings" && !path.starts_with("/settings/"))
    {
        return None;
    }
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(key, _)| {
            path != "/welcome"
                && [
                    "machine",
                    "project",
                    "checkout",
                    "environmentId",
                    "instanceId",
                ]
                .contains(&key.as_ref())
        })
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    if kept.is_empty() {
        url.set_query(None);
    } else {
        url.query_pairs_mut().clear().extend_pairs(kept);
    }
    let agents = regex::Regex::new(r"^agents:[\w-]+$").unwrap();
    if path != "/welcome" || !url.fragment().is_some_and(|hash| agents.is_match(hash)) {
        url.set_fragment(None);
    }
    Some(url.to_string())
}

fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// Node's `codexAuthCallbackPage`, with Appz Studio's name.
pub(super) fn callback_page(success: bool, return_to: Option<&str>, nonce: &str) -> String {
    let destination = return_url(return_to);
    let title = if success {
        "You're signed in"
    } else {
        "Sign-in couldn't finish"
    };
    let description = match (success, &destination) {
        (true, Some(_)) => "Returning to Appz Studio. You're ready to continue.",
        (true, None) => "Return to Appz Studio to continue. You can close this tab.",
        (false, _) => "Return to Appz Studio and try signing in again.",
    };
    let (light, color, dark, dark_color) = if success {
        ("#ecfdf5", "#059669", "#064e3b", "#34d399")
    } else {
        ("#fef2f2", "#dc2626", "#450a0a", "#f87171")
    };
    let refresh = match (&destination, success) {
        (Some(url), true) => format!(
            r#"<meta http-equiv="refresh" content="1;url={}">"#,
            escape(url)
        ),
        _ => String::new(),
    };
    let link = destination
        .as_deref()
        .map(|url| format!(r#"<a href="{}">Return to Appz Studio</a>"#, escape(url)))
        .unwrap_or_default();
    let icon = if success {
        r#"<path d="m5 12 4 4L19 6"/>"#
    } else {
        r#"<path d="m6 6 12 12M6 18 18 6"/>"#
    };
    format!(
        r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="color-scheme" content="light dark"><title>{title} · Appz Studio</title>
{refresh}
<style>
:root{{font-family:ui-sans-serif,system-ui,-apple-system,BlinkMacSystemFont,"Segoe UI",sans-serif;color:#18181b;background:#fafafa;color-scheme:light dark}}
*{{box-sizing:border-box}}body{{margin:0;min-height:100svh;display:grid;place-items:center;padding:24px}}
main{{width:100%;max-width:440px;background:#fff;border:1px solid #e4e4e7;border-radius:20px;padding:32px;box-shadow:0 12px 40px #00000008}}
.brand{{font-size:18px;letter-spacing:-.5px;margin-bottom:36px;color:#71717a}}.brand strong{{color:#18181b}}
.status{{width:40px;height:40px;border-radius:50%;display:grid;place-items:center;background:{light};color:{color};margin-bottom:20px}}
h1{{font-size:24px;font-weight:600;letter-spacing:-.7px;line-height:1.25;margin:0 0 12px}}p{{font-size:15px;line-height:1.6;color:#71717a;margin:0}}
a{{display:inline-flex;align-items:center;justify-content:center;margin-top:28px;padding:10px 16px;border-radius:8px;background:#2563eb;color:white;font-size:14px;font-weight:500;text-decoration:none}}a:focus-visible{{outline:3px solid #93c5fd;outline-offset:3px}}
@media(prefers-color-scheme:dark){{:root{{color:#fafafa;background:#09090b}}main{{background:#18181b;border-color:#27272a;box-shadow:0 12px 40px #0003}}.brand,p{{color:#a1a1aa}}.brand strong{{color:#fafafa}}.status{{background:{dark};color:{dark_color}}}}}
</style></head><body><main><div class="brand"><strong>Appz</strong> Studio</div>
<div class="status" aria-hidden="true"><svg width="22" height="22" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">{icon}</svg></div>
<h1>{title}</h1><p>{description}</p>
{link}
</main><script nonce="{nonce}">history.replaceState(null,"","/auth/callback");</script></body></html>"#,
        nonce = escape(nonce)
    )
}

fn random(size: usize) -> Result<String, Failure> {
    let mut bytes = vec![0; size];
    getrandom::fill(&mut bytes).map_err(|_| ("start", "Could not start sign-in. Try again."))?;
    Ok(B64.encode(bytes))
}

pub(super) fn now_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
        * 1000.0
}

fn respond(stream: &mut TcpStream, status: &str, body: &str) {
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nconnection: close\r\ncontent-type: text/plain; charset=utf-8\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    );
}

/// Serves `/auth/callback` until the sign-in ends; a stray request does not end it.
fn listen(listener: TcpListener, flow: Arc<Flow>) {
    let _ = listener.set_nonblocking(true);
    while flow.live() {
        let Ok((mut stream, _)) = listener.accept() else {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        };
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut line = String::new();
        {
            let mut reader = BufReader::new(&stream);
            if reader.read_line(&mut line).is_err() {
                continue;
            }
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).map_or(true, |read| read == 0)
                    || header.trim().is_empty()
                {
                    break;
                }
            }
        }
        let mut parts = line.split_whitespace();
        let (method, target) = (
            parts.next().unwrap_or_default(),
            parts.next().unwrap_or_default(),
        );
        let base = "http://127.0.0.1/auth/callback";
        let url = url::Url::parse(base)
            .and_then(|base| base.join(target))
            .ok();
        if method != "GET"
            || url
                .as_ref()
                .is_none_or(|url| url.path() != "/auth/callback")
        {
            respond(&mut stream, "404 Not Found", "");
            continue;
        }
        let mut pending = flow.pending.lock().unwrap();
        let Some(pending) = pending.as_mut() else {
            continue;
        };
        if pending.used {
            respond(&mut stream, "410 Gone", "Sign-in is no longer active.");
            continue;
        }
        match codex_callback_url(url.unwrap().as_str(), base, &pending.state) {
            Err(_) => respond(
                &mut stream,
                "400 Bad Request",
                "This response does not belong to the active sign-in.",
            ),
            Ok(url) => {
                pending.used = true;
                let _ = pending.sender.send(Callback {
                    url,
                    stream: Some(stream),
                });
            }
        }
    }
}

pub(super) struct Context<'a> {
    pub(super) flow: &'a Arc<Flow>,
    pub(super) return_url: Option<String>,
    pub(super) client_callback: bool,
    pub(super) environment_id: String,
    pub(super) id_token_hint: Option<String>,
    pub(super) discovery: &'a str,
    pub(super) keys: &'a Mutex<Option<(Value, Instant)>>,
    /// Applies a state patch while this flow is still the instance's active one.
    pub(super) publish: &'a dyn Fn(Value),
}

/// Runs one browser sign-in. Cancellation and expiry return `Ok(false)`.
pub(super) fn authenticate(
    dir: &Path,
    instance: &str,
    method: &str,
    context: Context,
) -> Result<bool, Failure> {
    let endpoints = discover(context.discovery)?;
    let credentials = account::slot(dir, instance);
    let (active_id, sessions) =
        account::sessions(&credentials).map_err(|detail| ("read", detail))?;
    let previous = sessions
        .iter()
        .find(|session| Some(session.client_id()) == active_id.as_deref());
    let registrations = registrations(dir, instance)?;
    let changing = method == "chatgpt-change-account";
    let selected = method
        .strip_prefix(PROFILE)
        .map(str::to_owned)
        .or_else(|| previous.map(|account| account.client_id().to_owned()))
        .or(registrations.last_client_id.clone());
    let saved = (!changing)
        .then(|| {
            registrations
                .profiles
                .iter()
                .find(|profile| Some(client_id(profile)) == selected.as_deref())
        })
        .flatten();
    // Legacy localhost registrations cannot change on reauth; register 127.0.0.1 instead.
    let legacy = saved
        .and_then(|profile| profile.get("redirectUri"))
        .and_then(Value::as_str)
        .is_some_and(|uri| uri.contains("//localhost:"));
    let registered = (!legacy)
        .then(|| saved.map(|profile| client_id(profile).to_owned()))
        .flatten();
    let tokens = sessions
        .iter()
        .find(|session| Some(session.client_id()) == selected.as_deref());
    let state = random(32)?;
    let nonce = random(32)?;
    let verifier = random(64)?;
    let page_nonce = random(24)?;
    let (sender, callbacks) = mpsc::channel();
    let port = if context.client_callback {
        let mut bytes = [0u8; 2];
        getrandom::fill(&mut bytes)
            .map_err(|_| ("start", "Could not start sign-in. Try again."))?;
        49_152 + u16::from_le_bytes(bytes) % 16_384
    } else {
        let listener = TcpListener::bind("127.0.0.1:0").map_err(|_| {
            (
                "callback",
                "Could not start the local sign-in callback. Try again.",
            )
        })?;
        let port = listener
            .local_addr()
            .map_err(|_| ("callback", "Could not start the local sign-in callback."))?
            .port();
        let flow = context.flow.clone();
        // fire-and-forget: the listener exits once the flow stops or expires.
        std::thread::spawn(move || listen(listener, flow));
        port
    };
    let redirect_uri = format!("http://127.0.0.1:{port}/auth/callback");
    let id_token_hint = tokens
        .and_then(|account| account.id_token())
        .or(context.id_token_hint.as_deref());
    let challenge = B64.encode(Sha256::digest(verifier.as_bytes()));
    let mut url = url::Url::parse(
        endpoints["authorization_endpoint"]
            .as_str()
            .unwrap_or_default(),
    )
    .map_err(|_| ("discover", "Could not reach ChatGPT sign-in. Try again."))?;
    {
        let mut query = url.query_pairs_mut();
        query.clear();
        query.append_pair(
            "client_id",
            registered.as_deref().unwrap_or("dynamic_agent_client"),
        );
        match (&registered, saved) {
            (Some(_), Some(profile)) => {
                if let Some(email) = profile.get("email").and_then(Value::as_str) {
                    query.append_pair("login_hint", email);
                }
                if let Some(hint) = id_token_hint {
                    query.append_pair("id_token_hint", hint);
                }
                if profile.get("sharingEnabled") == Some(&Value::Bool(false))
                    || tokens.is_some_and(|account| !account.sharing())
                {
                    query.append_pair("prompt", "consent");
                }
            }
            _ => {
                query.append_pair("agent_name_hint", "Appz Studio");
            }
        }
        query.append_pair(
            "ext_agent_host_id",
            &format!("urn:uuid:{}", context.environment_id),
        );
        for (key, value) in [
            ("response_type", "code"),
            ("redirect_uri", redirect_uri.as_str()),
            ("scope", SCOPE),
            ("resource", RESOURCE),
            ("state", state.as_str()),
            ("nonce", nonce.as_str()),
            ("code_challenge_method", "S256"),
            ("code_challenge", challenge.as_str()),
        ] {
            query.append_pair(key, value);
        }
    }
    *context.flow.pending.lock().unwrap() = Some(Pending {
        redirect_uri: redirect_uri.clone(),
        state: state.clone(),
        used: false,
        sender,
    });
    (context.publish)(json!({
        "phase":"waiting",
        "interaction":{"type":"browser","id":context.flow.id,"url":url.as_str(),
            "requiresConsent":false,"acceptsCallback":true},
        "authorizationUrl":url.as_str(),
        "message":"Complete sign-in to continue."
    }));
    let received = loop {
        if !context.flow.live() {
            return Ok(false);
        }
        match callbacks.recv_timeout(Duration::from_millis(100)) {
            Ok(received) => break received,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(("callback", "ChatGPT sign-in could not be completed."));
            }
        }
    };
    let mut stream = received.stream;
    let result = verify(
        dir,
        instance,
        &context,
        Exchange {
            returned: &received.url,
            state: &state,
            nonce: &nonce,
            verifier: &verifier,
            redirect_uri: &redirect_uri,
            endpoints: &endpoints,
            registered: registered.as_deref(),
            saved,
            previous_client: previous.map(account::Account::client_id),
            previous_subject: previous
                .filter(|account| Some(account.client_id()) == registered.as_deref())
                .map(account::Account::subject),
            registrations: &registrations,
        },
    );
    if let Some(stream) = stream.as_mut() {
        let page = callback_page(result.is_ok(), context.return_url.as_deref(), &page_nonce);
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\ncontent-type: text/html; charset=utf-8\r\ncache-control: no-store\r\nreferrer-policy: no-referrer\r\ncontent-security-policy: default-src 'none'; style-src 'unsafe-inline'; script-src 'nonce-{page_nonce}'; base-uri 'none'; frame-ancestors 'none'\r\nx-content-type-options: nosniff\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{page}",
            page.len()
        );
    }
    result.map(|()| true)
}

struct Exchange<'a> {
    returned: &'a url::Url,
    state: &'a str,
    nonce: &'a str,
    verifier: &'a str,
    redirect_uri: &'a str,
    endpoints: &'a Value,
    registered: Option<&'a str>,
    saved: Option<&'a Map<String, Value>>,
    previous_client: Option<&'a str>,
    previous_subject: Option<&'a str>,
    registrations: &'a Registrations,
}

fn verify(dir: &Path, instance: &str, context: &Context, input: Exchange) -> Result<(), Failure> {
    let param = |key: &str| {
        input
            .returned
            .query_pairs()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.into_owned())
    };
    if param("state").as_deref() != Some(input.state) {
        return Err((
            "callback",
            "ChatGPT sign-in could not be verified. Start again.",
        ));
    }
    if let Some(error) = param("error") {
        return Err((
            "callback",
            if error == "access_denied" {
                "ChatGPT sign-in was declined. Sign in again when you are ready."
            } else {
                "ChatGPT sign-in could not be completed. Start again."
            },
        ));
    }
    let code = param("code").filter(|code| !code.is_empty());
    let returned_client = param("client_id");
    let client = input
        .registered
        .map(str::to_owned)
        .or(returned_client.clone());
    let (Some(code), Some(client)) = (code, client) else {
        return Err((
            "callback",
            "ChatGPT registration is incomplete. Start sign-in again.",
        ));
    };
    if !client.starts_with("oaiapp_")
        || input.registered.is_some_and(|registered| {
            returned_client
                .as_deref()
                .is_some_and(|id| id != registered)
        })
    {
        return Err((
            "callback",
            "ChatGPT registration is incomplete. Start sign-in again.",
        ));
    }
    *context.flow.pending.lock().unwrap() = None;
    (context.publish)(
        json!({"phase":"verifying","interaction":null,"authorizationUrl":null,
        "message":"Checking provider sign-in."}),
    );
    let token_endpoint = input.endpoints["token_endpoint"]
        .as_str()
        .unwrap_or_default();
    let tokens = match exchange(
        token_endpoint,
        &[
            ("grant_type", "authorization_code"),
            ("client_id", &client),
            ("code", &code),
            ("code_verifier", input.verifier),
            ("redirect_uri", input.redirect_uri),
            ("resource", RESOURCE),
        ],
    ) {
        Err(("code-expired", _)) => {
            if input.registered.is_none() {
                let _lease = lease(&account::slot(dir, instance))?;
                save_registration(
                    dir,
                    instance,
                    profile(&[
                        ("clientId", json!(client)),
                        ("redirectUri", json!(input.redirect_uri)),
                    ]),
                )?;
            }
            return Err((
                "exchange",
                "This sign-in code expired. Reconnect the saved ChatGPT profile to start a fresh sign-in.",
            ));
        }
        result => result?,
    };
    let Some(id_token) = tokens["id_token"]
        .as_str()
        .filter(|token| !token.is_empty())
    else {
        return Err((
            "verify",
            "ChatGPT did not return a verified identity. Sign in again.",
        ));
    };
    let issuer = input.endpoints["issuer"].as_str().unwrap_or_default();
    let unverified = (
        "verify",
        "ChatGPT sign-in could not be verified. Start again.",
    );
    let claims = id_claims(
        id_token,
        &client,
        issuer,
        input.endpoints["jwks_uri"].as_str().unwrap_or_default(),
        context.keys,
    )
    .map_err(|_| unverified)?;
    if claims["nonce"] != input.nonce {
        return Err(unverified);
    }
    let subject = claims["sub"].as_str().ok_or(unverified)?.to_owned();
    let email = claims["email"].as_str().map(str::to_owned);
    let expected = input
        .saved
        .and_then(|profile| profile.get("subject"))
        .and_then(Value::as_str)
        .or(input.previous_subject);
    if input.registered.is_some() && expected.is_some_and(|expected| expected != subject) {
        return Err((
            "verify",
            "This sign-in returned a different ChatGPT account. Use the different-account sign-in option instead. Your saved connection is unchanged.",
        ));
    }
    if let Some(known) = input
        .registrations
        .profiles
        .iter()
        .find(|profile| client_id(profile) == client)
    {
        let moved = known
            .get("redirectUri")
            .and_then(Value::as_str)
            .is_some_and(|original| {
                match (
                    url::Url::parse(original),
                    url::Url::parse(input.redirect_uri),
                ) {
                    (Ok(original), Ok(current)) => {
                        original.scheme() != current.scheme()
                            || original.host_str() != current.host_str()
                            || original.path() != current.path()
                    }
                    _ => true,
                }
            });
        if moved
            || known
                .get("subject")
                .and_then(Value::as_str)
                .is_some_and(|known| known != subject)
        {
            return Err((
                "verify",
                "ChatGPT returned a conflicting account registration. Start again.",
            ));
        }
    }
    if !tokens["token_type"]
        .as_str()
        .is_some_and(|kind| kind.eq_ignore_ascii_case("bearer"))
    {
        return Err((
            "verify",
            "ChatGPT returned an unsupported connection. Sign in again.",
        ));
    }
    let scopes: Vec<&str> = tokens["scope"]
        .as_str()
        .unwrap_or_default()
        .split_whitespace()
        .collect();
    let sharing = scopes.contains(&SHARING);
    {
        let credentials = account::slot(dir, instance);
        let lease = lease(&credentials)?;
        save_registration(
            dir,
            instance,
            profile(&[
                ("clientId", json!(client)),
                ("redirectUri", json!(input.redirect_uri)),
                ("sharingEnabled", json!(sharing)),
                ("subject", json!(subject)),
                ("email", json!(email)),
            ]),
        )?;
        let earliest = match &tokens["earliest_refresh_at"] {
            Value::Number(seconds) => seconds.as_f64().map(|seconds| seconds * 1000.0),
            Value::String(date) => chrono::DateTime::parse_from_rfc3339(date)
                .ok()
                .map(|date| date.timestamp_millis() as f64),
            _ => None,
        };
        let (active, _) = account::sessions(&credentials).map_err(|detail| ("read", detail))?;
        let record = json!({
            "clientId":client,"accessToken":tokens["access_token"],"idToken":id_token,"issuer":issuer,
            "refreshToken":tokens.get("refresh_token").cloned().unwrap_or(Value::Null),
            "expiresAt":now_ms() + tokens["expires_in"].as_f64().unwrap_or_default() * 1000.0,
            "earliestRefreshAt":earliest,"scopes":scopes,"subject":subject,"email":email
        });
        account::store_session(&credentials, &lease, record, sharing || active.is_none())
            .map_err(|detail| ("save", detail))?;
    }
    if !sharing {
        return Err((
            "sharing",
            if input
                .previous_client
                .is_some_and(|previous| previous != client)
            {
                "Token sharing was not enabled for the new account. Your existing ChatGPT connection is unchanged."
            } else {
                "Signed in with ChatGPT, but token sharing is disabled. Sign in again and enable token sharing, or use another provider."
            },
        ));
    }
    Ok(())
}

fn profile(fields: &[(&str, Value)]) -> Map<String, Value> {
    fields
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect()
}

/// Node's authorization-code `exchange`, with its OAuth error mapping.
fn exchange(endpoint: &str, form: &[(&str, &str)]) -> Result<Value, Failure> {
    let unavailable = (
        "exchange",
        "ChatGPT sign-in is temporarily unavailable. Try again.",
    );
    let (ok, body) = match agent()
        .post(endpoint)
        .timeout(Duration::from_secs(30))
        .set("accept", "application/json")
        .send_form(form)
    {
        Ok(response) => (true, response),
        Err(ureq::Error::Status(_, response)) => (false, response),
        Err(_) => return Err(unavailable),
    };
    let raw: Value =
        serde_json::from_reader(body.into_reader().take(256 * 1024)).map_err(|_| unavailable)?;
    if !ok {
        let error = raw["error"].as_str().ok_or((
            "exchange",
            "ChatGPT did not accept this sign-in. Try again.",
        ))?;
        return Err(match error {
            "invalid_client" => (
                "client",
                "OpenAI rejected this app's client registration. Check the ChatGPT connection configuration.",
            ),
            "invalid_grant" => ("code-expired", "This sign-in code expired. Start again."),
            "access_denied" => (
                "exchange",
                "ChatGPT sign-in was declined. Sign in again when you are ready.",
            ),
            _ => ("exchange", "ChatGPT could not complete sign-in. Try again."),
        });
    }
    let text = |key: &str| raw[key].as_str();
    let valid = text("access_token").is_some_and(|token| !token.is_empty())
        && text("token_type").is_some()
        && raw["expires_in"]
            .as_u64()
            .is_some_and(|seconds| seconds > 0)
        && text("scope").is_some()
        && raw
            .get("refresh_token")
            .is_none_or(|token| token.as_str().is_some_and(|token| !token.is_empty()))
        && raw.get("id_token").is_none_or(Value::is_string)
        && raw
            .get("earliest_refresh_at")
            .is_none_or(|at| at.is_string() || at.as_f64().is_some_and(f64::is_finite));
    if !valid {
        return Err((
            "exchange",
            "ChatGPT returned an invalid token response. Sign in again.",
        ));
    }
    Ok(raw)
}

fn fetch_keys(uri: &str, keys: &Mutex<Option<(Value, Instant)>>) -> Result<Value, ()> {
    let response = agent()
        .get(uri)
        .timeout(Duration::from_secs(5))
        .call()
        .map_err(drop)?;
    if response.status() != 200 {
        return Err(());
    }
    let set: Value =
        serde_json::from_reader(response.into_reader().take(256 * 1024)).map_err(drop)?;
    if !set["keys"].is_array() {
        return Err(());
    }
    *keys.lock().unwrap() = Some((set.clone(), Instant::now() + JWKS_TTL));
    Ok(set)
}

enum KeyError {
    NotFound,
    Invalid,
}

/// Verifies an RS256 or ES256 ID token against the issuer's key set, as Node's jose call does.
pub(super) fn id_claims(
    token: &str,
    audience: &str,
    issuer: &str,
    jwks: &str,
    keys: &Mutex<Option<(Value, Instant)>>,
) -> Result<Value, ()> {
    let cached = keys
        .lock()
        .unwrap()
        .clone()
        .filter(|(_, expires)| Instant::now() < *expires);
    match cached {
        None => check(token, audience, issuer, &fetch_keys(jwks, keys)?).map_err(drop),
        Some((set, _)) => match check(token, audience, issuer, &set) {
            Err(KeyError::NotFound) => {
                check(token, audience, issuer, &fetch_keys(jwks, keys)?).map_err(drop)
            }
            result => result.map_err(drop),
        },
    }
}

fn check(token: &str, audience: &str, issuer: &str, set: &Value) -> Result<Value, KeyError> {
    let mut parts = token.split('.');
    let (Some(header), Some(payload), Some(signature), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(KeyError::Invalid);
    };
    let message = format!("{header}.{payload}");
    let decode = |part: &str| B64.decode(part).map_err(|_| KeyError::Invalid);
    let header: Value = serde_json::from_slice(&decode(header)?).map_err(|_| KeyError::Invalid)?;
    let claims: Value = serde_json::from_slice(&decode(payload)?).map_err(|_| KeyError::Invalid)?;
    let signature = decode(signature)?;
    let alg = header["alg"].as_str().ok_or(KeyError::Invalid)?;
    let (kty, curve) = match alg {
        "RS256" => ("RSA", None),
        "ES256" => ("EC", Some("P-256")),
        _ => return Err(KeyError::Invalid),
    };
    let candidates: Vec<&Value> = set["keys"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|key| {
            key["kty"] == kty
                && curve.is_none_or(|curve| key["crv"] == curve)
                && header
                    .get("kid")
                    .is_none_or(|kid| key.get("kid") == Some(kid))
                && key.get("alg").is_none_or(|key_alg| key_alg == alg)
                && key.get("use").is_none_or(|usage| usage == "sig")
        })
        .collect();
    if candidates.is_empty() {
        return Err(KeyError::NotFound);
    }
    let verified = candidates.iter().any(|key| {
        let field = |name: &str| key[name].as_str().and_then(|value| B64.decode(value).ok());
        match alg {
            "RS256" => field("n").zip(field("e")).is_some_and(|(n, e)| {
                let strip = |bytes: Vec<u8>| {
                    bytes
                        .into_iter()
                        .skip_while(|byte| *byte == 0)
                        .collect::<Vec<_>>()
                };
                RsaPublicKeyComponents {
                    n: strip(n),
                    e: strip(e),
                }
                .verify(
                    &signature::RSA_PKCS1_2048_8192_SHA256,
                    message.as_bytes(),
                    &signature,
                )
                .is_ok()
            }),
            _ => field("x").zip(field("y")).is_some_and(|(x, y)| {
                let point = [&[4u8][..], &x, &y].concat();
                UnparsedPublicKey::new(&signature::ECDSA_P256_SHA256_FIXED, point)
                    .verify(message.as_bytes(), &signature)
                    .is_ok()
            }),
        }
    });
    if !verified {
        return Err(KeyError::Invalid);
    }
    let now = now_ms() / 1000.0;
    let audience_ok = match &claims["aud"] {
        Value::String(value) => value == audience,
        Value::Array(values) => values.iter().any(|value| value == audience),
        _ => false,
    };
    let exp = claims["exp"].as_f64().ok_or(KeyError::Invalid)?;
    if claims["iss"] != issuer
        || !audience_ok
        || exp <= now - 5.0
        || claims
            .get("nbf")
            .is_some_and(|nbf| nbf.as_f64().is_none_or(|nbf| nbf > now + 5.0))
        || claims.get("iat").is_some_and(|iat| iat.as_f64().is_none())
        || !claims["sub"].is_string()
    {
        return Err(KeyError::Invalid);
    }
    Ok(claims)
}
