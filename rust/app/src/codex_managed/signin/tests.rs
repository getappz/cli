use super::*;
use std::{
    io::{BufRead, BufReader, Read, Write},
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
            sender
                .send(format!(
                    "{} {}",
                    target.join(" "),
                    String::from_utf8(content).unwrap()
                ))
                .unwrap();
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
    write(
        &registration_slot(dir, "codex"),
        json!({"clientId":"oaiapp_old"}),
    );
    let listed = methods(dir, "codex").unwrap();
    assert_eq!(listed[2]["id"], "chatgpt-profile:oaiapp_old");
    assert_eq!(listed[2]["name"], "ChatGPT account · Connection 1");
    write(
        &registration_slot(dir, "codex"),
        json!({"lastClientId":"oaiapp_b","profiles":[
        {"clientId":"oaiapp_a","subject":"sub-a","email":"a@example.com","connectionLabel":"Work"},
        {"clientId":"oaiapp_b"},
        {"clientId":"oaiapp_c"}]}),
    );
    write(
        &account::slot(dir, "codex"),
        json!({"activeClientId":"oaiapp_a","sessions":[session("oaiapp_a", None)]}),
    );
    let listed = methods(dir, "codex").unwrap();
    let ids: Vec<_> = listed
        .iter()
        .map(|method| method["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        [
            "chatgpt",
            "chatgpt-change-account",
            "chatgpt-profile:oaiapp_a",
            "chatgpt-profile:oaiapp_b",
            "chatgpt-profile:oaiapp_c"
        ]
    );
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
    write(
        &registration_slot(dir, "codex"),
        json!({"lastClientId":"oaiapp_b","profiles":[
        {"clientId":"oaiapp_a","subject":"sub-a"},{"clientId":"oaiapp_b"}]}),
    );
    let sign_in = SignIn::default();
    assert_eq!(
        sign_in
            .remove_method(dir, "codex", "chatgpt-profile:oaiapp_a")
            .unwrap_err()
            .1,
        "Only incomplete ChatGPT connections can be removed."
    );
    let state = sign_in
        .remove_method(dir, "codex", "chatgpt-profile:oaiapp_b")
        .unwrap();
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
    write(
        &registration_slot(dir, "codex"),
        json!({"lastClientId":"oaiapp_a","profiles":[{"clientId":"oaiapp_a"}]}),
    );
    write(
        &account::slot(dir, "codex"),
        json!({"activeClientId":"oaiapp_a",
        "sessions":[session("oaiapp_a", Some("refresh-a")), session("oaiapp_b", Some("refresh-b"))]}),
    );
    let sign_in = SignIn::with_discovery(format!("{base}/discovery"));
    assert_eq!(
        sign_in.watch(dir, "codex", "client")["methods"][2]["canRemove"],
        false
    );
    let state = sign_in.logout(dir, "codex", || Ok(())).unwrap();
    assert_eq!(state["phase"], "idle");
    assert_eq!(state["message"], "Signed out.");
    assert!(requests.recv().unwrap().starts_with("GET /discovery"));
    assert_eq!(
        requests.recv().unwrap(),
        "POST /revoke token=refresh-a&token_type_hint=refresh_token&client_id=oaiapp_a"
    );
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
    let (base, requests) = server(vec![
        discovery(),
        (503, "{}".into()),
        discovery(),
        (503, "{}".into()),
        discovery(),
        (503, "{}".into()),
    ]);
    write(
        &account::slot(dir, "codex"),
        json!({"activeClientId":"oaiapp_a","sessions":[session("oaiapp_a", Some("refresh"))]}),
    );
    let state = SignIn::with_discovery(format!("{base}/discovery"))
        .logout(dir, "codex", || Ok(()))
        .unwrap();
    assert_eq!(
        state["message"],
        "Signed out locally. Remote revocation could not be confirmed. Disconnect the app in ChatGPT Settings."
    );
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.starts_with("POST /revoke"))
            .count(),
        3
    );
    assert!(!account::slot(dir, "codex").exists());
}

