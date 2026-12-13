use super::*;
use std::{io::Write, net::TcpListener, sync::Mutex};

const SECRET: &str = "peer-link-00000000000000000000000000000001";

fn client() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    crate::serve::bootstrap(dir.path()).unwrap();
    std::fs::write(dir.path().join("settings.json"), r#"{"linkedEnvironmentsEnabled":true}"#).unwrap();
    dir
}

fn db(dir: &Path) -> rusqlite::Connection {
    rusqlite::Connection::open(dir.join("statev2.sqlite")).unwrap()
}

fn link(dir: &Path, origin: &str, expires_in_ms: i64) {
    std::fs::create_dir_all(dir.join("secrets")).unwrap();
    std::fs::write(dir.join("secrets").join(format!("{SECRET}.bin")), "link-token").unwrap();
    let now = iso(current_ms()).unwrap();
    db(dir)
        .execute(
            "INSERT INTO peer_environment_links(environment_id,secret_name,label,urls_json,access,linked_at,expires_at,last_reached_at,last_error,fenced)
             VALUES('peer',?1,'Old name',?2,'read-only',?3,?4,NULL,NULL,1)",
            params![SECRET, json!([origin]).to_string(), now, iso(current_ms() + expires_in_ms).unwrap()],
        )
        .unwrap();
}

fn column(dir: &Path, column: &str) -> Option<String> {
    db(dir)
        .query_row(&format!("SELECT {column} FROM peer_environment_links"), [], |r| r.get(0))
        .unwrap()
}

fn http(status: &str, headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}",
        body.len()
    )
}

fn capabilities(thread_stream: bool) -> Value {
    json!({"linkFence":true,"mcpModeLimitHeader":true,"linkThreadStream":thread_stream})
}

type Seen = Arc<Mutex<Vec<(String, String)>>>;

/// A peer answering as `peer`; `reply` gets the target and bearer token of every other request.
fn peer(capabilities: Value, reply: impl Fn(&str, &str) -> String + Send + 'static) -> (String, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let seen = Seen::default();
    let record = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut head = Vec::new();
            let mut chunk = [0; 1024];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                match Read::read(&mut stream, &mut chunk) {
                    Ok(read) if read > 0 => head.extend_from_slice(&chunk[..read]),
                    _ => break,
                }
            }
            let head = String::from_utf8_lossy(&head).into_owned();
            let target = head.split(' ').nth(1).unwrap_or_default().to_owned();
            let token = head
                .lines()
                .find_map(|line| line.strip_prefix("authorization: Bearer ").or(line.strip_prefix("Authorization: Bearer ")))
                .unwrap_or_default()
                .to_owned();
            let answer = if target == "/.well-known/t3/environment" {
                http("200 OK", "", &json!({"environmentId":"peer","label":"Peer","capabilities":capabilities}).to_string())
            } else {
                record.lock().unwrap().push((target.clone(), token.clone()));
                reply(&target, &token)
            };
            let _ = stream.write_all(answer.as_bytes());
        }
    });
    (origin, seen)
}

fn input(extra: Value) -> Value {
    let mut input = json!({"environmentId":"peer","threadId":"thread"});
    input.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    input
}

fn history_error(dir: &Path) -> Value {
    history(dir, &input(json!({"cursor":"c"}))).unwrap().unwrap_err()
}

fn error(reason: &str, label: Option<&str>, message: &str) -> Value {
    json!({"_tag":"PeerLinkThreadReadError","reason":reason,"label":label,"message":message})
}

