use super::*;

fn fake_worker() {
    static WORKER: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    WORKER.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker.cjs");
        std::fs::write(&path, include_str!("cursor_signin_worker.cjs")).unwrap();
        // SAFETY: every test in this binary that sets this variable uses the same value.
        unsafe { std::env::set_var("T3CODE_CURSOR_SDK_WORKER", &path) };
        dir
    });
}

fn instance<'a>(dir: &'a Path, display_name: &'a str) -> Instance<'a> {
    Instance {
        dir,
        id: "grok",
        display_name,
        enabled: true,
        configured_key: false,
    }
}

fn settled(sign_in: &SignIn, owner: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let state = sign_in.watch("grok", owner);
        if !["starting", "waiting", "verifying"].contains(&state["phase"].as_str().unwrap()) {
            return state;
        }
        assert!(Instant::now() < deadline, "sign-in did not settle: {state}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn waiting(sign_in: &SignIn, owner: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let state = sign_in.watch("grok", owner);
        if state["phase"] == "waiting" {
            return state;
        }
        assert!(Instant::now() < deadline, "sign-in never waited: {state}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn browser_sign_in_saves_the_node_credential_record() {
    fake_worker();
    let dir = tempfile::tempdir().unwrap();
    let sign_in = Arc::new(SignIn::default());
    let started = sign_in
        .start(instance(dir.path(), "Grok Build"), "a", || Ok(()))
        .unwrap();
    assert_eq!(started["phase"], "starting");
    assert_eq!(started["methods"][0]["id"], "browser");
    let state = settled(&sign_in, "a");
    assert_eq!(state["phase"], "succeeded", "{state}");
    assert_eq!(state["message"], "Signed in with Grok Build.");
    let saved: Value = serde_json::from_slice(
        &std::fs::read(crate::serve::usage::cursor_credential_slot(
            dir.path(),
            "grok",
        ))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        saved,
        json!({"version":1,"backendUrl":"https://example.invalid","apiKey":"fixture-key",
        "createdAtMs":1,"email":"person@example.invalid"})
    );
    assert_eq!(
        crate::serve::usage::stored_cursor_key(dir.path(), "grok").as_deref(),
        Some("fixture-key")
    );

    let out = sign_in
        .logout(instance(dir.path(), "Grok Build"), || Ok(()))
        .unwrap();
    assert_eq!(out["message"], "Signed out of Grok Build.");
    assert_eq!(
        crate::serve::usage::stored_cursor_key(dir.path(), "grok"),
        None
    );
}

#[test]
fn another_client_sees_the_flow_hidden_and_cancel_writes_nothing() {
    fake_worker();
    let dir = tempfile::tempdir().unwrap();
    let sign_in = Arc::new(SignIn::default());
    sign_in
        .start(instance(dir.path(), "hang"), "a", || Ok(()))
        .unwrap();
    let state = waiting(&sign_in, "a");
    assert_eq!(state["interaction"]["url"], "https://example.invalid/login");
    let other = sign_in.watch("grok", "b");
    assert_eq!(other["interaction"], Value::Null);
    assert_eq!(
        other["message"],
        "Sign-in is in progress in another client."
    );
    assert_eq!(
        sign_in
            .start(instance(dir.path(), "hang"), "b", || Ok(()))
            .unwrap_err()
            .1,
        "Grok Build setup is already in progress."
    );
    let flow = state["flowId"].as_str().unwrap();
    assert_eq!(sign_in.cancel("grok", "b", flow).unwrap_err().1, INACTIVE);
    assert_eq!(
        sign_in.cancel("grok", "a", flow).unwrap()["phase"],
        "cancelled"
    );
    assert!(!crate::serve::usage::cursor_credential_slot(dir.path(), "grok").exists());
}

#[test]
fn worker_failures_keep_only_node_details() {
    fake_worker();
    let dir = tempfile::tempdir().unwrap();
    let sign_in = Arc::new(SignIn::default());
    sign_in
        .start(instance(dir.path(), "fail"), "a", || Ok(()))
        .unwrap();
    assert_eq!(
        settled(&sign_in, "a")["message"],
        "Grok Build sign-in failed or timed out. Check that this machine can reach Grok Build, then start sign-in again."
    );
    sign_in
        .start(instance(dir.path(), "leak fail"), "a", || Ok(()))
        .unwrap();
    assert_eq!(
        settled(&sign_in, "a")["message"],
        "Grok Build sign-in failed. Start sign-in again."
    );
    sign_in
        .start(instance(dir.path(), "Grok Build"), "a", || {
            Err((
                "start",
                "Could not stop all sessions for this provider. Try again.",
            ))
        })
        .unwrap();
    assert_eq!(
        settled(&sign_in, "a")["message"],
        "Could not stop all sessions for this provider. Try again."
    );
}

#[test]
fn refuses_like_node_when_disabled_or_keyed() {
    let dir = tempfile::tempdir().unwrap();
    let sign_in = Arc::new(SignIn::default());
    let disabled = Instance {
        enabled: false,
        ..instance(dir.path(), "Grok Build")
    };
    assert_eq!(
        sign_in.start(disabled, "a", || Ok(())).unwrap_err().1,
        "Enable Grok Build before signing in."
    );
    let keyed = || Instance {
        configured_key: true,
        ..instance(dir.path(), "Grok Build")
    };
    assert!(
        sign_in
            .start(keyed(), "a", || Ok(()))
            .unwrap_err()
            .1
            .starts_with("Remove CURSOR_API_KEY")
    );
    assert!(
        sign_in
            .logout(keyed(), || Ok(()))
            .unwrap_err()
            .1
            .starts_with("Remove CURSOR_API_KEY")
    );
    assert_eq!(sign_in.complete().unwrap_err().0, "complete");
    assert!(
        credentials(&json!({"version":1,"backendUrl":"u","apiKey":"k","createdAtMs":"1"}))
            .is_none()
    );
}
