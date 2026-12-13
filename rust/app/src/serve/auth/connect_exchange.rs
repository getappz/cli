use super::*;
use axum::{Form, extract::FromRequest};
use ring::signature::{ECDSA_P256_SHA256_FIXED, UnparsedPublicKey};

const ACCESS_TOKEN_TYPE: &str = "urn:ietf:params:oauth:token-type:access_token";
pub(super) const DPOP: &str = "dpop-access-token";

#[derive(serde::Deserialize)]
struct ExchangeForm {
    grant_type: String,
    subject_token_type: String,
    requested_token_type: String,
    subject_token: String,
    scope: Option<String>,
    client_label: Option<String>,
    client_device_type: Option<String>,
    client_os: Option<String>,
}

enum Exchange {
    Issued(Value),
    Invalid,
    ScopeNotGranted,
    Pending,
}

pub(in crate::serve) async fn handle(authority: Arc<Authority>, request: Request) -> Response {
    let trace = Uuid::new_v4().simple().to_string();
    let reject = |reason: Option<&str>, challenge: bool| {
        let mut body = json!({
            "_tag":"EnvironmentAuthInvalidError","code":"auth_invalid",
            "reason":"invalid_credential","traceId":trace,
        });
        if let Some(reason) = reason {
            body["dpopFailureReason"] = json!(reason);
        }
        let mut response = credential_response(StatusCode::UNAUTHORIZED, body);
        if challenge {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, "DPoP".parse().unwrap());
        }
        response
    };
    let headers = request.headers().clone();
    let url = proof_url(&request);
    let ip = super::super::client_ip(&request);
    if !headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|value| {
            value
                .trim()
                .eq_ignore_ascii_case("application/x-www-form-urlencoded")
        })
    {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    let Ok(Form(form)) = Form::<ExchangeForm>::from_request(request, &()).await else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if form.grant_type != "urn:ietf:params:oauth:grant-type:token-exchange"
        || form.subject_token_type != "urn:t3:params:oauth:token-type:environment-bootstrap"
        || form.requested_token_type != ACCESS_TOKEN_TYPE
        || form.subject_token.trim().is_empty()
        || form.client_device_type.as_deref().is_some_and(|device| {
            !matches!(device, "desktop" | "mobile" | "tablet" | "bot" | "unknown")
        })
        || [&form.client_label, &form.client_os].iter().any(|value| {
            value
                .as_deref()
                .is_some_and(|value| value.trim().is_empty())
        })
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let invalid_scope = |reason| {
        credential_response(
            StatusCode::BAD_REQUEST,
            json!({
                "_tag":"EnvironmentRequestInvalidError","code":"invalid_request","reason":reason,"traceId":trace,
            }),
        )
    };
    let scopes = if let Some(scope) = &form.scope {
        let mut scopes = Vec::new();
        for item in scope.trim().split(' ') {
            if item.is_empty()
                || !item
                    .bytes()
                    .all(|b| matches!(b, b'!' | b'#'..=b'[' | b']'..=b'~'))
            {
                return invalid_scope("invalid_scope");
            }
            if valid_scope(item) && !scopes.iter().any(|scope| scope == item) {
                scopes.push(item.to_owned());
            }
        }
        if scopes.is_empty() {
            return invalid_scope("invalid_scope");
        }
        Some(scopes)
    } else {
        None
    };
    // Without a proof this is an ordinary pairing link; with one it is a T3 Connect grant.
    let thumbprint = match headers.get("dpop") {
        None => None,
        Some(proof) => {
            let Ok(proof) = proof.to_str() else {
                return reject(Some("invalid_proof"), true);
            };
            match verify_proof(proof, &Method::POST, url.as_ref(), None) {
                Ok(proof) => Some(proof.thumbprint),
                Err(reason) => return reject(Some(reason), true),
            }
        }
    };
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    match tokio::task::spawn_blocking(move || {
        match thumbprint {
            Some(thumbprint) => exchange(&authority, form, scopes, thumbprint, user_agent, ip),
            None => exchange_pairing(&authority, form, scopes, user_agent, ip),
        }
        .map_err(|_| ())
    })
    .await
    {
        Ok(Ok(Exchange::Issued(body))) => credential_response(StatusCode::OK, body),
        Ok(Ok(Exchange::Invalid)) => reject(None, false),
        Ok(Ok(Exchange::ScopeNotGranted)) => invalid_scope("scope_not_granted"),
        Ok(Ok(Exchange::Pending)) => credential_response(
            StatusCode::FORBIDDEN,
            json!({
                "_tag":"EnvironmentConnectApprovalPendingError","code":"connect_approval_pending","traceId":trace,
            }),
        ),
        _ => credential_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({
                "_tag":"EnvironmentInternalError","code":"internal_error",
                "reason":"access_token_issuance_failed","traceId":trace,
            }),
        ),
    }
}