#[test]
fn logout_keeps_the_connection_when_sessions_cannot_stop() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path();
    let stored =
        json!({"activeClientId":"oaiapp_a","sessions":[session("oaiapp_a", Some("refresh"))]});
    write(&account::slot(dir, "codex"), stored);
    let sign_in = SignIn::default();
    let failed = (
        "stopSessions",
        "Could not stop all sessions for this provider. Try again.",
    );
    assert_eq!(
        sign_in.logout(dir, "codex", || Err(failed)).unwrap_err(),
        failed
    );
    let (active, sessions) = account::sessions(&account::slot(dir, "codex")).unwrap();
    assert_eq!((active.as_deref(), sessions.len()), (Some("oaiapp_a"), 1));
    assert_eq!(sign_in.watch(dir, "codex", "client")["phase"], "idle");
    assert_ne!(
        sign_in
            .remove_method(dir, "codex", "chatgpt")
            .err()
            .map(|(_, detail)| detail),
        Some(BUSY)
    );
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
        slot.flow = Some(Arc::new(browser::Flow::new(
            "flow".into(),
            "a".into(),
            std::time::Instant::now() + TIMEOUT,
        )));
        slot.state["flowId"] = json!("flow");
        slot.state["phase"] = json!("waiting");
    }
    assert_eq!(sign_in.watch(home.path(), "codex", "a")["flowId"], "flow");
    let other = sign_in.watch(home.path(), "codex", "b");
    assert_eq!(other["flowId"], Value::Null);
    assert_eq!(
        other["message"],
        "Sign-in is in progress in another client."
    );
    assert_eq!(sign_in.cancel("codex", "b", "flow").unwrap_err(), INACTIVE);
    assert_eq!(
        sign_in
            .remove_method(home.path(), "codex", "chatgpt")
            .unwrap_err()
            .1,
        BUSY
    );
    // Signing out ends the other client's sign-in, as in Node.
    assert_eq!(
        sign_in.logout(home.path(), "codex", || Ok(())).unwrap()["message"],
        "Signed out."
    );
    assert_eq!(
        sign_in.watch(home.path(), "codex", "b")["message"],
        "Signed out."
    );
}

#[test]
fn callback_urls_must_answer_this_sign_in() {
    let redirect = "http://127.0.0.1:4100/auth/callback";
    let ok = browser::codex_callback_url(
        "127.0.0.1:4100/auth/callback?code=c&state=s&client_id=oaiapp_x",
        redirect,
        "s",
    );
    assert_eq!(
        ok.unwrap().query(),
        Some("code=c&state=s&client_id=oaiapp_x")
    );
    for value in [
        "http://127.0.0.1:4100/auth/callback?code=c&state=t",
        "http://127.0.0.1:4101/auth/callback?code=c&state=s",
        "http://127.0.0.1:4100/auth/callback?code=c&code=d&state=s",
        "http://127.0.0.1:4100/auth/callback?code=c&error=x&state=s",
        "http://127.0.0.1:4100/auth/callback?code=c&state=s#frag",
        "http://127.0.0.1:4100/auth/callback?code=c&state=s&client_id=other",
    ] {
        assert!(
            browser::codex_callback_url(value, redirect, "s").is_err(),
            "{value}"
        );
    }
    assert_eq!(
        browser::return_url(Some(
            "http://localhost:3000/settings/providers?instanceId=codex&x=1#top"
        ))
        .as_deref(),
        Some("http://localhost:3000/settings/providers?instanceId=codex")
    );
    assert_eq!(
        browser::return_url(Some("http://127.0.0.1:5733/welcome?a=b#agents:codex")).as_deref(),
        Some("http://127.0.0.1:5733/welcome#agents:codex")
    );
    assert!(browser::return_url(Some("https://evil.example/settings")).is_none());
    assert!(browser::return_url(Some("javascript:alert(1)")).is_none());
}

/// A P-256 issuer that signs ID tokens for the loopback OpenID server.
struct Issuer {
    key: ring::signature::EcdsaKeyPair,
    rng: ring::rand::SystemRandom,
}

impl Issuer {
    fn new() -> Self {
        use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING as ALG, EcdsaKeyPair};
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ALG, &rng).unwrap();
        Self {
            key: EcdsaKeyPair::from_pkcs8(&ALG, pkcs8.as_ref(), &rng).unwrap(),
            rng,
        }
    }

    fn jwks(&self) -> String {
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
        use ring::signature::KeyPair;
        let point = self.key.public_key().as_ref();
        json!({"keys":[{"kty":"EC","crv":"P-256","kid":"k1","use":"sig",
            "x":B64.encode(&point[1..33]),"y":B64.encode(&point[33..])}]})
        .to_string()
    }

    fn token(&self, claims: Value) -> String {
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
        let message = format!(
            "{}.{}",
            B64.encode(r#"{"alg":"ES256","kid":"k1"}"#),
            B64.encode(claims.to_string())
        );
        let signature = self.key.sign(&self.rng, message.as_bytes()).unwrap();
        format!("{message}.{}", B64.encode(signature.as_ref()))
    }
}

fn seconds() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

