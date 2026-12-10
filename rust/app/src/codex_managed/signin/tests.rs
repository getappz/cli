use super::*;
use std::{
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    sync::mpsc,
    thread,
};

fn session(client: &str, refresh: Option<&str>) -> Value {
    json!({"clientId":client,"accessToken":"access","refreshToken":refresh,"expiresAt":4.0e12,
        "earliestRefreshAt":null,"scopes":[SHARING],"subject":format!("sub-{client}"),
        "email":format!("{client}@example.com")})
}

fn write(path: &Path, value: Value) {
    account::write_slot(path, &value).unwrap();
}

/// Answers each request with the next status and body, and reports `METHOD path body`.
fn server(responses: Vec<(u16, String)>) -> (String, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (sender, requests) = mpsc::channel();
    let issuer = base.clone();
    thread::spawn(move || {
        for (status, body) in responses {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let mut length = 0;
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                if header.trim().is_empty() {
                    break;
                }
                if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut content = vec![0; length];
            reader.read_exact(&mut content).unwrap();
            let target: Vec<_> = line.split_whitespace().take(2).collect();
            sender.send(format!("{} {}", target.join(" "), String::from_utf8(content).unwrap())).unwrap();
            let body = body.replace("{base}", &issuer);
            write!(reader.get_mut(), "HTTP/1.1 {status} X\r\nconnection: close\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}", body.len()).unwrap();
        }
    });
    (base, requests)
}

fn discovery() -> (u16, String) {
    (200, r#"{"issuer":"{base}","authorization_endpoint":"{base}/authorize","token_endpoint":"{base}/token","jwks_uri":"{base}/jwks","revocation_endpoint":"{base}/revoke"}"#.into())
}

#[test]
fn methods_follow_node_order_labels_and_removal_rules() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path();
    assert_eq!(methods(dir, "codex").unwrap().len(), 2);
    // A legacy single registration still lists its profile.
    write(&registration_slot(dir, "codex"), json!({"clientId":"oaiapp_old"}));
    let listed = methods(dir, "codex").unwrap();
    assert_eq!(listed[2]["id"], "chatgpt-profile:oaiapp_old");
    assert_eq!(listed[2]["name"], "ChatGPT account · Connection 1");
    write(&registration_slot(dir, "codex"), json!({"lastClientId":"oaiapp_b","profiles":[
        {"clientId":"oaiapp_a","subject":"sub-a","email":"a@example.com","connectionLabel":"Work"},
        {"clientId":"oaiapp_b"},
        {"clientId":"oaiapp_c"}]}));
    write(&account::slot(dir, "codex"), json!({"activeClientId":"oaiapp_a","sessions":[session("oaiapp_a", None)]}));
    let listed = methods(dir, "codex").unwrap();
    let ids: Vec<_> = listed.iter().map(|method| method["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["chatgpt", "chatgpt-change-account", "chatgpt-profile:oaiapp_a",
        "chatgpt-profile:oaiapp_b", "chatgpt-profile:oaiapp_c"]);
    assert_eq!(listed[0]["description"], "Reconnect a@example.com.");
    assert_eq!(listed[0]["accountEmail"], "a@example.com");
    assert_eq!(listed[2]["name"], "a@example.com · Work");
    assert_eq!(listed[2]["canRemove"], false);
    // The read order puts the last-used profile first, so b keeps its original label.
    assert_eq!(listed[3]["name"], "ChatGPT account · Connection 2");
    assert_eq!(listed[3]["canRemove"], true);
    assert!(listed[1].get("canRemove").is_none());
}