#[test]
fn a_read_is_refused_without_a_link_or_while_linked_environments_is_off() {
    let dir = client();
    assert_eq!(
        history_error(dir.path()),
        error("unknown_link", None, "This environment is no longer linked to the one this thread is on.")
    );
    std::fs::write(dir.path().join("settings.json"), r#"{"linkedEnvironmentsEnabled":false}"#).unwrap();
    assert_eq!(
        history_error(dir.path()),
        error("disabled", None, "Linked environments is off on this machine. Turn it on in Settings → Labs.")
    );
}

#[test]
fn an_expired_link_or_a_peer_that_does_not_answer_is_named_by_the_link() {
    let dir = client();
    link(dir.path(), "http://127.0.0.1:1", -1000);
    assert_eq!(
        history_error(dir.path()),
        error("expired", Some("Old name"), "The link to Old name expired. Link it again with a new pairing code from Old name.")
    );
    db(dir.path()).execute("UPDATE peer_environment_links SET expires_at='9999-01-01T00:00:00.000Z'", []).unwrap();
    assert_eq!(
        history_error(dir.path()),
        error("unreachable", Some("Old name"), "Old name did not answer at http://127.0.0.1:1.")
    );
}

#[test]
fn a_peer_that_does_not_share_its_threads_is_incompatible() {
    let dir = client();
    let (origin, seen) = peer(capabilities(false), |_, _| unreachable!());
    link(dir.path(), &origin, 86_400_000);
    let message = "Peer runs a T3 Code version that does not share its threads over a link. Update it to read its threads from here.";
    assert_eq!(history_error(dir.path()), error("incompatible", Some("Peer"), message));
    assert!(seen.lock().unwrap().is_empty());
    // The link takes the label the peer answers with.
    assert_eq!(column(dir.path(), "label").as_deref(), Some("Peer"));

    let (origin, _) = peer(json!({"linkThreadStream":true}), |_, _| unreachable!());
    db(dir.path()).execute("UPDATE peer_environment_links SET urls_json=?1", [json!([origin]).to_string()]).unwrap();
    assert_eq!(
        history_error(dir.path()),
        error("incompatible", Some("Peer"), "Peer runs a T3 Code version that cannot keep a linked agent's limits. Update it, then link again.")
    );
}

#[test]
fn a_refusal_is_the_status_it_names_and_is_recorded_unless_the_thread_is_gone() {
    let dir = client();
    let (origin, _) = peer(capabilities(true), |target, _| {
        let (status, code) = match target.split_once("cursor=").unwrap().1 {
            "gone" => ("404 Not Found", "thread_not_found"),
            "old" => ("404 Not Found", "not_found"),
            "off" => ("403 Forbidden", "linked_environments_off"),
            "revoked" => ("401 Unauthorized", "unauthorized"),
            _ => ("500 Internal Server Error", "thread_read_failed"),
        };
        http(status, "", &json!({"error":code}).to_string())
    });
    link(dir.path(), &origin, 86_400_000);
    let read = |cursor: &str| history(dir.path(), &input(json!({"cursor":cursor}))).unwrap().unwrap_err();

    assert_eq!(read("gone"), error("thread_not_found", Some("Peer"), "That thread is no longer on Peer."));
    // A missing thread is still an answer, so Node records the peer as reached.
    assert_eq!(column(dir.path(), "last_error"), None);
    assert!(column(dir.path(), "last_reached_at").is_some());

    let off = "Peer has Linked environments turned off. Turn it on in its Settings → Labs.";
    assert_eq!(read("off"), error("rejected", Some("Peer"), off));
    assert_eq!(column(dir.path(), "last_error").as_deref(), Some(off));
    let revoked = "Peer refused the read. Its link may have been revoked there; link it again.";
    assert_eq!(read("revoked"), error("rejected", Some("Peer"), revoked));
    assert_eq!(read("old")["reason"], "incompatible");
    assert_eq!(read("boom"), error("unreachable", Some("Peer"), "Peer did not answer."));
}

#[test]
fn history_and_items_are_read_with_the_links_token_and_renew_its_expiry() {
    let dir = client();
    let renewed = "2099-01-01T00:00:00.000Z";
    let (origin, seen) = peer(capabilities(true), move |target, _| {
        let body = if target.starts_with("/api/links/thread/item") { r#"{"item":{"id":"i"}}"# } else { r#"{"turns":[]}"# };
        http("200 OK", &format!("t3-link-expires-at: {renewed}\r\n"), body)
    });
    link(dir.path(), &origin, 86_400_000);

    assert_eq!(history(dir.path(), &input(json!({"cursor":"a b"}))), Some(Ok(json!({"turns":[]}))));
    assert_eq!(
        item(dir.path(), &input(json!({"itemId":"i","revision":"7"}))),
        Some(Ok(json!({"item":{"id":"i"}})))
    );
    assert_eq!(
        *seen.lock().unwrap(),
        [
            ("/api/links/thread/history?thread=thread&cursor=a+b".to_owned(), "link-token".to_owned()),
            ("/api/links/thread/item?thread=thread&item=i".to_owned(), "link-token".to_owned()),
        ]
    );
    assert_eq!(column(dir.path(), "expires_at").as_deref(), Some(renewed));
    assert!(column(dir.path(), "last_reached_at").is_some());
    assert_eq!(column(dir.path(), "last_error"), None);
    // A later expiry is never pulled back in.
    record_expiry(dir.path(), "peer", "2030-01-01T00:00:00.000Z");
    assert_eq!(column(dir.path(), "expires_at").as_deref(), Some(renewed));
}

#[test]
fn inputs_node_would_refuse_are_not_read() {
    let dir = client();
    assert!(history(dir.path(), &input(json!({"cursor":" "}))).is_none());
    assert!(item(dir.path(), &input(json!({}))).is_none());
    assert!(item(dir.path(), &input(json!({"itemId":"i","revision":1}))).is_none());
    assert!(!subscribable(&json!({"environmentId":"peer","threadId":""})));
}

fn events(dir: &Path, cancelled: Arc<AtomicBool>) -> mpsc::Receiver<Event> {
    let (tx, rx) = mpsc::channel();
    subscribe(dir, &input(json!({})), cancelled, move |event| tx.send(event).is_ok());
    rx
}

fn next(rx: &mpsc::Receiver<Event>) -> Event {
    rx.recv_timeout(Duration::from_secs(10)).unwrap()
}

#[test]
fn a_stream_passes_items_on_and_ends_with_unreachable_when_the_peer_closes() {
    let dir = client();
    let body = [
        ": ping\n\n",
        "data: {\"kind\":\"snapshot\",\"n\":1}\n\n",
        "data: not json\n\n",
        "data: {\"kind\":\"unknown-event\"}\n\n",
        "data: {\"kind\":\"event\",\ndata: \"n\":2}\n\n",
    ]
    .concat();
    let (origin, seen) = peer(capabilities(true), move |_, _| {
        format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nt3-link-expires-at: 2099-01-01T00:00:00.000Z\r\nConnection: close\r\n\r\n{body}")
    });
    link(dir.path(), &origin, 86_400_000);
    let rx = events(dir.path(), Arc::default());

    assert!(matches!(next(&rx), Event::Item(item) if item == json!({"kind":"snapshot","n":1})));
    assert!(matches!(next(&rx), Event::Item(item) if item == json!({"kind":"event","n":2})));
    let Event::Failed(failure) = next(&rx) else { panic!("the stream did not end") };
    assert_eq!(failure, error("unreachable", Some("Peer"), "Peer did not answer."));
    assert_eq!(seen.lock().unwrap()[0], ("/api/links/thread/stream?thread=thread".to_owned(), "link-token".to_owned()));
    assert_eq!(column(dir.path(), "expires_at").as_deref(), Some("2099-01-01T00:00:00.000Z"));
}

#[test]
fn a_stream_that_cannot_open_fails_as_a_read_does_and_a_cancelled_one_says_nothing() {
    let dir = client();
    let rx = events(dir.path(), Arc::default());
    assert!(matches!(next(&rx), Event::Failed(failure) if failure["reason"] == "unknown_link"));

    let (origin, _) = peer(capabilities(true), |_, _| http("404 Not Found", "", r#"{"error":"thread_not_found"}"#));
    link(dir.path(), &origin, 86_400_000);
    let rx = events(dir.path(), Arc::default());
    assert!(matches!(next(&rx), Event::Failed(failure) if failure["reason"] == "thread_not_found"));

    let rx = events(dir.path(), Arc::new(AtomicBool::new(true)));
    assert!(rx.recv_timeout(Duration::from_secs(3)).is_err());
}