#[test]
fn id_tokens_need_the_issuers_key_audience_and_lifetime() {
    let issuer = Issuer::new();
    let (base, requests) = server(vec![(200, issuer.jwks())]);
    let keys = Mutex::new(None);
    let claims = |aud: &str, exp: f64| json!({"iss":"https://issuer","aud":aud,"sub":"user","exp":exp,"nonce":"n"});
    let token = issuer.token(claims("oaiapp_a", seconds() + 60.0));
    let verified = browser::id_claims(
        &token,
        "oaiapp_a",
        "https://issuer",
        &format!("{base}/jwks"),
        &keys,
    )
    .unwrap();
    assert_eq!(verified["sub"], "user");
    assert!(requests.recv().unwrap().starts_with("GET /jwks"));
    // The cached key set answers the rest without another request.
    let jwks = format!("{base}/jwks");
    assert!(
        browser::id_claims(
            &issuer.token(claims("oaiapp_b", seconds() + 60.0)),
            "oaiapp_a",
            "https://issuer",
            &jwks,
            &keys
        )
        .is_err()
    );
    assert!(
        browser::id_claims(
            &issuer.token(claims("oaiapp_a", seconds() - 60.0)),
            "oaiapp_a",
            "https://issuer",
            &jwks,
            &keys
        )
        .is_err()
    );
    assert!(browser::id_claims(&token, "oaiapp_a", "https://other", &jwks, &keys).is_err());
    let forged = format!("{}x", &token[..token.len() - 1]);
    assert!(browser::id_claims(&forged, "oaiapp_a", "https://issuer", &jwks, &keys).is_err());
}

/// Serves discovery, token and JWKS requests, answering the token request from `token`.
fn openid(
    issuer: Arc<Issuer>,
    token: Arc<Mutex<Option<Value>>>,
    requests: usize,
) -> (String, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (sender, received) = mpsc::channel();
    let origin = base.clone();
    thread::spawn(move || {
        for _ in 0..requests {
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
            let path = line.split_whitespace().nth(1).unwrap().to_owned();
            let body = match path.as_str() {
                "/discovery" => {
                    json!({"issuer":origin,"authorization_endpoint":format!("{origin}/authorize"),
                    "token_endpoint":format!("{origin}/token"),"jwks_uri":format!("{origin}/jwks")})
                    .to_string()
                }
                "/jwks" => issuer.jwks(),
                _ => token.lock().unwrap().clone().unwrap().to_string(),
            };
            sender
                .send(format!("{path} {}", String::from_utf8(content).unwrap()))
                .unwrap();
            let status = if body.contains("\"error\"") {
                "400 Bad Request"
            } else {
                "200 OK"
            };
            write!(reader.get_mut(), "HTTP/1.1 {status}\r\nconnection: close\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}", body.len()).unwrap();
        }
    });
    (base, received)
}