fn credential_response(status: StatusCode, body: Value) -> Response {
    (
        status,
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::PRAGMA, "no-cache"),
        ],
        Json(body),
    )
        .into_response()
}

pub(in crate::serve) fn proof_url(request: &Request) -> Option<url::Url> {
    let headers = request.headers();
    let host = headers
        .get(header::HOST)?
        .to_str()
        .ok()
        .filter(|host| !host.contains(|c: char| c.is_whitespace() || "/\\?#@".contains(c)))?;
    let scheme = if headers
        .get("x-forwarded-proto")
        .is_some_and(|value| value == "https")
    {
        "https"
    } else {
        "http"
    };
    url::Url::parse(&format!("{scheme}://{host}{}", request.uri().path())).ok()
}

struct Proof {
    thumbprint: String,
    claims: Value,
}

/// `bound` is the session's key thumbprint and access token. Checks run in Node's
/// `verifyDpopProof` order, so a proof with two faults reports the same reason.
fn verify_proof(
    proof: &str,
    request_method: &Method,
    url: Option<&url::Url>,
    bound: Option<(&str, &str)>,
) -> std::result::Result<Proof, &'static str> {
    const INVALID: &str = "invalid_proof";
    let (signing_input, signature) = proof.rsplit_once('.').ok_or(INVALID)?;
    let (protected, payload) = signing_input.split_once('.').ok_or(INVALID)?;
    let decode = |part| -> std::result::Result<Value, &'static str> {
        serde_json::from_slice(&B64.decode(part).map_err(|_| INVALID)?).map_err(|_| INVALID)
    };
    let protected = decode(protected)?;
    let payload = decode(payload)?;
    let jwk = &protected["jwk"];
    if protected["typ"] != "dpop+jwt"
        || protected["alg"] != "ES256"
        || jwk["kty"] != "EC"
        || jwk["crv"] != "P-256"
        || jwk.get("d").is_some()
        || payload["jti"].as_str().is_none_or(str::is_empty)
        || payload.get("ath").is_some_and(|ath| !ath.is_string())
    {
        return Err(INVALID);
    }
    let required = |value: &Value| {
        value
            .as_str()
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    let method = required(&payload["htm"]).ok_or(INVALID)?;
    let htu = required(&payload["htu"]).ok_or(INVALID)?;
    let iat = payload["iat"].as_i64().ok_or(INVALID)?;
    let x = jwk["x"].as_str().ok_or(INVALID)?;
    let y = jwk["y"].as_str().ok_or(INVALID)?;
    let canonical = json!({"crv":"P-256","kty":"EC","x":x,"y":y}).to_string();
    let thumbprint = B64.encode(Sha256::digest(canonical));
    if bound.is_some_and(|(expected, _)| thumbprint != expected) {
        return Err("key_mismatch");
    }
    if !method.eq_ignore_ascii_case(request_method.as_str())
        || url.is_none_or(|url| htu != url.as_str())
    {
        return Err("request_mismatch");
    }
    if bound.is_some_and(|(_, token)| payload["ath"] != B64.encode(Sha256::digest(token))) {
        return Err("token_mismatch");
    }
    let coordinate = |part| -> std::result::Result<[u8; 32], &'static str> {
        B64.decode(part)
            .map_err(|_| INVALID)?
            .try_into()
            .map_err(|_| INVALID)
    };
    let mut public_key = [4; 65];
    public_key[1..33].copy_from_slice(&coordinate(x)?);
    public_key[33..].copy_from_slice(&coordinate(y)?);
    UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, public_key)
        .verify(
            signing_input.as_bytes(),
            &B64.decode(signature).map_err(|_| INVALID)?,
        )
        .map_err(|_| INVALID)?;
    if (millis() / 1000).abs_diff(iat) > 300 {
        return Err("time_window");
    }
    Ok(Proof {
        thumbprint,
        claims: payload,
    })
}

