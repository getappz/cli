use super::*;
use std::{
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    sync::{Arc, Mutex},
};

const SECRET: &str = "peer-link-00000000000000000000000000000002";

fn client() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    crate::serve::bootstrap(dir.path()).unwrap();
    std::fs::write(dir.path().join("settings.json"), r#"{"linkedEnvironmentsEnabled":true}"#).unwrap();
    dir
}

fn link(dir: &Path, origin: &str, access: &str, expires_in_ms: i64) {
    std::fs::create_dir_all(dir.join("secrets")).unwrap();
    std::fs::write(dir.join("secrets").join(format!("{SECRET}.bin")), "link-token").unwrap();
    let now = iso(current_ms()).unwrap();
    rusqlite::Connection::open(dir.join("statev2.sqlite"))
        .unwrap()
        .execute(
            "INSERT INTO peer_environment_links(environment_id,secret_name,label,urls_json,access,linked_at,expires_at,last_reached_at,last_error,fenced)
             VALUES('peer',?1,'Old name',?2,?3,?4,?5,NULL,NULL,1)",
            params![SECRET, json!([origin]).to_string(), access, now, iso(current_ms() + expires_in_ms).unwrap()],
        )
        .unwrap();
}

type Seen = Arc<Mutex<Vec<(String, String, Value)>>>;

/// A peer answering as `peer`; every other request's target, bearer token and body are recorded.
fn peer(capabilities: Value, status: &'static str, body: Value) -> (String, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let seen = Seen::default();
    let record = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let (mut target, mut token, mut length) = (String::new(), String::new(), 0);
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|n| n > 0) && line != "\r\n" {
                let lower = line.to_ascii_lowercase();
                if target.is_empty() {
                    target = line.split(' ').nth(1).unwrap_or_default().to_owned();
                } else if let Some(value) = lower.strip_prefix("authorization: bearer ") {
                    token = line[line.len() - value.len()..].trim().to_owned();
                } else if let Some(value) = lower.strip_prefix("content-length: ") {
                    length = value.trim().parse().unwrap_or(0);
                }
                line.clear();
            }
            let mut request = vec![0; length];
            let _ = std::io::Read::read_exact(&mut reader, &mut request);
            let (status, body) = if target == "/.well-known/t3/environment" {
                ("200 OK", json!({"environmentId":"peer","label":"Peer","capabilities":capabilities}))
            } else {
                record.lock().unwrap().push((target, token, serde_json::from_slice(&request).unwrap_or(Value::Null)));
                (status, body.clone())
            };
            let body = body.to_string();
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (origin, seen)
}

fn current() -> Value {
    json!({"linkFence":true,"mcpModeLimitHeader":true,"linkClientPairing":true,"linkPairingForLink":true})
}

fn issued() -> Value {
    json!({"credential":"PAIRCODE","expiresAt":"2030-01-01T00:00:00Z"})
}

fn ask_client(dir: &Path) -> Result<Value, Value> {
    pair_client(dir, &json!({"environmentId":"peer"}), &["orchestration:read".into()], "Laptop").unwrap()
}

fn unsupported(origin: &str, label: &str, reason: &str) -> Value {
    json!({"type":"unsupported","environmentId":"peer","label":label,"urls":[origin],"reason":reason})
}

#[test]
fn a_pairing_is_refused_while_off_unlinked_or_expired_in_node_order() {
    let dir = client();
    assert_eq!(
        ask_client(dir.path()).unwrap_err(),
        json!({"_tag":"PeerLinkError","reason":"unknown_link","message":"This environment is no longer linked to that one."})
    );
    link(dir.path(), "http://127.0.0.1:1", "full-access", -1000);
    assert_eq!(
        ask_client(dir.path()).unwrap_err()["reason"],
        "expired",
    );
    std::fs::write(dir.path().join("settings.json"), r#"{"linkedEnvironmentsEnabled":false}"#).unwrap();
    assert_eq!(ask_client(dir.path()).unwrap_err()["reason"], "disabled");
}

#[test]
fn a_link_below_full_access_is_not_asked_and_a_silent_one_is_unreachable() {
    let dir = client();
    let (origin, seen) = peer(current(), "200 OK", issued());
    link(dir.path(), &origin, "auto", 60_000);
    assert_eq!(ask_client(dir.path()).unwrap(), unsupported(&origin, "Old name", "link_access"));
    assert!(seen.lock().unwrap().is_empty());

    let dir = client();
    link(dir.path(), "http://127.0.0.1:1", "full-access", 60_000);
    assert_eq!(
        ask_client(dir.path()).unwrap(),
        unsupported("http://127.0.0.1:1", "Old name", "unreachable")
    );
}

#[test]
fn a_full_access_link_gets_the_client_a_credential_with_the_clients_scopes() {
    let dir = client();
    let (origin, seen) = peer(current(), "200 OK", issued());
    link(dir.path(), &origin, "full-access", 60_000);
    assert_eq!(
        ask_client(dir.path()).unwrap(),
        json!({"type":"credential","environmentId":"peer","label":"Peer","urls":[origin],
            "credential":"PAIRCODE","expiresAt":"2030-01-01T00:00:00.000Z"})
    );
    assert_eq!(
        *seen.lock().unwrap(),
        [(ROUTE.to_owned(), "link-token".to_owned(), json!({"scopes":["orchestration:read"],"clientLabel":"Laptop"}))]
    );
}

#[test]
fn a_link_pairing_asks_for_a_code_at_the_access_the_new_link_gets() {
    let dir = client();
    let (origin, seen) = peer(current(), "200 OK", issued());
    link(dir.path(), &origin, "full-access", 60_000);
    let reply = pair_link(dir.path(), &json!({"environmentId":"peer","access":"read-only"}), "Laptop");
    assert_eq!(reply.unwrap().unwrap()["credential"], "PAIRCODE");
    assert_eq!(
        seen.lock().unwrap()[0].2,
        json!({"scopes":[],"clientLabel":"Laptop","link":{"access":"read-only"}})
    );
    assert!(pair_link(dir.path(), &json!({"environmentId":"peer","access":"root"}), "Laptop").is_none());
}

#[test]
fn an_older_peer_is_a_version_gap_and_a_refusal_is_refused() {
    let dir = client();
    let old = json!({"linkFence":true,"mcpModeLimitHeader":true,"linkClientPairing":true});
    let (origin, seen) = peer(old, "200 OK", issued());
    link(dir.path(), &origin, "full-access", 60_000);
    let reply = pair_link(dir.path(), &json!({"environmentId":"peer","access":"auto"}), "Laptop");
    assert_eq!(reply.unwrap().unwrap(), unsupported(&origin, "Peer", "version"));
    assert!(seen.lock().unwrap().is_empty());

    let dir = client();
    let (origin, _) = peer(current(), "403 Forbidden", json!({"_tag":"PeerClientPairingRefused"}));
    link(dir.path(), &origin, "full-access", 60_000);
    assert_eq!(ask_client(dir.path()).unwrap(), unsupported(&origin, "Peer", "refused"));
}