fn wait_for(sign_in: &SignIn, dir: &Path, owner: &str, phase: &str) -> Value {
    for _ in 0..200 {
        let state = sign_in.watch(dir, "codex", owner);
        if state["phase"] == phase {
            return state;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!(
        "sign-in never reached {phase}: {}",
        sign_in.watch(dir, "codex", owner)
    );
}

#[test]
fn browser_sign_in_verifies_and_saves_a_new_connection() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path();
    let issuer = Arc::new(Issuer::new());
    let token = Arc::new(Mutex::new(None));
    let (base, requests) = openid(issuer.clone(), token.clone(), 3);
    let sign_in = Arc::new(SignIn::with_discovery(format!("{base}/discovery")));
    let started = sign_in
        .start(
            dir,
            "codex",
            "client",
            None,
            Some("http://localhost:3000/settings/providers"),
            false,
            || Ok(()),
        )
        .unwrap();
    assert_eq!(started["phase"], "starting");
    let flow = started["flowId"].as_str().unwrap().to_owned();
    // The same client restarting gets the running flow back.
    assert_eq!(
        sign_in
            .start(dir, "codex", "client", None, None, false, || Ok(()))
            .unwrap()["flowId"],
        flow.as_str()
    );
    assert_eq!(
        sign_in
            .start(dir, "codex", "other", None, None, false, || Ok(()))
            .unwrap_err()
            .1,
        "Provider setup is already in progress."
    );
    let waiting = wait_for(&sign_in, dir, "client", "waiting");
    let authorize = url::Url::parse(waiting["authorizationUrl"].as_str().unwrap()).unwrap();
    let param = |key: &str| {
        authorize
            .query_pairs()
            .find(|(name, _)| name == key)
            .unwrap()
            .1
            .into_owned()
    };
    assert_eq!(param("client_id"), "dynamic_agent_client");
    assert_eq!(param("agent_name_hint"), "Appz Studio");
    assert_eq!(param("code_challenge_method"), "S256");
    assert!(param("ext_agent_host_id").starts_with("urn:uuid:"));
    assert_eq!(waiting["interaction"]["acceptsCallback"], true);
    *token.lock().unwrap() = Some(json!({
        "access_token":"access","refresh_token":"refresh","token_type":"Bearer","expires_in":3600,
        "scope":"openid chatgpt.tokens.use.direct",
        "id_token":issuer.token(json!({"iss":base,"aud":"oaiapp_new","sub":"user-1","email":"me@example.com",
            "exp":seconds() + 600.0,"nonce":param("nonce")}))
    }));
    // A stray request leaves the sign-in waiting for the real redirect.
    let redirect = param("redirect_uri");
    let stray = ureq::get(&format!("{redirect}?code=x&state=wrong")).call();
    assert!(matches!(stray, Err(ureq::Error::Status(400, _))));
    let page = ureq::get(&format!(
        "{redirect}?code=the-code&state={}&client_id=oaiapp_new",
        param("state")
    ))
    .call()
    .unwrap();
    assert_eq!(page.header("cache-control"), Some("no-store"));
    let html = page.into_string().unwrap();
    assert!(
        html.contains("You're signed in")
            && html.contains("http://localhost:3000/settings/providers")
    );
    let done = wait_for(&sign_in, dir, "client", "succeeded");
    assert_eq!(done["message"], "Sign-in complete.");
    assert_eq!(done["methods"][0]["accountEmail"], "me@example.com");
    assert!(requests.recv().unwrap().starts_with("/discovery"));
    let exchanged = requests.recv().unwrap();
    assert!(exchanged.starts_with(
        "/token grant_type=authorization_code&client_id=oaiapp_new&code=the-code&code_verifier="
    ));
    let account = account::inspect(&account::slot(dir, "codex")).unwrap();
    assert_eq!(
        (account.client_id(), account.subject(), account.sharing()),
        ("oaiapp_new", "user-1", true)
    );
    let saved = registrations(dir, "codex").unwrap();
    assert_eq!(saved.profiles[0]["redirectUri"], redirect.as_str());
    assert_eq!(saved.profiles[0]["sharingEnabled"], true);
    assert_eq!(saved.profiles[0]["connectionLabel"], "Connection 1");
}

#[test]
fn a_pasted_redirect_completes_and_cancel_ends_the_flow() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path();
    let issuer = Arc::new(Issuer::new());
    let token = Arc::new(Mutex::new(Some(json!({"error":"unused"}))));
    let (base, _requests) = openid(issuer, token, 2);
    let sign_in = Arc::new(SignIn::with_discovery(format!("{base}/discovery")));
    let flow = sign_in
        .start(dir, "codex", "client", None, None, true, || Ok(()))
        .unwrap()["flowId"]
        .as_str()
        .unwrap()
        .to_owned();
    let waiting = wait_for(&sign_in, dir, "client", "waiting");
    let authorize = url::Url::parse(waiting["authorizationUrl"].as_str().unwrap()).unwrap();
    let param = |key: &str| {
        authorize
            .query_pairs()
            .find(|(name, _)| name == key)
            .unwrap()
            .1
            .into_owned()
    };
    let redirect = param("redirect_uri");
    assert_eq!(
        sign_in
            .complete(
                dir,
                "codex",
                "client",
                &flow,
                "http://127.0.0.1:1/auth/callback?code=c&state=s"
            )
            .unwrap_err()
            .0,
        "complete"
    );
    assert_eq!(
        sign_in
            .complete(dir, "codex", "other", &flow, &redirect)
            .unwrap_err(),
        INACTIVE
    );
    // A declined consent travels in the pasted redirect and fails the flow without a token request.
    sign_in
        .complete(
            dir,
            "codex",
            "client",
            &flow,
            &format!("{redirect}?error=access_denied&state={}", param("state")),
        )
        .unwrap();
    let failed = wait_for(&sign_in, dir, "client", "failed");
    assert_eq!(
        failed["message"],
        "ChatGPT sign-in was declined. Sign in again when you are ready."
    );
    let flow = sign_in
        .start(dir, "codex", "client", None, None, true, || Ok(()))
        .unwrap()["flowId"]
        .as_str()
        .unwrap()
        .to_owned();
    wait_for(&sign_in, dir, "client", "waiting");
    let cancelled = sign_in.cancel("codex", "client", &flow).unwrap();
    assert_eq!(
        (cancelled["phase"].as_str(), cancelled["message"].as_str()),
        (Some("cancelled"), Some("Sign-in cancelled."))
    );
    thread::sleep(Duration::from_millis(300));
    assert_eq!(sign_in.watch(dir, "codex", "client")["phase"], "cancelled");
}

