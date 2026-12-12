//! `peerLinks.pairClient` and `peerLinks.pairLink`: a client of this environment asks it for a
//! one-time pairing credential from an environment it links to, as Node's `PeerClientPairing`
//! does. The linked environment mints it at `/api/peer-link/client-pairing`.
use super::{answering_origin, current_ms, enabled, iso, probe_timeout, rpc, secret_file};
use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::{io::Read, path::Path};
use url::Url;

const ROUTE: &str = "/api/peer-link/client-pairing";

fn error(reason: &str, message: impl Into<String>) -> Value {
    json!({"_tag":"PeerLinkError","reason":reason,"message":message.into()})
}

fn storage(cause: &dyn std::fmt::Display) -> Value {
    eprintln!("Peer link storage failed: {cause}");
    error("storage", "Linked environments could not be read or saved here. The server log has details.")
}

struct Peer {
    label: String,
    origin: String,
    token: String,
    capabilities: Value,
}

/// Node's `PeerLinks.resolve`: the address that still answers as this peer, and the link's token.
fn resolve(dir: &Path, id: &str, label: &str, urls: &[String], secret: &str) -> Option<Peer> {
    let token = std::fs::read_to_string(secret_file(dir, secret).ok()?).ok()?;
    let (origin, peer) = answering_origin(urls, id, |_| true)?;
    let capabilities = peer["capabilities"].clone();
    if capabilities["mcpModeLimitHeader"] != true || capabilities["linkFence"] != true {
        return None;
    }
    let label = match peer["label"].as_str().filter(|answered| *answered != label) {
        Some(answered) => {
            if let Ok(db) = rpc::open(dir) {
                let _ = db.execute(
                    "UPDATE peer_environment_links SET label=?1 WHERE environment_id=?2",
                    params![answered, id],
                );
            }
            answered.to_owned()
        }
        None => label.to_owned(),
    };
    Some(Peer { label, origin, token: token.trim().to_owned(), capabilities })
}

/// The credential the linked environment answered with, re-encoded as `PeerLinkClientPairingCredential`.
fn credential(body: &Value) -> Option<(String, String)> {
    let credential = body["credential"].as_str().filter(|s| !s.is_empty() && s.trim() == *s)?;
    let expires = DateTime::parse_from_rfc3339(body["expiresAt"].as_str()?).ok()?;
    let expires = expires.with_timezone(&Utc).to_rfc3339_opts(SecondsFormat::Millis, true);
    Some((credential.to_owned(), expires))
}

enum Answer {
    Issued(String, String),
    Unreachable,
    Refused,
}

fn post(peer: &Peer, request: &Value) -> Answer {
    let Ok(mut url) = Url::parse(&peer.origin) else {
        return Answer::Unreachable;
    };
    url.set_path(ROUTE);
    let reply = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(probe_timeout(&peer.origin))
        .build()
        .post(url.as_str())
        .set("Authorization", &format!("Bearer {}", peer.token))
        .set("Content-Type", "application/json")
        .send_bytes(&serde_json::to_vec(request).unwrap_or_default());
    // No cause is logged or returned: a response this version cannot read may hold the credential.
    match reply {
        Ok(response) if response.status() == 200 => {
            let mut body = Vec::new();
            if response.into_reader().take(64 * 1024).read_to_end(&mut body).is_err() {
                return Answer::Unreachable;
            }
            match serde_json::from_slice(&body).ok().as_ref().and_then(credential) {
                Some((credential, expires)) => Answer::Issued(credential, expires),
                None => Answer::Refused,
            }
        }
        Ok(_) | Err(ureq::Error::Status(..)) => Answer::Refused,
        Err(ureq::Error::Transport(_)) => Answer::Unreachable,
    }
}

/// Node's `PeerClientPairing.ask`, in its order: the link must be on, known and unexpired before
/// its access, reachability and the peer's version are weighed.
fn ask(dir: &Path, id: &str, client_label: &str, request: impl FnOnce(&str) -> Value) -> Result<Value, Value> {
    if !enabled(dir) {
        return Err(error("disabled", "Linked environments is off on this machine. Turn it on in Settings → Labs."));
    }
    let db = rpc::open(dir).map_err(|e| storage(&e))?;
    let row: Option<(String, String, String, String, String)> = db
        .query_row(
            "SELECT label,urls_json,access,CASE fenced WHEN 1 THEN expires_at ELSE linked_at END,secret_name
             FROM peer_environment_links WHERE environment_id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()
        .map_err(|e| storage(&e))?;
    drop(db);
    let Some((label, urls, access, expires, secret)) = row else {
        return Err(error("unknown_link", "This environment is no longer linked to that one."));
    };
    if expires <= iso(current_ms()).map_err(|e| storage(&e))? {
        return Err(error(
            "expired",
            format!("The link to {label} expired. Link it again with a new pairing code from {label}."),
        ));
    }
    let urls: Vec<String> = serde_json::from_str(&urls).map_err(|e| storage(&e))?;
    let unsupported = |reason: &str, name: &str| {
        Ok(json!({"type":"unsupported","environmentId":id,"label":name,"urls":urls,"reason":reason}))
    };
    // The linked environment refuses this too; asking would only spend a round trip.
    if access != "full-access" {
        return unsupported("link_access", &label);
    }
    let Some(peer) = resolve(dir, id, &label, &urls, &secret) else {
        return unsupported("unreachable", &label);
    };
    let request = request(client_label);
    if peer.capabilities["linkClientPairing"] != true
        // One from before this would read the request as a client's and pair the client instead.
        || (request.get("link").is_some() && peer.capabilities["linkPairingForLink"] != true)
    {
        return unsupported("version", &peer.label);
    }
    match post(&peer, &request) {
        Answer::Issued(credential, expires_at) => Ok(json!({
            "type":"credential","environmentId":id,"label":peer.label,"urls":urls,
            "credential":credential,"expiresAt":expires_at,
        })),
        Answer::Unreachable => unsupported("unreachable", &peer.label),
        Answer::Refused => unsupported("refused", &peer.label),
    }
}

fn environment_id(input: &Value) -> Option<&str> {
    input["environmentId"].as_str().filter(|s| !s.is_empty() && s.trim() == *s)
}

/// `peerLinks.pairClient`. `scopes` are the asking client's; the credential never carries more.
/// `None` is an input Node's schema would refuse before the call.
pub(crate) fn pair_client(dir: &Path, input: &Value, scopes: &[String], client_label: &str) -> rpc::Reply {
    let id = environment_id(input)?;
    Some(ask(dir, id, client_label, |label| json!({"scopes":scopes,"clientLabel":label})))
}

/// The access a `peerLinks.pairLink` asks for, which the caller must hold.
pub(crate) fn link_access(input: &Value) -> Option<&str> {
    input["access"].as_str().filter(|access| super::access(access).is_some())
}

/// `peerLinks.pairLink`: a link pairing code from the linked environment, at `access`.
pub(crate) fn pair_link(dir: &Path, input: &Value, client_label: &str) -> rpc::Reply {
    let (id, access) = (environment_id(input)?, link_access(input)?);
    Some(ask(dir, id, client_label, |label| {
        json!({"scopes":[],"clientLabel":label,"link":{"access":access}})
    }))
}

#[cfg(test)]
mod tests;