pub(super) fn consume_proof(
    authority: &Authority,
    proof: Option<&str>,
    method: &Method,
    url: Option<&url::Url>,
    thumbprint: &str,
    token: &str,
) -> std::result::Result<(), &'static str> {
    let proof = verify_proof(
        proof.ok_or("invalid_proof")?,
        method,
        url,
        Some((thumbprint, token)),
    )?;
    let jti = proof.claims["jti"].as_str().ok_or("invalid_proof")?;
    let replay_key = B64.encode(Sha256::digest(format!("{thumbprint}:{jti}")));
    let path = authority
        .dir()
        .join("secrets")
        .join(format!("dpop-proof-{replay_key}.bin"));
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Err("replay"),
        Err(_) => Err("replay_store"),
    }
}

/// A pairing link spent for a bearer session, under the same conditions as `redeem`.
fn exchange_pairing(
    authority: &Authority,
    form: ExchangeForm,
    requested: Option<Vec<String>>,
    user_agent: Option<String>,
    ip: Option<String>,
) -> Result<Exchange> {
    let credential: String = form
        .subject_token
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect::<String>()
        .to_ascii_uppercase();
    let mut conn = db(&authority.path)?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let now = millis();
    let stamp = iso(now)?;
    let grant = tx.query_row(
        "SELECT id,scopes,subject,label FROM auth_pairing_links
         WHERE credential=?1 AND method='one-time-token' AND subject IN ('one-time-token','administrative-bootstrap')
         AND proof_key_thumbprint IS NULL AND requires_connect_approval=0
         AND consumed_at IS NULL AND revoked_at IS NULL AND julianday(expires_at)>julianday(?2)",
        params![credential, stamp],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, Option<String>>(3)?)),
    ).optional()?;
    let Some((id, allowed, subject, label)) = grant else {
        return Ok(Exchange::Invalid);
    };
    let allowed: Vec<String> = serde_json::from_str(&allowed)?;
    let scopes: Vec<_> = requested
        .unwrap_or_else(|| allowed.clone())
        .into_iter()
        .filter(|scope| valid_scope(scope) && allowed.contains(scope))
        .collect();
    // Refused before the code is spent, so it can still be used with scopes it does grant.
    if scopes.is_empty() {
        return Ok(Exchange::ScopeNotGranted);
    }
    let sid = Uuid::new_v4().to_string();
    let exp = now + BROWSER_SESSION_MS;
    tx.execute(
        "UPDATE auth_pairing_links SET consumed_at=?1 WHERE id=?2",
        params![stamp, id],
    )?;
    tx.execute(
        "INSERT INTO auth_sessions(session_id,subject,scopes,method,client_label,client_device_type,
         client_os,client_user_agent,issued_at,expires_at,client_ip_address) VALUES (?1,?2,?3,'bearer-access-token',?4,?5,?6,?7,?8,?9,?10)",
        params![sid, subject, serde_json::to_string(&scopes)?,
            label.as_deref().or(form.client_label.as_deref().map(str::trim)),
            form.client_device_type.as_deref().unwrap_or("unknown"),
            form.client_os.as_deref().map(str::trim), user_agent, stamp, iso(exp)?, ip],
    )?;
    let token = authority.sign(&json!({
        "v":1,"kind":"session","sid":sid,"sub":subject,"scopes":scopes,
        "method":"bearer-access-token","iat":now,"exp":exp,
    }));
    tx.commit()?;
    Ok(Exchange::Issued(json!({
        "access_token":token,"issued_token_type":ACCESS_TOKEN_TYPE,"token_type":"Bearer",
        "expires_in":(exp-millis())/1000,"scope":scopes.join(" "),
    })))
}

