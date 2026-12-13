use super::{OFF_THERE, REDIRECT, access, enabled, field, random};
use crate::serve::auth::Authority;
use axum::{
    Json,
    body::to_bytes,
    extract::Request,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};
use url::Url;
mod browser;

struct Decision {
    client: String,
    origin: String,
    redirect: String,
    peer: bool,
    name: String,
    level: String,
    challenge: String,
    expires: Instant,
    revocations: i64,
}
static CODES: LazyLock<Mutex<HashMap<String, Decision>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
fn invalid() -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(
            json!({"error":"invalid_request","error_description":"Invalid peer sign-in request."}),
        ),
    )
        .into_response()
}
pub(crate) async fn handle(a: Arc<Authority>, request: Request) -> Response {
    let path = request.uri().path().to_owned();
    let origin =
        crate::serve::mcp_public_origin(request.headers()).unwrap_or_else(|| a.origin.clone());
    if request.method() == axum::http::Method::GET {
        return browser::authorize(&a, request.uri().query().unwrap_or_default());
    }
    let browser_token = request
        .headers()
        .get(header::COOKIE)
        .and_then(|value| value.to_str().ok())
        .and_then(|cookies| {
            cookies
                .split(';')
                .filter_map(|cookie| cookie.trim().split_once('='))
                .find(|(name, _)| *name == a.cookie)
        })
        .map(|(_, value)| value.to_owned());
    let form = matches!(path.as_str(), "/oauth/mcp/token" | "/oauth/mcp/revoke");
    if !form
        && !matches!(
            path.as_str(),
            "/oauth/mcp/register" | "/oauth/mcp/approval" | "/oauth/mcp/decision"
        )
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    let media = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next());
    if media
        != Some(if form {
            "application/x-www-form-urlencoded"
        } else {
            "application/json"
        })
    {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    let Ok(bytes) = to_bytes(request.into_body(), 32 * 1024).await else {
        return invalid();
    };
    let input = if form {
        let mut v = json!({});
        for (k, s) in url::form_urlencoded::parse(&bytes) {
            if v.get(k.as_ref()).is_some() {
                return invalid();
            }
            v[k.as_ref()] = json!(s)
        }
        v
    } else {
        let Ok(v) = serde_json::from_slice(&bytes) else {
            return invalid();
        };
        v
    };
    let result = tokio::task::spawn_blocking(move || {
        process(&a, &path, &input, browser_token.as_deref(), &origin).map_err(|_| ())
    })
    .await;
    match result {
        Ok(Ok((status, Some(v)))) => {
            (status, [(header::CACHE_CONTROL, "no-store")], Json(v)).into_response()
        }
        Ok(Ok((status, None))) => (status, [(header::CACHE_CONTROL, "no-store")]).into_response(),
        _ => invalid(),
    }
}
type Outcome = (StatusCode, Option<Value>);

