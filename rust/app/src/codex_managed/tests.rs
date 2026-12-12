use super::*;
use std::fs;

const ENV: &str = "00000000-0000-4000-8000-000000000001";
const INSTANCE: &str = "broker-fixture";

fn fixture(dir: &Path, expires_at: f64) -> PathBuf {
    let path = account::slot(dir, INSTANCE);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, json!({
        "clientId": "oaiapp_fixture", "subject": "fixture-user", "idToken": "fixture-sign-in",
        "email": null, "accessToken": "fixture-access", "refreshToken": "fixture-refresh",
        "expiresAt": expires_at, "earliestRefreshAt": null, "scopes": ["chatgpt.tokens.use.direct"]
    }).to_string()).unwrap();
    path
}

fn request(profile_key: &str) -> ipc::Request {
    ipc::Request {
        version: 1,
        instance_id: INSTANCE.into(),
        environment_id: ENV.into(),
        profile_key: profile_key.into(),
    }
}

#[test]
fn provider_managed_codex_checks_environment_instance_and_launch_profile() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path(), 4_102_444_800_000.0);
    let profile = account::inspect(&path).unwrap().profile_key();
    let broker = Running::start(
        dir.path().into(),
        ENV.into(),
        Arc::new(|_, _| panic!("cached access should not renew")),
    )
    .unwrap();
    runtime().unwrap().block_on(async {
        for invalid in [
            ipc::Request {
                version: 2,
                ..request(&profile)
            },
            ipc::Request {
                environment_id: "other-environment".into(),
                ..request(&profile)
            },
            ipc::Request {
                instance_id: "other-instance".into(),
                ..request(&profile)
            },
            request(&"0".repeat(64)),
        ] {
            assert!(ipc::token(&broker.endpoint, invalid).await.is_err());
        }
        assert_eq!(
            ipc::token(&broker.endpoint, request(&profile))
                .await
                .unwrap(),
            "fixture-access"
        );
        let mut saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        saved["idToken"] = json!("different-sign-in");
        fs::write(&path, saved.to_string()).unwrap();
        assert!(
            ipc::token(&broker.endpoint, request(&profile))
                .await
                .is_err()
        );
    });
}

#[test]
fn provider_managed_codex_saves_rotation_after_helper_disconnects() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path(), 0.0);
    let profile = account::inspect(&path).unwrap().profile_key();
    let (entered, exchange_started) = oneshot::channel();
    let (release, finish_exchange) = std::sync::mpsc::channel();
    let entered = Mutex::new(Some(entered));
    let finish_exchange = Mutex::new(finish_exchange);
    let renew: Arc<Renew> = Arc::new(move |client, refresh| {
        assert_eq!((client, refresh), ("oaiapp_fixture", "fixture-refresh"));
        entered.lock().unwrap().take().unwrap().send(()).unwrap();
        finish_exchange
            .lock()
            .unwrap()
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        Ok(serde_json::from_value(json!({
            "access_token": "fixture-renewed", "refresh_token": "fixture-rotated",
            "token_type": "Bearer", "scope": "chatgpt.tokens.use.direct", "expires_in": 3600
        }))
        .unwrap())
    });
    let broker = Running::start(dir.path().into(), ENV.into(), renew).unwrap();
    let endpoint = broker.endpoint.clone();
    runtime().unwrap().block_on(async {
        let request = request(&profile);
        let helper = tokio::spawn(async move { ipc::token(&endpoint, request).await });
        tokio::time::timeout(std::time::Duration::from_secs(5), exchange_started)
            .await
            .unwrap()
            .unwrap();
        helper.abort();
        assert!(helper.await.unwrap_err().is_cancelled());
        assert_eq!(
            account::inspect(&path).unwrap().access_token,
            "fixture-access"
        );
        release.send(()).unwrap();
    });
    drop(broker);
    let stored: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(stored["activeClientId"], "oaiapp_fixture");
    assert_eq!(stored["sessions"][0]["refreshToken"], "fixture-rotated");
    let renewed = account::inspect(&path).unwrap();
    assert_eq!(renewed.access_token, "fixture-renewed");
    assert_eq!(renewed.profile_key(), profile);
}

#[test]
fn provider_managed_codex_does_not_expose_an_unshared_or_revoked_session() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture(dir.path(), 0.0);
    let expired: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let mut other = expired.clone();
    other["clientId"] = json!("oaiapp_other");
    let mut sessions = json!({"activeClientId":"oaiapp_fixture","sessions":[expired, other]});
    sessions["sessions"][0]["scopes"] = json!([]);
    fs::write(&path, sessions.to_string()).unwrap();
    let no_renew = |_: &str, _: &str| panic!("sharing is disabled");
    assert!(account::access(&path, None, no_renew, |_| {}).is_err());

    sessions["sessions"][0]["scopes"] = json!(["chatgpt.tokens.use.direct"]);
    fs::write(&path, sessions.to_string()).unwrap();
    assert!(
        account::access(
            &path,
            None,
            |_, _| Err(account::RenewalError::Disconnected),
            |_| {}
        )
        .is_err()
    );
    let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert!(saved["activeClientId"].is_null());
    assert_eq!(saved["sessions"], json!([other]));
}