#[test]
fn removing_a_method_keeps_completed_connections() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path();
    write(&registration_slot(dir, "codex"), json!({"lastClientId":"oaiapp_b","profiles":[
        {"clientId":"oaiapp_a","subject":"sub-a"},{"clientId":"oaiapp_b"}]}));
    let sign_in = SignIn::default();
    assert_eq!(
        sign_in.remove_method(dir, "codex", "chatgpt-profile:oaiapp_a").unwrap_err().1,
        "Only incomplete ChatGPT connections can be removed."
    );
    let state = sign_in.remove_method(dir, "codex", "chatgpt-profile:oaiapp_b").unwrap();
    assert_eq!(state["phase"], "idle");
    assert_eq!(state["methods"].as_array().unwrap().len(), 3);
    let saved = registrations(dir, "codex").unwrap();
    assert_eq!(saved.last_client_id.as_deref(), Some("oaiapp_a"));
    assert_eq!(saved.profiles.len(), 1);
}

#[test]
fn logout_revokes_then_remembers_the_account() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path();
    let (base, requests) = server(vec![discovery(), (200, "{}".into())]);
    write(&registration_slot(dir, "codex"), json!({"lastClientId":"oaiapp_a","profiles":[{"clientId":"oaiapp_a"}]}));
    write(&account::slot(dir, "codex"), json!({"activeClientId":"oaiapp_a",
        "sessions":[session("oaiapp_a", Some("refresh-a")), session("oaiapp_b", Some("refresh-b"))]}));
    let sign_in = SignIn::with_discovery(format!("{base}/discovery"));
    assert_eq!(sign_in.watch(dir, "codex", "client")["methods"][2]["canRemove"], false);
    let state = sign_in.logout(dir, "codex").unwrap();
    assert_eq!(state["phase"], "idle");
    assert_eq!(state["message"], "Signed out.");
    assert!(requests.recv().unwrap().starts_with("GET /discovery"));
    assert_eq!(requests.recv().unwrap(),
        "POST /revoke token=refresh-a&token_type_hint=refresh_token&client_id=oaiapp_a");
    let (active, sessions) = account::sessions(&account::slot(dir, "codex")).unwrap();
    assert_eq!((active, sessions.len()), (None, 1));
    let saved = registrations(dir, "codex").unwrap();
    assert_eq!(saved.profiles[0]["subject"], "sub-oaiapp_a");
    assert_eq!(saved.profiles[0]["email"], "oaiapp_a@example.com");
    assert_eq!(sign_in.watch(dir, "codex", "client"), state);
}

#[test]
fn logout_reports_unconfirmed_revocation_after_retries() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path();
    let (base, requests) = server(vec![discovery(), (503, "{}".into()), discovery(),
        (503, "{}".into()), discovery(), (503, "{}".into())]);
    write(&account::slot(dir, "codex"), json!({"activeClientId":"oaiapp_a","sessions":[session("oaiapp_a", Some("refresh"))]}));
    let state = SignIn::with_discovery(format!("{base}/discovery")).logout(dir, "codex").unwrap();
    assert_eq!(state["message"],
        "Signed out locally. Remote revocation could not be confirmed. Disconnect the app in ChatGPT Settings.");
    assert_eq!(requests.iter().filter(|request| request.starts_with("POST /revoke")).count(), 3);
    assert!(!account::slot(dir, "codex").exists());
}

#[test]
fn another_clients_flow_is_hidden() {
    let home = tempfile::tempdir().unwrap();
    let sign_in = SignIn::default();
    sign_in.watch(home.path(), "codex", "a");
    {
        let mut slots = sign_in.slots.lock().unwrap();
        let slot = slots.get_mut("codex").unwrap();
        slot.owner = Some("a".into());
        slot.busy = true;
        slot.state["flowId"] = json!("flow");
        slot.state["phase"] = json!("waiting");
    }
    assert_eq!(sign_in.watch(home.path(), "codex", "a")["flowId"], "flow");
    let other = sign_in.watch(home.path(), "codex", "b");
    assert_eq!(other["flowId"], Value::Null);
    assert_eq!(other["message"], "Sign-in is in progress in another client.");
    assert_eq!(sign_in.logout(home.path(), "codex").unwrap_err().1, BUSY);
}