fn process(
    a: &Authority,
    path: &str,
    input: &Value,
    browser_token: Option<&str>,
    // The address this request arrived at, which is the one a linking environment names.
    origin: &str,
) -> super::Result<Outcome> {
    if path == "/oauth/mcp/revoke" {
        if let Some(token) = input["token"].as_str() {
            a.revoke_oauth_client(token)?;
        }
        return Ok((StatusCode::OK, None));
    }
    if path == "/oauth/mcp/register" && input["software_id"] != "t3code-peer-link" {
        return browser::register(a, input);
    }
    let auth = &input["authorization"];
    let browser_client = |input: &Value| {
        input["client_id"]
            .as_str()
            .is_some_and(|id| a.oauth_client(id, "browser-client").is_ok())
    };
    if path == "/oauth/mcp/approval" || path == "/oauth/mcp/decision" && browser_client(auth) {
        return browser::approval(a, path, input, browser_token);
    }
    let browser_exchange = path == "/oauth/mcp/token" && browser_client(input);
    if !browser_exchange && !enabled(a.dir()) {
        if path == "/oauth/mcp/register" {
            let refusal = json!({"error":"invalid_client_metadata","error_description":OFF_THERE});
            return Ok((StatusCode::BAD_REQUEST, Some(refusal)));
        }
        return Err("Peer links disabled.".into());
    }
    let mut conn = Connection::open_with_flags(
        a.dir().join("statev2.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
    )?;
    conn.busy_timeout(Duration::from_secs(3))?;
    match path {
        "/oauth/mcp/register" => {
            let name = field(input, "client_name")?;
            if name.encode_utf16().count() > 200
                || input["software_id"] != "t3code-peer-link"
                || input["redirect_uris"] != json!([REDIRECT])
            {
                return Err("Invalid registration.".into());
            }
            Ok((
                StatusCode::CREATED,
                Some(
                    json!({"client_id":a.peer_registration(name),"client_name":name,"software_id":"t3code-peer-link","redirect_uris":[REDIRECT],"grant_types":["authorization_code"],"response_types":["code"],"token_endpoint_auth_method":"none"}),
                ),
            ))
        }
        "/oauth/mcp/decision" => {
            let auth = &input["authorization"];
            let decision = &input["decision"];
            let client = field(auth, "client_id")?;
            let name = a.peer_client_name(client)?;
            let level = field(decision, "access")?;
            let grants = access(level).ok_or("Invalid access level.")?;
            let challenge = field(auth, "code_challenge")?;
            let state = field(auth, "state")?;
            if decision["_tag"] != "pairing-code"
                || auth["response_type"] != "code"
                || auth["redirect_uri"] != REDIRECT
                || auth["resource"] != format!("{origin}/mcp")
                || auth["code_challenge_method"] != "S256"
                || challenge.len() != 43
                || B64.decode(challenge)?.len() != 32
                || state.len() > 2048
            {
                return Err("Invalid authorization.".into());
            }
            // Node answers a refused code with its reason, so the linking side can show it.
            let refused = |message: &str| {
                Ok((
                    StatusCode::BAD_REQUEST,
                    Some(json!({"_tag":"AuthMcpApprovalError","message":message})),
                ))
            };
            let typed = field(decision, "code")?.trim();
            if approval_code(typed) {
                return refused("Linking needs a plain pairing code, not an app approval code.");
            }
            let compact = typed.replace(|c: char| c.is_whitespace() || c == '-', "");
            let pairing = if pairing_code(&compact) {
                compact.to_uppercase()
            } else {
                typed.to_owned()
            };
            let mut pending = CODES.lock().map_err(|_| "Peer sign-in unavailable.")?;
            let now = Instant::now();
            pending.retain(|_, v| v.expires > now);
            if pending.len() >= 1024 {
                return Err("Too many pending approvals.".into());
            }
            let code = random(32)?;
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let revocations = revocations(&tx)?;
            if !consume_pairing(
                &tx,
                &pairing,
                &format!("mcp-approval:peer-link:{level}"),
                &grants,
            )? {
                return refused(if lacks_scope(&tx, &pairing, &grants)? {
                    "That pairing code cannot grant this access. It has not been used, so choose an access level it grants, or create a code with the standard scopes."
                } else {
                    "That pairing code is unknown, expired, or already used."
                });
            }
            tx.commit()?;
            pending.insert(
                code.clone(),
                Decision {
                    client: client.into(),
                    origin: origin.into(),
                    redirect: REDIRECT.into(),
                    peer: true,
                    name,
                    level: level.into(),
                    challenge: challenge.into(),
                    revocations,
                    expires: now + Duration::from_secs(60),
                },
            );
            let mut redirect = Url::parse(REDIRECT)?;
            redirect
                .query_pairs_mut()
                .append_pair("state", state)
                .append_pair("code", &code);
            Ok((
                StatusCode::OK,
                Some(json!({"redirectTo":redirect.as_str()})),
            ))
        }
        "/oauth/mcp/token" => {
            let verifier = field(input, "code_verifier")?;
            if input["grant_type"] != "authorization_code" {
                return Ok(browser::error(
                    "unsupported_grant_type",
                    "Only authorization_code is supported.",
                ));
            }
            let client = field(input, "client_id")?;
            let redirect = field(input, "redirect_uri")?;
            if !browser_exchange && a.peer_client_name(client).is_err() {
                return Ok(browser::error("invalid_client", "The client is unknown."));
            }
            let d = CODES
                .lock()
                .map_err(|_| "Peer sign-in unavailable.")?
                .remove(field(input, "code")?);
            let grant_error = || {
                browser::error(
                    "invalid_grant",
                    "The authorization code is invalid or expired.",
                )
            };
            let Some(d) = d else {
                return Ok(grant_error());
            };
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            if d.expires <= Instant::now()
                || d.client != client
                || d.origin != if d.peer { origin } else { &a.origin }
                || d.redirect != redirect
                || (d.peer && input["resource"] != format!("{origin}/mcp"))
                || (!d.peer && !browser::same_resource(a, input))
                || !(43..=128).contains(&verifier.len())
                || !verifier
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
                || d.challenge != B64.encode(Sha256::digest(verifier.as_bytes()))
                || revocations(&tx)? != d.revocations
            {
                return Ok(grant_error());
            }
            let token = a.oauth_token(
                &tx,
                &d.name,
                &d.level,
                &access(&d.level).ok_or("Invalid access.")?,
                d.peer,
            )?;
            tx.commit()?;
            Ok((StatusCode::OK, Some(token)))
        }
        _ => Err("Unsupported OAuth request.".into()),
    }
}
fn consume_pairing(
    tx: &rusqlite::Transaction<'_>,
    credential: &str,
    subject: &str,
    grants: &[&str],
) -> super::Result<bool> {
    Ok(tx.execute(
        "UPDATE auth_pairing_links SET consumed_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')
         WHERE credential=?1 AND method='one-time-token' AND revoked_at IS NULL AND consumed_at IS NULL
           AND julianday(expires_at)>julianday('now') AND (subject='one-time-token' OR subject=?2)
           AND proof_key_thumbprint IS NULL AND requires_connect_approval=0
           AND NOT EXISTS(SELECT 1 FROM json_each(?3) needed
             WHERE needed.value NOT IN (SELECT value FROM json_each(auth_pairing_links.scopes)))",
        params![credential, subject, serde_json::to_string(grants)?],
    )? == 1)
}

fn pairing_code(code: &str) -> bool {
    code.len() == 12
        && code
            .bytes()
            .all(|b| b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ".contains(&b.to_ascii_uppercase()))
}
/// An app approval code such as `AUTO-Q8RZ3NWD5KTC`, which approves one app's sign-in.
fn approval_code(code: &str) -> bool {
    code.split_once('-').is_some_and(|(prefix, token)| {
        ["READ", "SUPERVISED", "EDITS", "AUTO", "FULL"]
            .iter()
            .any(|p| p.eq_ignore_ascii_case(prefix))
            && pairing_code(token)
    })
}
/// Node's refusal order once a code cannot be spent: a live code (not revoked, used, expired or
/// bound to a key) whose scopes miss the requested access is "insufficient scope"; anything else
/// is "unknown, expired, or already used".
fn lacks_scope(
    tx: &rusqlite::Transaction<'_>,
    credential: &str,
    grants: &[&str],
) -> super::Result<bool> {
    Ok(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM auth_pairing_links
         WHERE credential=?1 AND revoked_at IS NULL AND consumed_at IS NULL
           AND julianday(expires_at)>julianday('now') AND proof_key_thumbprint IS NULL
           AND EXISTS(SELECT 1 FROM json_each(?2) needed
             WHERE needed.value NOT IN (SELECT value FROM json_each(auth_pairing_links.scopes))))",
        params![credential, serde_json::to_string(grants)?],
        |r| r.get(0),
    )?)
}

fn revocations(db: &Connection) -> rusqlite::Result<i64> {
    db.query_row(
        "SELECT count(*) FROM auth_sessions WHERE revoked_at IS NOT NULL",
        [],
        |r| r.get(0),
    )
}