/// Starts a loopback sign-in and returns its redirect URI and state once it is waiting.
fn redirect_for(sign_in: &Arc<SignIn>, dir: &Path) -> (String, String) {
    sign_in
        .start(dir, "codex", "client", None, None, false, || Ok(()))
        .unwrap();
    let waiting = wait_for(sign_in, dir, "client", "waiting");
    let authorize = url::Url::parse(waiting["authorizationUrl"].as_str().unwrap()).unwrap();
    let param = |key: &str| {
        authorize
            .query_pairs()
            .find(|(name, _)| name == key)
            .unwrap()
            .1
            .into_owned()
    };
    (param("redirect_uri"), param("state"))
}

#[test]
fn an_expired_initial_code_keeps_the_issued_client_for_the_next_attempt() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path();
    let token = Arc::new(Mutex::new(Some(json!({"error":"invalid_grant"}))));
    let (base, _requests) = openid(Arc::new(Issuer::new()), token, 2);
    let sign_in = Arc::new(SignIn::with_discovery(format!("{base}/discovery")));
    let (redirect, state) = redirect_for(&sign_in, dir);
    ureq::get(&format!(
        "{redirect}?code=old&state={state}&client_id=oaiapp_new"
    ))
    .call()
    .unwrap();
    let failed = wait_for(&sign_in, dir, "client", "failed");
    assert_eq!(
        failed["message"],
        "This sign-in code expired. Reconnect the saved ChatGPT profile to start a fresh sign-in."
    );
    let saved = registrations(dir, "codex").unwrap();
    assert_eq!(
        (
            saved.profiles[0]["clientId"].as_str(),
            saved.profiles[0]["redirectUri"].as_str()
        ),
        (Some("oaiapp_new"), Some(redirect.as_str()))
    );
    assert!(account::inspect(&account::slot(dir, "codex")).is_err());
}

#[test]
fn an_id_token_for_another_nonce_saves_nothing() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path();
    let issuer = Arc::new(Issuer::new());
    let token = Arc::new(Mutex::new(None));
    let (base, _requests) = openid(issuer.clone(), token.clone(), 3);
    let sign_in = Arc::new(SignIn::with_discovery(format!("{base}/discovery")));
    let (redirect, state) = redirect_for(&sign_in, dir);
    *token.lock().unwrap() = Some(json!({
        "access_token":"access","refresh_token":"refresh","token_type":"Bearer","expires_in":3600,
        "scope":"openid chatgpt.tokens.use.direct",
        "id_token":issuer.token(json!({"iss":base,"aud":"oaiapp_new","sub":"user-1","exp":seconds() + 600.0,"nonce":"replayed"}))
    }));
    ureq::get(&format!(
        "{redirect}?code=c&state={state}&client_id=oaiapp_new"
    ))
    .call()
    .unwrap();
    let failed = wait_for(&sign_in, dir, "client", "failed");
    assert!(
        failed["message"]
            .as_str()
            .unwrap()
            .contains("could not be verified")
    );
    assert!(account::inspect(&account::slot(dir, "codex")).is_err());
}

#[test]
fn reconnect_profile_follows_node_selection() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path();
    assert_eq!(
        reconnect_profile(dir, "codex", "chatgpt").unwrap(),
        Value::Null
    );
    write(
        &registration_slot(dir, "codex"),
        json!({"lastClientId":"oaiapp_b","profiles":[
        {"clientId":"oaiapp_a","subject":"sub-oaiapp_a","email":"oaiapp_a@example.com","extra":1},{"clientId":"oaiapp_b"}]}),
    );
    let mut active = session("oaiapp_a", Some("refresh"));
    active["idToken"] = json!("id-a");
    write(
        &account::slot(dir, "codex"),
        json!({"activeClientId":"oaiapp_a","sessions":[active]}),
    );
    assert_eq!(
        reconnect_profile(dir, "codex", "chatgpt-change-account").unwrap(),
        Value::Null
    );
    // The active session wins over the last-used registration, and carries its ID token as a hint.
    assert_eq!(
        reconnect_profile(dir, "codex", "chatgpt").unwrap(),
        json!({"clientId":"oaiapp_a",
        "subject":"sub-oaiapp_a","email":"oaiapp_a@example.com","connectionLabel":"Connection 1","idTokenHint":"id-a"})
    );
    assert_eq!(
        reconnect_profile(dir, "codex", "chatgpt-profile:oaiapp_b").unwrap(),
        json!({"clientId":"oaiapp_b","connectionLabel":"Connection 2"})
    );
    assert_eq!(
        reconnect_profile(dir, "codex", "chatgpt-profile:oaiapp_gone").unwrap_err(),
        ("export", "This saved connection is no longer available.")
    );
}

