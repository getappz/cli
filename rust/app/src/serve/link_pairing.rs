//! `/api/peer-link/client-pairing`: the linked side of Node's `PeerClientPairing`. A full-access
//! link may ask for a one-time pairing credential for a client of the environment that links here,
//! or for a link pairing code that environment's client will spend to link another one here.
use super::{Arc, Value, auth::{self, Authority, McpPrincipal}, json};
use axum::{
    Json,
    extract::Request,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};

pub(super) const ROUTE: &str = "/api/peer-link/client-pairing";
/// Long enough for the client to reach the linked environment and redeem it, and no longer.
const CLIENT_PAIRING_TTL: i64 = 3 * 60_000;
const LINK_PAIRING_TTL: i64 = 5 * 60_000;
const CLIENT_LABEL_MAX_LENGTH: usize = 80;
const STANDARD_CLIENT_SCOPES: [&str; 16] = [
    "orchestration:read",
    "orchestration:operate",
    "settings:write",
    "providers:manage",
    "environment:maintain",
    "preview:operate",
    "diagnostics:read",
    "terminal:read",
    "terminal:operate",
    "source-control:write",
    "filesystem:read",
    "filesystem:write",
    "relay:read",
    "access:read",
    "access:write",
    "relay:write",
];

fn answer(status: StatusCode, tag: &str, message: &str) -> Response {
    (status, [(header::CACHE_CONTROL, "no-store")], Json(json!({"_tag":tag,"message":message}))).into_response()
}

fn forbidden(message: &str) -> Response {
    answer(StatusCode::FORBIDDEN, "EnvironmentHttpForbiddenError", message)
}

/// The request as `PeerLinkClientPairingRequest` decodes it.
fn decode(body: &[u8]) -> Option<(Vec<String>, String, Option<String>)> {
    let body: Value = serde_json::from_slice(body).ok()?;
    let scopes = body["scopes"].as_array()?.iter().map(|s| s.as_str().map(str::to_owned)).collect::<Option<_>>()?;
    let label = body["clientLabel"].as_str().filter(|s| !s.is_empty() && s.trim() == *s)?.to_owned();
    let link = match body.get("link") {
        None => None,
        Some(link) => Some(link["access"].as_str().filter(|a| crate::environment_cli::access(a).is_some())?.to_owned()),
    };
    Some((scopes, label, link))
}

/// Node's `PeerClientPairingIssuer.issue`: the credential, or the refusal as a 403's message.
pub(super) fn issue(
    a: &Authority,
    caller: &McpPrincipal,
    scopes: &[String],
    client_label: &str,
    link: Option<&str>,
) -> Result<Value, Result<String, String>> {
    if !crate::environment_cli::enabled(a.dir()) {
        return Err(Ok("Linked environments is off on this machine. Turn it on in Settings → Labs.".into()));
    }
    let policy = crate::policy_cli::installed_policy().map_err(Err)?.map(|(_, document)| document);
    let ceiling = policy.as_ref().and_then(|p| p["limits"]["maxRuntimeMode"].as_str());
    // A full-access link's agents already run as this machine's user and could run
    // `t3 auth pairing create` themselves, so minting here adds no power. Any lower link would
    // gain more than it holds, and so would one an administrator's ceiling holds below full access.
    if !caller.peer_link || caller.runtime_mode_ceiling != "full-access" || ceiling.is_some_and(|c| c != "full-access") {
        return Err(Ok("Only a full-access link may pair a client here.".into()));
    }
    let label = a.client_session_label(&caller.session_id);
    let via = label.strip_prefix("T3 Code · ").or(label.strip_prefix("Appz Studio · ")).unwrap_or(&label);
    if let Some(p) = policy.as_ref().filter(|p| {
        p["limits"]["clients"].as_array().is_some_and(|clients| !clients.iter().any(|c| c == "remote"))
    }) {
        let organization = p["organization"].as_str().unwrap_or("Your organization");
        return Err(Ok(format!(
            "{organization}'s policy does not allow remote clients, so this server cannot create pairing links."
        )));
    }
    let (credential, expires) = match link {
        // A link pairing code, as this machine's own Sharing & access would mint: the full-access
        // caller could mint it by running the CLI here, so no access level is more than it holds.
        Some(access) => {
            let scopes: Vec<String> = crate::environment_cli::access(access)
                .unwrap_or_default()
                .into_iter()
                .map(str::to_owned)
                .collect();
            let subject = format!("mcp-approval:peer-link:{access}");
            auth::issue_code(a.dir(), &scopes, &subject, Some(&format!("Link · via {via}")), LINK_PAIRING_TTL)
        }
        None => {
            // Never more than the client holds where it asked, nor more than a pairing code grants.
            let scopes: Vec<String> = STANDARD_CLIENT_SCOPES
                .iter()
                .filter(|scope| scopes.iter().any(|held| held == *scope))
                .map(|scope| (*scope).to_owned())
                .collect();
            if scopes.is_empty() {
                return Err(Ok("The client holds no access a pairing could carry.".into()));
            }
            let client_label: String = client_label.chars().take(CLIENT_LABEL_MAX_LENGTH).collect();
            let label = format!("{client_label} · via {via}");
            auth::issue_code(a.dir(), &scopes, "one-time-token", Some(&label), CLIENT_PAIRING_TTL)
        }
    }
    .map_err(|cause| Err(cause.to_string()))?;
    Ok(json!({"credential":credential,"expiresAt":expires}))
}

