use super::*;

const LEVELS: [&str; 5] = [
    "read-only",
    "approval-required",
    "auto-accept-edits",
    "auto",
    "full-access",
];

pub(super) fn error(code: &str, description: &str) -> Outcome {
    (
        StatusCode::BAD_REQUEST,
        Some(json!({"error":code,"error_description":description})),
    )
}

fn redirect_url(value: &str) -> Option<Url> {
    if value.encode_utf16().count() > 512 || value.contains('#') {
        return None;
    }
    let url = Url::parse(value).ok()?;
    let allowed = url.scheme() == "https"
        || url.scheme() == "http"
            && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    (allowed && url.host().is_some() && url.username().is_empty() && url.password().is_none())
        .then_some(url)
}

pub(super) fn register(a: &Authority, input: &Value) -> super::super::Result<Outcome> {
    let Some(uris) = input["redirect_uris"]
        .as_array()
        .filter(|uris| (1..=10).contains(&uris.len()))
    else {
        return Ok(error(
            "invalid_redirect_uri",
            "Register between 1 and 10 redirect URIs.",
        ));
    };
    if !uris
        .iter()
        .all(|uri| uri.as_str().and_then(redirect_url).is_some())
    {
        return Ok(error(
            "invalid_redirect_uri",
            "Redirect URIs must be https, or http on localhost, 127.0.0.1 or [::1].",
        ));
    }
    let name = input["client_name"].as_str().unwrap_or_default().trim();
    let name = if name.is_empty() { "MCP client" } else { name };
    let name = String::from_utf16_lossy(&name.encode_utf16().take(100).collect::<Vec<_>>());
    let id = a.sign(&json!({"kind":"browser-client","origin":a.origin,"name":name,"uris":uris}));
    if id.len() > 10_240 {
        return Ok(error(
            "invalid_redirect_uri",
            "Redirect URIs are too long to fit in an authorization request.",
        ));
    }
    Ok((
        StatusCode::CREATED,
        Some(
            json!({"client_id":id,"client_name":name,"redirect_uris":uris,
        "grant_types":["authorization_code"],"response_types":["code"],"token_endpoint_auth_method":"none"}),
        ),
    ))
}

pub(super) fn same_resource(a: &Authority, input: &Value) -> bool {
    input.get("resource").is_none_or(|value| {
        value
            .as_str()
            .filter(|value| !value.contains('#'))
            .and_then(|value| Url::parse(value).ok())
            .is_some_and(|url| {
                url.origin().ascii_serialization() == a.origin
                    && url.path().trim_end_matches('/') == "/mcp"
            })
    })
}

struct Authorization<'a> {
    client: &'a str,
    name: String,
    redirect: Url,
    redirect_uri: &'a str,
    challenge: &'a str,
    state: Option<&'a str>,
}

fn callback(a: &Authority, mut url: Url, state: Option<&str>, fields: &[(&str, &str)]) -> String {
    let mut fields = fields.to_vec();
    fields.extend(state.map(|state| ("state", state)));
    fields.push(("iss", &a.origin));
    let original = url.query_pairs().into_owned().collect::<Vec<_>>();
    let mut query = url.query_pairs_mut();
    query.clear().extend_pairs(
        original
            .iter()
            .filter(|(key, _)| !fields.iter().any(|(name, _)| key == name)),
    );
    query.extend_pairs(fields);
    drop(query);
    url.into()
}

enum Invalid {
    Client,
    Redirect(String),
}