fn transferred(issuer: &Issuer, base: &str, subject: &str, expires: f64) -> Value {
    json!({
        "registration":{"clientId":"oaiapp_t","subject":"user-1","email":"me@example.com","connectionLabel":"Laptop",
            "idTokenHint":"hint"},
        "credentials":{"clientId":"oaiapp_t","accessToken":"access","refreshToken":"refresh",
            "idToken":issuer.token(json!({"iss":base,"aud":"oaiapp_t","sub":subject,"email":"me@example.com","exp":seconds() + 600.0})),
            "issuer":base,"expiresAt":expires,"earliestRefreshAt":null,"scopes":[SHARING],
            "subject":"user-1","email":"me@example.com"}
    })
}

#[test]
fn importing_a_transferred_profile_verifies_then_activates_it() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path();
    let issuer = Arc::new(Issuer::new());
    let (base, _requests) = openid(issuer.clone(), Arc::new(Mutex::new(None)), 5);
    let sign_in = SignIn::with_discovery(format!("{base}/discovery"));
    let now = browser::now_ms();
    let expired = transferred(&issuer, &base, "user-1", now - 1.0);
    assert!(valid_transfer(&expired));
    assert_eq!(
        sign_in
            .import_profile(dir, "codex", &expired, || Ok(()))
            .unwrap_err(),
        transfer::IMPORT_INVALID
    );
    let forged = transferred(&issuer, &base, "user-2", now + 3.6e6);
    assert_eq!(
        sign_in
            .import_profile(dir, "codex", &forged, || panic!("validated first"))
            .unwrap_err()
            .1,
        "The transferred ChatGPT identity does not match its profile."
    );
    assert!(!account::slot(dir, "codex").exists());
    let mut stopped = false;
    let state = sign_in
        .import_profile(
            dir,
            "codex",
            &transferred(&issuer, &base, "user-1", now + 3.6e6),
            || {
                stopped = true;
                Ok(())
            },
        )
        .unwrap();
    assert!(stopped);
    assert_eq!(
        (state["phase"].as_str(), state["message"].as_str()),
        (Some("succeeded"), None)
    );
    assert_eq!(state["methods"][0]["accountEmail"], "me@example.com");
    let active = account::inspect(&account::slot(dir, "codex")).unwrap();
    assert_eq!(
        (active.client_id(), active.subject()),
        ("oaiapp_t", "user-1")
    );
    let saved = registrations(dir, "codex").unwrap();
    assert_eq!(saved.profiles[0]["connectionLabel"], "Laptop");
    assert!(saved.profiles[0].get("idTokenHint").is_none());
    assert!(!valid_transfer(
        &json!({"registration":{"clientId":"bad"},"credentials":{}})
    ));
}

