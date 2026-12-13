use super::*;
use axum::body::Body;

fn full_access_link() -> (tempfile::TempDir, Authority, String) {
    let (dir, a, _, _) = crate::serve::auth::tests::linked();
    let scopes = crate::environment_cli::access("full-access").unwrap();
    let mut conn = rusqlite::Connection::open(dir.path().join("statev2.sqlite")).unwrap();
    let tx = conn.transaction().unwrap();
    let grant = a.oauth_token(&tx, "T3 Code · Desk", "full-access", &scopes, true).unwrap();
    tx.commit().unwrap();
    let token = grant["access_token"].as_str().unwrap().to_owned();
    (dir, a, token)
}

fn pairing(dir: &std::path::Path, credential: &str) -> (String, String, String) {
    rusqlite::Connection::open(dir.join("statev2.sqlite"))
        .unwrap()
        .query_row(
            "SELECT subject,label,scopes FROM auth_pairing_links WHERE credential=?1",
            [credential],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap()
}

fn refused(result: Result<Value, Result<String, String>>) -> String {
    result.unwrap_err().unwrap()
}

#[test]
fn a_client_pairing_carries_only_standard_scopes_the_client_holds() {
    let (dir, a, token) = full_access_link();
    let caller = a.link_principal(&token).unwrap();
    let held = ["orchestration:read".to_owned(), "terminal:read".to_owned(), "made:up".to_owned()];
    let issued = issue(&a, &caller, &held, "Laptop", None).unwrap();
    let (subject, label, scopes) = pairing(dir.path(), issued["credential"].as_str().unwrap());
    assert_eq!(subject, "one-time-token");
    assert_eq!(label, "Laptop · via Desk");
    assert_eq!(scopes, r#"["orchestration:read","terminal:read"]"#);
    assert_eq!(
        refused(issue(&a, &caller, &["made:up".to_owned()], "Laptop", None)),
        "The client holds no access a pairing could carry."
    );
}

#[test]
fn a_link_pairing_is_a_peer_link_code_at_the_access_asked_for() {
    let (dir, a, token) = full_access_link();
    let caller = a.link_principal(&token).unwrap();
    let issued = issue(&a, &caller, &[], "Laptop", Some("read-only")).unwrap();
    let (subject, label, scopes) = pairing(dir.path(), issued["credential"].as_str().unwrap());
    assert_eq!((subject.as_str(), label.as_str()), ("mcp-approval:peer-link:read-only", "Link · via Desk"));
    assert_eq!(scopes, r#"["orchestration:read"]"#);
}

#[test]
fn only_a_full_access_link_under_no_lower_ceiling_may_pair() {
    let (_dir, a, token) = full_access_link();
    let caller = a.link_principal(&token).unwrap();
    let ceiling = json!({"schemaVersion":1,"organization":"Example Corp","limits":{"maxRuntimeMode":"auto"}});
    assert_eq!(
        crate::policy_cli::with_test_policy(Some(ceiling), || refused(issue(&a, &caller, &[], "Laptop", None))),
        "Only a full-access link may pair a client here."
    );
    let local = json!({"schemaVersion":1,"organization":"Example Corp","limits":{"clients":["desktop"]}});
    assert_eq!(
        crate::policy_cli::with_test_policy(Some(local), || {
            refused(issue(&a, &caller, &["orchestration:read".into()], "Laptop", None))
        }),
        "Example Corp's policy does not allow remote clients, so this server cannot create pairing links."
    );

    let (dir, a, token, _) = crate::serve::auth::tests::linked();
    let read_only = a.link_principal(&token).unwrap();
    assert_eq!(
        refused(issue(&a, &read_only, &["orchestration:read".into()], "Laptop", None)),
        "Only a full-access link may pair a client here."
    );
    std::fs::write(dir.path().join("settings.json"), r#"{"linkedEnvironmentsEnabled":false}"#).unwrap();
    assert_eq!(
        refused(issue(&a, &read_only, &[], "Laptop", None)),
        "Linked environments is off on this machine. Turn it on in Settings → Labs."
    );
}

async fn post(a: Authority, token: Option<&str>, origin: bool, body: &str) -> (StatusCode, Value) {
    let mut request = Request::builder().method("POST").uri(ROUTE);
    if let Some(token) = token {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    if origin {
        request = request.header(header::ORIGIN, "http://example.test");
    }
    let response = handle(Arc::new(a), request.body(Body::from(body.to_owned())).unwrap()).await;
    let status = response.status();
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, if bytes.is_empty() { Value::Null } else { serde_json::from_slice(&bytes).unwrap() })
}

#[tokio::test]
async fn a_body_over_the_api_limit_is_an_empty_413_as_node() {
    let request = r#"{"scopes":["orchestration:read"],"clientLabel":"Laptop"}"#;
    let padded = format!("{request}{}", " ".repeat(512 * 1024));
    let (_dir, a, _) = full_access_link();
    assert_eq!(post(a, None, false, &padded).await.0, StatusCode::UNAUTHORIZED);
    let (_dir, a, _) = full_access_link();
    let over = format!("{request}{}", " ".repeat(1024 * 1024));
    assert_eq!(post(a, None, false, &over).await, (StatusCode::PAYLOAD_TOO_LARGE, Value::Null));
}

#[tokio::test]
async fn the_route_refuses_browsers_and_other_sessions_and_answers_a_link() {
    let body = r#"{"scopes":["orchestration:read"],"clientLabel":"Laptop"}"#;
    let (_dir, a, token) = full_access_link();
    assert_eq!(post(a, Some(&token), true, body).await.0, StatusCode::FORBIDDEN);
    let (_dir, a, _) = full_access_link();
    assert_eq!(
        post(a, Some("nope"), false, body).await,
        (
            StatusCode::UNAUTHORIZED,
            json!({"_tag":"EnvironmentHttpUnauthorizedError","message":"Only a linked environment's session is accepted here."})
        )
    );
    let (_dir, a, token) = full_access_link();
    assert_eq!(post(a, Some(&token), false, r#"{"scopes":[]}"#).await, (StatusCode::BAD_REQUEST, Value::Null));
    let (_dir, a, token) = full_access_link();
    let (status, issued) = post(a, Some(&token), false, body).await;
    assert_eq!(status, StatusCode::OK);
    assert!(issued["credential"].as_str().is_some_and(|c| !c.is_empty()));
    assert!(issued["expiresAt"].as_str().is_some());
}

#[tokio::test]
async fn a_session_store_that_cannot_be_read_is_a_server_error_not_a_refusal() {
    let (dir, a, token) = full_access_link();
    rusqlite::Connection::open(dir.path().join("statev2.sqlite"))
        .unwrap()
        .execute_batch("DROP TABLE auth_sessions")
        .unwrap();
    assert_eq!(
        post(a, Some(&token), false, r#"{"scopes":["orchestration:read"],"clientLabel":"Laptop"}"#).await,
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"_tag":"EnvironmentHttpInternalServerError","message":"The session could not be checked."})
        )
    );
}

#[tokio::test]
async fn a_request_that_is_not_a_client_pairing_request_is_refused_before_its_sender() {
    let refused = (StatusCode::BAD_REQUEST, Value::Null);
    let (_dir, a, _) = full_access_link();
    assert_eq!(post(a, None, false, r#"{"scopes":[]}"#).await, refused);
    let (_dir, a, _) = full_access_link();
    assert_eq!(post(a, Some("nope"), true, r#"{"scopes":[]}"#).await, refused);
}