fn validate<'a>(a: &Authority, input: &'a Value) -> Result<Authorization<'a>, Invalid> {
    let client = input["client_id"].as_str().ok_or(Invalid::Client)?;
    let value = a
        .oauth_client(client, "browser-client")
        .map_err(|_| Invalid::Client)?;
    let redirect_uri = input["redirect_uri"].as_str().ok_or(Invalid::Client)?;
    let redirect = redirect_url(redirect_uri).ok_or(Invalid::Client)?;
    let matches = value["uris"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|uri| uri.as_str().and_then(redirect_url))
        .any(|registered| {
            registered == redirect
                || registered.scheme() == "http"
                    && redirect.scheme() == "http"
                    && registered.host() == redirect.host()
                    && registered.path() == redirect.path()
                    && registered.query() == redirect.query()
        });
    if !matches {
        return Err(Invalid::Client);
    }
    let state = input["state"].as_str();
    let failure = |code, description| {
        Invalid::Redirect(callback(
            a,
            redirect.clone(),
            state,
            &[("error", code), ("error_description", description)],
        ))
    };
    if input["response_type"] != "code" {
        return Err(failure(
            "unsupported_response_type",
            "Only response_type=code is supported.",
        ));
    }
    let challenge = input["code_challenge"].as_str().unwrap_or_default();
    if input["code_challenge_method"] != "S256"
        || challenge.len() != 43
        || !challenge
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
    {
        return Err(failure(
            "invalid_request",
            "PKCE with code_challenge_method=S256 is required.",
        ));
    }
    if !same_resource(a, input) {
        return Err(failure(
            "invalid_target",
            &format!("This server only issues tokens for {}/mcp.", a.origin),
        ));
    }
    Ok(Authorization {
        client,
        name: value["name"].as_str().ok_or(Invalid::Client)?.into(),
        redirect,
        redirect_uri,
        challenge,
        state,
    })
}