#[test]
fn a_handoff_signs_in_privately_and_exports_the_profile() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path();
    let issuer = Arc::new(Issuer::new());
    let token = Arc::new(Mutex::new(None));
    let (base, _requests) = openid(issuer.clone(), token.clone(), 3);
    let sign_in = SignIn::with_discovery(format!("{base}/discovery"));
    let handoff = sign_in
        .handoff(
            dir,
            HandoffRequest {
                instance: "codex".into(),
                owner: "client".into(),
                environment_id: "11111111-2222-3333-4444-555555555555".into(),
                return_url: "http://localhost:3000/settings/providers".into(),
                profile: Some(
                    json!({"clientId":"oaiapp_t","subject":"user-1","email":"me@example.com",
            "idTokenHint":"hint"})
                    .as_object()
                    .unwrap()
                    .clone(),
                ),
            },
        )
        .unwrap();
    let waiting = (0..200)
        .find_map(|_| {
            let state = handoff.poll().unwrap();
            if state["state"]["phase"] == "waiting" {
                Some(state)
            } else {
                thread::sleep(Duration::from_millis(25));
                None
            }
        })
        .unwrap();
    assert!(!transfer::Handoff::ends(&waiting));
    let authorize =
        url::Url::parse(waiting["state"]["authorizationUrl"].as_str().unwrap()).unwrap();
    let param = |key: &str| {
        authorize
            .query_pairs()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.into_owned())
    };
    assert_eq!(param("client_id").as_deref(), Some("oaiapp_t"));
    assert_eq!(param("id_token_hint").as_deref(), Some("hint"));
    assert_eq!(param("login_hint").as_deref(), Some("me@example.com"));
    assert_eq!(
        param("ext_agent_host_id").as_deref(),
        Some("urn:uuid:11111111-2222-3333-4444-555555555555")
    );
    *token.lock().unwrap() = Some(json!({
        "access_token":"access","refresh_token":"refresh","token_type":"Bearer","expires_in":3600,
        "scope":"openid chatgpt.tokens.use.direct",
        "id_token":issuer.token(json!({"iss":base,"aud":"oaiapp_t","sub":"user-1","email":"me@example.com",
            "exp":seconds() + 600.0,"nonce":param("nonce").unwrap()}))
    }));
    ureq::get(&format!(
        "{}?code=c&state={}",
        param("redirect_uri").unwrap(),
        param("state").unwrap()
    ))
    .call()
    .unwrap();
    let finished = (0..200)
        .find_map(|_| {
            let state = handoff.poll().unwrap();
            if state["phase"] == "finished" {
                Some(state)
            } else {
                thread::sleep(Duration::from_millis(25));
                None
            }
        })
        .unwrap();
    assert!(transfer::Handoff::ends(&finished));
    assert_eq!(finished["profile"]["registration"]["subject"], "user-1");
    assert_eq!(
        finished["profile"]["credentials"]["refreshToken"],
        "refresh"
    );
    assert_eq!(finished["profile"]["credentials"]["issuer"], base.as_str());
    assert!(valid_transfer(&finished["profile"]));
    // Nothing reaches this environment's own slots, and the private store goes with the stream.
    assert!(!account::slot(dir, "codex").exists());
    remove_stale_handoffs(dir);
    assert_eq!(
        std::fs::read_dir(dir.join("secrets")).unwrap().count(),
        1,
        "a live handoff keeps its store"
    );
    drop(handoff);
    assert_eq!(std::fs::read_dir(dir.join("secrets")).unwrap().count(), 0);
}

#[test]
fn startup_removes_only_handoff_stores_a_crash_left_behind() {
    let home = tempfile::tempdir().unwrap();
    let secrets = home.path().join("secrets");
    let store = |name: &str, lock: bool| {
        let path = secrets.join(name);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("auth.json"), "{}").unwrap();
        lock.then(|| std::fs::File::create(path.join(".handoff.lock")).unwrap())
    };
    drop(store("chatgpt-handoff-crashed", true));
    let live = store("chatgpt-handoff-live", true).unwrap();
    live.try_lock().unwrap();
    store("chatgpt-handoff-starting", false);
    store("codex", false);
    remove_stale_handoffs(home.path());
    let mut left: Vec<_> = std::fs::read_dir(&secrets)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(
        left,
        ["chatgpt-handoff-live", "chatgpt-handoff-starting", "codex"]
    );
}

#[test]
fn a_rejected_refresh_token_remembers_the_account() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path();
    write(
        &registration_slot(dir, "codex"),
        json!({"lastClientId":"oaiapp_a","profiles":[{"clientId":"oaiapp_a"}]}),
    );
    let mut expired = session("oaiapp_a", Some("spent"));
    expired["expiresAt"] = json!(0.0);
    write(
        &account::slot(dir, "codex"),
        json!({"activeClientId":"oaiapp_a","sessions":[expired, session("oaiapp_b", None)]}),
    );
    let result = account::access(
        &account::slot(dir, "codex"),
        None,
        |_, _| Err(account::RenewalError::Disconnected),
        |active| remember(dir, "codex", active).unwrap(),
    );
    assert_eq!(
        result.err(),
        Some("Your ChatGPT connection expired or was disconnected. Sign in again.")
    );
    let saved = registrations(dir, "codex").unwrap();
    assert_eq!(
        (
            saved.profiles[0]["subject"].as_str(),
            saved.profiles[0]["email"].as_str()
        ),
        (Some("sub-oaiapp_a"), Some("oaiapp_a@example.com"))
    );
    let (active, sessions) = account::sessions(&account::slot(dir, "codex")).unwrap();
    assert_eq!((active, sessions.len()), (None, 1));
}