fn exchange(
    authority: &Authority,
    form: ExchangeForm,
    requested: Option<Vec<String>>,
    thumbprint: String,
    user_agent: Option<String>,
    ip: Option<String>,
) -> Result<Exchange> {
    let credential: String = form
        .subject_token
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect::<String>()
        .to_ascii_uppercase();
    let mut conn = db(&authority.path)?;
    // Take the same write lock as approval and revocation before reading the grant.
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let now = millis();
    let stamp = iso(now)?;
    let grant = tx.query_row(
        "SELECT id,scopes,label,requires_connect_approval=1 AND NOT EXISTS(
           SELECT 1 FROM auth_connect_devices WHERE proof_key_thumbprint=?2)
         FROM auth_pairing_links
         WHERE credential=?1 AND proof_key_thumbprint=?2 AND subject='cloud-connect' AND method='one-time-token'
         AND consumed_at IS NULL AND revoked_at IS NULL AND julianday(expires_at)>julianday(?3)",
        params![credential, thumbprint, stamp],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, Option<String>>(2)?, row.get::<_, bool>(3)?)),
    ).optional()?;
    let Some((id, allowed, label, pending)) = grant else {
        return Ok(Exchange::Invalid);
    };
    let allowed: Vec<String> = serde_json::from_str(&allowed)?;
    let scopes: Vec<_> = requested
        .unwrap_or_else(|| allowed.clone())
        .into_iter()
        .filter(|scope| valid_scope(scope) && allowed.contains(scope))
        .collect();
    if scopes.is_empty() {
        return Ok(Exchange::ScopeNotGranted);
    }
    let device_type = form.client_device_type.as_deref().unwrap_or("unknown");
    let mut client = json!({"deviceType":device_type});
    if let Some(label) = form.client_label.as_deref() {
        client["label"] = json!(label.trim());
    }
    if let Some(os) = form.client_os.as_deref() {
        client["os"] = json!(os.trim());
    }
    if let Some(agent) = &user_agent {
        client["userAgent"] = json!(agent);
    }
    if pending {
        // A device may retry with the same proof while waiting for an administrator.
        tx.execute("UPDATE auth_pairing_links SET requested_client_json=?1 WHERE id=?2 AND requested_client_json IS NULL",
            params![client.to_string(), id])?;
        tx.commit()?;
        return Ok(Exchange::Pending);
    }

    let sid = Uuid::new_v4().to_string();
    let exp = now + 3_600_000;
    tx.execute(
        "UPDATE auth_pairing_links SET consumed_at=?1 WHERE id=?2",
        params![stamp, id],
    )?;
    tx.execute(
        "INSERT INTO auth_sessions(session_id,subject,scopes,method,proof_key_thumbprint,client_label,client_device_type,
         client_os,client_user_agent,issued_at,expires_at,client_ip_address) VALUES (?1,'cloud-connect',?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
        params![sid, serde_json::to_string(&scopes)?, DPOP, thumbprint,
            label.as_deref().or(form.client_label.as_deref().map(str::trim)), device_type,
            form.client_os.as_deref().map(str::trim), user_agent, stamp, iso(exp)?, ip],
    )?;
    tx.execute(
        "INSERT INTO auth_connect_devices(proof_key_thumbprint,client_json,approved_at) VALUES (?1,?2,?3)
         ON CONFLICT(proof_key_thumbprint) DO UPDATE SET client_json=excluded.client_json",
        params![thumbprint, client.to_string(), stamp],
    )?;
    let token = authority.sign(&json!({
        "v":1,"kind":"session","sid":sid,"sub":"cloud-connect","scopes":scopes,
        "method":DPOP,"jkt":thumbprint,"iat":now,"exp":exp,
    }));
    tx.commit()?;
    Ok(Exchange::Issued(json!({
        "access_token":token,"issued_token_type":ACCESS_TOKEN_TYPE,"token_type":"DPoP",
        "expires_in":(exp-millis())/1000,"scope":scopes.join(" "),
    })))
}