pub(super) async fn handle(authority: Arc<Authority>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    // Node's API routes read up to 1 MiB and answer an empty 413 past it.
    let Ok(body) = axum::body::to_bytes(body, 1024 * 1024).await else {
        return (StatusCode::PAYLOAD_TOO_LARGE, [(header::CACHE_CONTROL, "no-store")]).into_response();
    };
    // As Node's HttpApi, which decodes the payload before the handler sees the request: an empty 400.
    let Some((scopes, client_label, link)) = decode(&body) else {
        return (StatusCode::BAD_REQUEST, [(header::CACHE_CONTROL, "no-store")]).into_response();
    };
    // A browser never holds a link's token; refuse one before reading credentials, as `/mcp` does.
    if parts.headers.contains_key(header::ORIGIN) {
        return forbidden("This route does not accept browser requests.");
    }
    let token = parts
        .headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split_once(' '))
        .filter(|(scheme, token)| scheme.eq_ignore_ascii_case("Bearer") && !token.trim().is_empty())
        .map(|(_, token)| token.trim().to_owned());
    tokio::task::spawn_blocking(move || {
        let unauthorized = || {
            answer(StatusCode::UNAUTHORIZED, "EnvironmentHttpUnauthorizedError", "Only a linked environment's session is accepted here.")
        };
        let caller = match token.map(|token| authority.link_principal(&token)) {
            Some(Ok(caller)) => caller,
            // As Node: a store that could not be read is this server's failure, not the caller's.
            Some(Err(cause))
                if cause
                    .downcast_ref::<rusqlite::Error>()
                    .is_some_and(|e| !matches!(e, rusqlite::Error::QueryReturnedNoRows)) =>
            {
                return answer(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "EnvironmentHttpInternalServerError",
                    "The session could not be checked.",
                );
            }
            _ => return unauthorized(),
        };
        match issue(&authority, &caller, &scopes, &client_label, link.as_deref()) {
            Ok(issued) => ([(header::CACHE_CONTROL, "no-store")], Json(issued)).into_response(),
            Err(Ok(refusal)) => forbidden(&refusal),
            Err(Err(cause)) => {
                eprintln!("Could not mint a client pairing for a linked environment: {cause}");
                answer(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "EnvironmentHttpInternalServerError",
                    "The pairing could not be created.",
                )
            }
        }
    })
    .await
    .unwrap_or_else(|_| answer(StatusCode::INTERNAL_SERVER_ERROR, "EnvironmentHttpInternalServerError", "The pairing could not be created."))
}

#[cfg(test)]
mod tests;