/// Signs in through the loopback callback, answering the token request with `scope`.
fn sign_in_with(
    sign_in: &Arc<SignIn>,
    dir: &Path,
    issuer: &Issuer,
    base: &str,
    token: &Mutex<Option<Value>>,
    method: Option<&str>,
    scope: &str,
    callback_client: &str,
) -> url::Url {
    sign_in
        .start(dir, "codex", "client", method, None, false, || Ok(()))
        .unwrap();
    let waiting = wait_for(sign_in, dir, "client", "waiting");
    let authorize = url::Url::parse(waiting["authorizationUrl"].as_str().unwrap()).unwrap();
    let param = |key: &str| {
        authorize
            .query_pairs()
            .find(|(name, _)| name == key)
            .unwrap()
            .1
            .into_owned()
    };
    *token.lock().unwrap() = Some(json!({
        "access_token":"access","refresh_token":"refresh","token_type":"Bearer","expires_in":3600,"scope":scope,
        "id_token":issuer.token(json!({"iss":base,"aud":"oaiapp_new","sub":"user-1","email":"me@example.com",
            "exp":seconds() + 600.0,"nonce":param("nonce")}))
    }));
    ureq::get(&format!(
        "{}?code=c&state={}&client_id={callback_client}",
        param("redirect_uri"),
        param("state")
    ))
    .call()
    .ok();
    authorize
}

#[test]
fn declined_sharing_asks_for_consent_on_an_explicit_retry_then_rechecks_scopes() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path();
    let issuer = Arc::new(Issuer::new());
    let token = Arc::new(Mutex::new(None));
    let (base, _requests) = openid(issuer.clone(), token.clone(), 16);
    let sign_in = Arc::new(SignIn::with_discovery(format!("{base}/discovery")));
    let first = sign_in_with(
        &sign_in,
        dir,
        &issuer,
        &base,
        &token,
        None,
        "openid profile",
        "oaiapp_new",
    );
    assert!(first.query_pairs().all(|(name, _)| name != "prompt"));
    let failed = wait_for(&sign_in, dir, "client", "failed");
    assert_eq!(
        failed["message"],
        "Signed in with ChatGPT, but token sharing is disabled. Sign in again and enable token sharing, or use another provider."
    );
    assert_eq!(
        registrations(dir, "codex").unwrap().profiles[0]["sharingEnabled"],
        false
    );
    let retry = sign_in_with(
        &sign_in,
        dir,
        &issuer,
        &base,
        &token,
        Some("chatgpt-profile:oaiapp_new"),
        "openid profile",
        "oaiapp_new",
    );
    let param = |key: &str| {
        retry
            .query_pairs()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.into_owned())
    };
    assert_eq!(param("prompt").as_deref(), Some("consent"));
    assert_eq!(param("client_id").as_deref(), Some("oaiapp_new"));
    assert!(param("force_reconsent").is_none());
    assert!(
        param("scope")
            .unwrap()
            .contains("chatgpt.tokens.use.direct")
    );
    // The retry still lacks the sharing scope, so the connection stays unusable.
    wait_for(&sign_in, dir, "client", "failed");
    assert!(
        account::access(
            &account::slot(dir, "codex"),
            None,
            |_, _| unreachable!(),
            |_| {}
        )
        .is_err()
    );
}

#[test]
fn a_conflicting_callback_client_on_reauthorization_changes_nothing() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path();
    let issuer = Arc::new(Issuer::new());
    let token = Arc::new(Mutex::new(None));
    let (base, requests) = openid(issuer.clone(), token.clone(), 16);
    let sign_in = Arc::new(SignIn::with_discovery(format!("{base}/discovery")));
    sign_in_with(
        &sign_in,
        dir,
        &issuer,
        &base,
        &token,
        None,
        "openid chatgpt.tokens.use.direct",
        "oaiapp_new",
    );
    wait_for(&sign_in, dir, "client", "succeeded");
    let stored = || {
        (
            std::fs::read(account::slot(dir, "codex")).unwrap(),
            std::fs::read(registration_slot(dir, "codex")).unwrap(),
        )
    };
    let before = stored();
    let retry = sign_in_with(
        &sign_in,
        dir,
        &issuer,
        &base,
        &token,
        None,
        "openid chatgpt.tokens.use.direct",
        "oaiapp_untrusted_callback",
    );
    assert!(
        retry
            .query_pairs()
            .any(|(name, value)| name == "client_id" && value == "oaiapp_new")
    );
    let failed = wait_for(&sign_in, dir, "client", "failed");
    assert_eq!(
        failed["message"],
        "ChatGPT registration is incomplete. Start sign-in again."
    );
    assert_eq!(
        requests
            .try_iter()
            .filter(|request| request.starts_with("/token"))
            .count(),
        1
    );
    assert_eq!(stored(), before);
    assert_eq!(
        account::inspect(&account::slot(dir, "codex"))
            .unwrap()
            .client_id(),
        "oaiapp_new"
    );
}