pub(super) fn authorize(a: &Authority, query: &str) -> Response {
    let headers = [
        (header::CACHE_CONTROL, "no-store"),
        (header::REFERRER_POLICY, "no-referrer"),
    ];
    let input: serde_json::Map<String, Value> = url::form_urlencoded::parse(query.as_bytes())
        .map(|(key, value)| (key.into_owned(), Value::String(value.into_owned())))
        .collect();
    let location = match validate(a, &input.into()) {
        Ok(_) => format!("/connect-agent?{query}"),
        Err(Invalid::Redirect(location)) => location,
        Err(Invalid::Client) => {
            return (
                StatusCode::BAD_REQUEST,
                headers,
                [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                "<!doctype html><title>MCP sign-in</title>Invalid MCP authorization request.",
            )
                .into_response();
        }
    };
    (StatusCode::FOUND, headers, [(header::LOCATION, location)]).into_response()
}

pub(super) fn approval(
    a: &Authority,
    path: &str,
    input: &Value,
    token: Option<&str>,
) -> super::super::Result<Outcome> {
    let details = path == "/oauth/mcp/approval";
    let request = if details {
        input
    } else {
        &input["authorization"]
    };
    let auth = match validate(a, request) {
        Ok(auth) => auth,
        Err(Invalid::Redirect(location)) => {
            return Ok((StatusCode::OK, Some(json!({"redirectTo":location}))));
        }
        Err(Invalid::Client) => {
            return Ok((
                StatusCode::BAD_REQUEST,
                Some(json!({"message":"Invalid MCP authorization request."})),
            ));
        }
    };
    let decision = &input["decision"];
    if !details && decision["_tag"] == "deny" {
        return Ok((
            StatusCode::OK,
            Some(
                json!({"redirectTo":callback(a, auth.redirect, auth.state, &[("error","access_denied")])}),
            ),
        ));
    }
    let mut db = Connection::open_with_flags(
        a.dir().join("statev2.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
    )?;
    db.busy_timeout(Duration::from_secs(3))?;
    let revoked = revocations(&db)?;
    let approver = token
        .and_then(|token| a.session(token).ok())
        .filter(|session| {
            holds(
                &session["permissions"],
                &["access:write", "orchestration:read"],
            )
        });
    let policy = crate::policy_cli::installed_policy()?;
    let ceiling = policy.as_ref().and_then(|(_, document)| {
        document
            .pointer("/limits/maxRuntimeMode")
            .and_then(Value::as_str)
    });
    let permits = |level: &str| {
        ceiling.is_none_or(|ceiling| {
            LEVELS.iter().position(|mode| *mode == level)
                <= LEVELS.iter().position(|mode| *mode == ceiling)
        })
    };
    let binding = approver.as_ref().map(|session| {
        json!({
            "kind":"mcp-browser-csrf","origin":a.origin,
            "binding":B64.encode(Sha256::digest(
                json!([session["sessionId"],auth.client,auth.redirect_uri,auth.challenge]).to_string().as_bytes()
            ))
        })
    });
    if details {
        let issuer = Url::parse(&a.origin)?;
        let mut body = json!({"clientName":auth.name,"redirectHost":host(&auth.redirect),"environmentHost":host(&issuer)});
        if let Some((_, document)) = &policy
            && let Some(ceiling) = ceiling
        {
            body["runtimeModeCeiling"] =
                json!({"organization":document["organization"],"maxRuntimeMode":ceiling});
        }
        if let (Some(session), Some(binding)) = (approver, binding) {
            body["csrfToken"] = a.sign(&binding).into();
            body["oneClickAccess"] = json!(
                LEVELS
                    .into_iter()
                    .filter(|level| permits(level)
                        && holds(&session["permissions"], &access(level).unwrap()))
                    .collect::<Vec<_>>()
            );
        }
        return Ok((StatusCode::OK, Some(body)));
    }
    let level = field(decision, "access")?;
    let grants = access(level).ok_or("Invalid access.")?;
    if !permits(level) {
        return Ok((
            StatusCode::BAD_REQUEST,
            Some(
                json!({"message":"The requested access exceeds this environment's runtime policy."}),
            ),
        ));
    }
    let valid = decision["csrfToken"]
        .as_str()
        .and_then(|token| a.oauth_client(token, "mcp-browser-csrf").ok())
        .zip(binding)
        .is_some_and(|(actual, expected)| actual == expected);
    let pairing = decision["_tag"] == "pairing-code";
    if !pairing
        && (decision["_tag"] != "browser-session"
            || !valid
            || !approver.is_some_and(|session| holds(&session["permissions"], &grants)))
    {
        return Ok((
            StatusCode::BAD_REQUEST,
            Some(
                json!({"message":"Your session cannot approve this request. Enter a pairing code instead."}),
            ),
        ));
    }
    let mut pending = CODES.lock().map_err(|_| "MCP sign-in unavailable.")?;
    let now = Instant::now();
    pending.retain(|_, entry| entry.expires > now);
    if pending.len() >= 1024 {
        return Err("Too many pending approvals.".into());
    }
    let code = random(32)?;
    let revoked = if pairing {
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let revoked = revocations(&tx)?;
        let credential = field(decision, "code")?.trim().to_ascii_uppercase();
        let prefix = match level {
            "read-only" => "READ-",
            "approval-required" => "SUPERVISED-",
            "auto-accept-edits" => "EDITS-",
            "auto" => "AUTO-",
            "full-access" => "FULL-",
            _ => return Err("Invalid access.".into()),
        };
        let credential = if credential.starts_with(prefix) {
            credential
        } else {
            credential.replace([' ', '-'], "")
        };
        if !super::consume_pairing(&tx, &credential, &format!("mcp-approval:{level}"), &grants)? {
            return Ok((
                StatusCode::BAD_REQUEST,
                Some(json!({"message":"The pairing code could not approve this request."})),
            ));
        }
        tx.commit()?;
        revoked
    } else {
        revoked
    };
    pending.insert(
        code.clone(),
        Decision {
            client: auth.client.into(),
            origin: a.origin.clone(),
            redirect: auth.redirect_uri.into(),
            peer: false,
            name: auth.name,
            level: level.into(),
            challenge: auth.challenge.into(),
            expires: now + Duration::from_secs(60),
            revocations: revoked,
        },
    );
    Ok((
        StatusCode::OK,
        Some(json!({"redirectTo":callback(a, auth.redirect, auth.state, &[("code", &code)])})),
    ))
}

fn holds(permissions: &Value, scopes: &[&str]) -> bool {
    permissions
        .as_array()
        .is_some_and(|held| scopes.iter().all(|scope| held.contains(&json!(scope))))
}

fn host(url: &Url) -> &str {
    &url[url::Position::BeforeHost..url::Position::AfterPort]
}
