use super::*;
use std::sync::atomic::AtomicUsize;

/// A fake ACP agent that logs each request and answers as `mode` says.
const FAKE_AGENT: &str = r#"
const fs = require("fs");
const [log, mode, login] = process.argv.slice(2);
if (login === "login") {
  process.stdout.write("Enter code: ");
  require("readline").createInterface({ input: process.stdin }).once("line", (code) => {
    fs.appendFileSync(log, "login " + code.trim() + " " + process.env.LOGIN + "\n");
    if (code.trim() === "123") process.exit(0);
    process.stdout.write("\x1b[31mWrong code\x1b[0m\r\n");
    setTimeout(() => process.exit(3), 200);
  });
  return;
}
let signingIn;
const send = (message) => process.stdout.write(JSON.stringify({ jsonrpc: "2.0", ...message }) + "\n");
require("readline").createInterface({ input: process.stdin }).on("line", (line) => {
  const { id, method, params, result: answer } = JSON.parse(line);
  if (id === undefined) return;
  if (method === undefined) {
    fs.appendFileSync(log, "elicitation " + answer.action + "\n");
    return send(answer.action === "accept"
      ? { id: signingIn, result: {} }
      : { id: signingIn, error: { code: -32000, message: "Declined" } });
  }
  fs.appendFileSync(log, method + (method === "authenticate" ? " " + params.methodId : "") + "\n");
  if (method === "authenticate" && mode === "hang") return;
  if (method === "authenticate" && mode === "url") {
    signingIn = id;
    return send({ id: "ask", method: "elicitation/create", params: { mode: "url",
      elicitationId: " el1 ", url: "https://login.test/x", message: "Sign in" } });
  }
  const reply = (result) => send({ id, ...result });
  if (method === "authenticate" && mode === "reject") return reply({ error: { code: -32000, message: " Token expired " } });
  const results = {
    initialize: { protocolVersion: 1,
      agentCapabilities: mode === "nologout" ? {} : { auth: { logout: {} } },
      authMethods: [
        { id: "login", name: " Sign in ", description: "Opens the agent's login" },
        { id: "key", name: "API key", type: "env_var", vars: [{ name: "KEY" }] },
        { id: "shell", name: "Terminal", type: "terminal", args: ["login"], env: { LOGIN: "yes" } },
        { id: " padded", name: "Bad id" },
      ] },
    authenticate: {}, "session/new": { sessionId: "s1" }, logout: {},
  };
  const result = results[method];
  reply(result === undefined ? { error: { code: -32601, message: "Method not found" } } : { result });
});
"#;

struct Fixture {
    _dir: tempfile::TempDir,
    state: std::path::PathBuf,
    log: std::path::PathBuf,
}

fn fixture(mode: &str, extra: Value) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("userdata");
    std::fs::create_dir_all(&state).unwrap();
    let script = dir.path().join("agent.cjs");
    let log = dir.path().join("calls.log");
    std::fs::write(&script, FAKE_AGENT).unwrap();
    let mut instances = json!({"fake":{"driver":"acpRegistry","config":{"source":"local","commandPath":"node",
        "commandArgs":[script.to_str().unwrap(), log.to_str().unwrap(), mode]}}});
    if let (Value::Object(instances), Value::Object(extra)) = (&mut instances, extra) {
        instances.extend(extra);
    }
    std::fs::write(
        state.join("settings.json"),
        json!({"providerInstances":instances}).to_string(),
    )
    .unwrap();
    crate::migrations::startup::standalone(&state.join("statev2.sqlite"), |_| Ok(())).unwrap();
    Fixture {
        _dir: dir,
        state,
        log,
    }
}

fn calls(log: &Path) -> Vec<String> {
    let calls = std::fs::read_to_string(log).unwrap_or_default();
    calls
        .lines()
        .filter(|call| *call != "initialize")
        .map(str::to_owned)
        .collect()
}

/// Waits for the flow thread to leave `phase`.
fn settled(sign_in: &SignIn, instance: &str, owner: &str, phases: &[&str]) -> Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let state = sign_in.view(instance, owner);
        if !phases.contains(&state["phase"].as_str().unwrap_or_default())
            || Instant::now() > deadline
        {
            return state;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn discovers_the_methods_node_offers() {
    let fixture = fixture("ok", json!({}));
    assert_eq!(
        discover(&fixture.state, "fake").unwrap(),
        vec![
            json!({"id":"login","name":"Sign in","description":"Opens the agent's login","type":"agent"}),
            json!({"id":"key","name":"API key","description":null,"type":"credentials"}),
            json!({"id":"shell","name":"Terminal","description":null,"type":"terminal"}),
        ]
    );
}

#[test]
fn agent_sign_in_authenticates_then_verifies_a_session() {
    let fixture = fixture("ok", json!({}));
    let sign_in = Arc::new(SignIn::default());
    let (stopped, changed) = (
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicBool::new(false)),
    );
    let stop = {
        let stopped = stopped.clone();
        move |_: &str| stopped.fetch_add(1, Ordering::SeqCst) < usize::MAX
    };
    let on_changed = {
        let changed = changed.clone();
        move |_: &str| changed.store(true, Ordering::SeqCst)
    };
    let started = sign_in
        .start(&fixture.state, "fake", "client", None, stop, on_changed)
        .unwrap();
    assert_eq!(
        (
            started["phase"].as_str(),
            started["credentialOwner"].as_str()
        ),
        (Some("starting"), Some("provider"))
    );
    assert_eq!(
        sign_in.view("fake", "other")["message"],
        "Sign-in is in progress in another client."
    );

    let state = settled(&sign_in, "fake", "client", &["starting", "verifying"]);
    assert_eq!(
        (state["phase"].as_str(), state["message"].as_str()),
        (Some("succeeded"), Some("Sign-in complete."))
    );
    assert_eq!(state["methods"].as_array().map(Vec::len), Some(3));
    assert_eq!(calls(&fixture.log), ["authenticate login", "session/new"]);
    assert_eq!(stopped.load(Ordering::SeqCst), 1);
    assert!(changed.load(Ordering::SeqCst));
    assert!(crate::provider_status::acp_auth_state::get(
        &fixture.state,
        "fake"
    ));
}

#[test]
fn credential_methods_verify_without_authenticate() {
    let fixture = fixture("ok", json!({}));
    let sign_in = Arc::new(SignIn::default());
    sign_in
        .start(
            &fixture.state,
            "fake",
            "client",
            Some("key"),
            |_: &str| true,
            |_: &str| {},
        )
        .unwrap();
    assert_eq!(
        settled(&sign_in, "fake", "client", &["starting", "verifying"])["phase"],
        "succeeded"
    );
    assert_eq!(calls(&fixture.log), ["session/new"]);
}

#[test]
fn sign_in_failures_keep_the_agents_reason() {
    let fixture = fixture("reject", json!({}));
    let sign_in = Arc::new(SignIn::default());
    sign_in
        .start(
            &fixture.state,
            "fake",
            "client",
            Some("login"),
            |_: &str| true,
            |_: &str| unreachable!(),
        )
        .unwrap();
    let state = settled(&sign_in, "fake", "client", &["starting", "verifying"]);
    assert_eq!(
        state["message"],
        "The ACP agent could not complete sign-in. Token expired"
    );

    sign_in
        .start(
            &fixture.state,
            "fake",
            "client",
            Some("missing"),
            |_: &str| true,
            |_: &str| unreachable!(),
        )
        .unwrap();
    let state = settled(&sign_in, "fake", "client", &["starting", "verifying"]);
    assert_eq!(
        state["message"],
        "The provider did not advertise this sign-in method."
    );
}

#[test]
fn cancelling_stops_a_pending_sign_in() {
    let fixture = fixture("hang", json!({}));
    let sign_in = Arc::new(SignIn::default());
    let flow = sign_in
        .start(
            &fixture.state,
            "fake",
            "client",
            None,
            |_: &str| true,
            |_: &str| unreachable!(),
        )
        .unwrap();
    let flow = flow["flowId"].as_str().unwrap().to_owned();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !calls(&fixture.log)
        .iter()
        .any(|call| call.starts_with("authenticate"))
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        sign_in.cancel("fake", "other", &flow).unwrap_err(),
        ("respond", INACTIVE.to_owned())
    );
    assert_eq!(
        sign_in.cancel("fake", "client", &flow).unwrap()["phase"],
        "cancelled"
    );
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(sign_in.view("fake", "client")["phase"], "cancelled");
    assert!(
        sign_in
            .start(
                &fixture.state,
                "fake",
                "client",
                None,
                |_: &str| true,
                |_: &str| {}
            )
            .is_ok()
    );
}

#[test]
fn logout_asks_the_agent_to_sign_out() {
    let fixture = fixture("ok", json!({}));
    let sign_in = SignIn::default();
    let changed = AtomicBool::new(false);
    crate::provider_status::acp_auth_state::set(&fixture.state, "fake", true);
    let state = sign_in
        .logout(
            &fixture.state,
            "fake",
            |_: &str| true,
            |_: &str| changed.store(true, Ordering::SeqCst),
        )
        .unwrap();
    assert_eq!(
        (state["phase"].as_str(), state["message"].as_str()),
        (Some("idle"), Some("Signed out."))
    );
    assert!(changed.load(Ordering::SeqCst));
    assert!(!crate::provider_status::acp_auth_state::get(
        &fixture.state,
        "fake"
    ));
    assert_eq!(calls(&fixture.log), ["logout"]);

    assert_eq!(
        sign_in
            .logout(
                &fixture.state,
                "fake",
                |_: &str| false,
                |_: &str| unreachable!()
            )
            .unwrap_err(),
        ("stopSessions", STOP_FAILED.to_owned())
    );
    assert_eq!(
        sign_in.view("fake", "")["message"],
        "Could not sign out. Try again."
    );

    let fixture = super::tests::fixture("nologout", json!({}));
    assert_eq!(
        sign_in
            .logout(
                &fixture.state,
                "fake",
                |_: &str| true,
                |_: &str| unreachable!()
            )
            .unwrap_err()
            .1,
        "This ACP agent could not sign out. It may not advertise logout support. ACP agent does not advertise logout support"
    );
}

#[test]
fn instances_of_one_agent_refuse_concurrent_changes() {
    let registry = |agent: &str| json!({"driver":"acpRegistry","config":{"source":"registry","agentId":agent}});
    let fixture = fixture(
        "ok",
        json!({"a":registry("devin"),"b":registry(" devin "),"c":registry("other")}),
    );
    let sign_in = Arc::new(SignIn::default());
    sign_in.with_slot("b", |slot| slot.operation = Operation::Auth);
    let refused = |operation: &'static str| Err((operation, SHARED.to_owned()));
    assert_eq!(
        sign_in.start(
            &fixture.state,
            "a",
            "client",
            None,
            |_: &str| true,
            |_: &str| {}
        ),
        refused("start")
    );
    assert_eq!(
        sign_in.logout(&fixture.state, "a", |_: &str| true, |_: &str| {}),
        refused("logout")
    );
    assert_eq!(sign_in.view("a", "client")["phase"], "idle");

    // Another agent, and a local command, are their own bindings.
    let stopped = Mutex::new(Vec::new());
    let stop = |id: &str| {
        stopped.lock().unwrap().push(id.to_owned());
        false
    };
    assert_eq!(
        sign_in
            .logout(&fixture.state, "c", stop, |_: &str| {})
            .unwrap_err()
            .0,
        "stopSessions"
    );
    assert_eq!(*stopped.lock().unwrap(), ["c"]);
    let settings = crate::serve::rpc_config::get_settings(&fixture.state);
    assert_eq!(sharing(&settings, "fake"), ["fake"]);
    let mut shared = sharing(&settings, "a");
    shared.sort();
    assert_eq!(shared, ["a", "b"]);
}

#[test]
fn shared_sign_in_changes_reset_the_other_instances() {
    let sign_in = SignIn::default();
    sign_in.with_slot("b", |slot| {
        slot.update(json!({"phase":"succeeded","message":"Sign-in complete.","methods":[1]}))
    });
    let shared = ["a".to_owned(), "b".to_owned()];
    sign_in.stop_shared("a", &shared, &|_: &str| true).unwrap();
    let state = sign_in.view("b", "");
    assert_eq!(
        (state["phase"].as_str(), state["message"].as_str()),
        (
            Some("idle"),
            Some("This provider's shared sign-in changed.")
        )
    );
    assert_eq!(state["methods"], json!([1]));
}

#[test]
fn agent_reasons_are_appended_like_node() {
    assert_eq!(append("Failed.", "  "), "Failed.");
    assert_eq!(append("Failed", "why"), "Failed. why");
    let long = append("Failed.", &"x".repeat(600));
    assert!(long.ends_with('…') && long.chars().count() == "Failed. ".len() + MAX_REASON + 1);
}

/// Starts a URL sign-in and waits until the agent's request is shown.
fn waiting_for_consent(fixture: &Fixture) -> (Arc<SignIn>, String) {
    let sign_in = Arc::new(SignIn::default());
    let started = sign_in
        .start(
            &fixture.state,
            "fake",
            "client",
            None,
            |_: &str| true,
            |_: &str| {},
        )
        .unwrap();
    let state = settled(&sign_in, "fake", "client", &["starting"]);
    assert_eq!(state["phase"], "waiting", "{state}");
    assert_eq!(state["message"], "Complete sign-in to continue.");
    assert_eq!(state["authorizationUrl"], "https://login.test/x");
    assert_eq!(
        state["interaction"],
        json!({"type":"browser","id":"el1","url":"https://login.test/x","requiresConsent":true})
    );
    assert!(sign_in.view("fake", "other")["interaction"].is_null());
    (sign_in, started["flowId"].as_str().unwrap().to_owned())
}

#[test]
fn an_accepted_url_sign_in_completes() {
    let fixture = fixture("url", json!({}));
    let (sign_in, flow) = waiting_for_consent(&fixture);
    let accept = json!({"type":"browser","action":"accept"});
    assert_eq!(
        sign_in
            .respond("fake", "other", &flow, "el1", &accept)
            .unwrap_err(),
        ("respond", INACTIVE.to_owned())
    );
    assert_eq!(
        sign_in
            .respond("fake", "client", &flow, "el2", &accept)
            .unwrap_err(),
        ("respond", UNAVAILABLE.to_owned())
    );
    let terminal = json!({"type":"terminal","data":"y"});
    assert_eq!(
        sign_in
            .respond("fake", "client", &flow, "el1", &terminal)
            .unwrap_err(),
        ("respond", UNAVAILABLE.to_owned())
    );
    sign_in
        .respond("fake", "client", &flow, "el1", &accept)
        .unwrap();

    let state = settled(&sign_in, "fake", "client", &["waiting", "verifying"]);
    assert_eq!(
        (state["phase"].as_str(), state["interaction"].is_null()),
        (Some("succeeded"), true)
    );
    assert_eq!(
        calls(&fixture.log),
        ["authenticate login", "elicitation accept", "session/new"]
    );
}

#[test]
fn a_declined_url_sign_in_fails_with_the_agent_reason() {
    let fixture = fixture("url", json!({}));
    let (sign_in, flow) = waiting_for_consent(&fixture);
    let decline = json!({"type":"browser","action":"decline"});
    sign_in
        .respond("fake", "client", &flow, "el1", &decline)
        .unwrap();

    let state = settled(&sign_in, "fake", "client", &["waiting"]);
    assert_eq!(
        (state["phase"].as_str(), state["message"].as_str()),
        (
            Some("failed"),
            Some("The ACP agent could not complete sign-in. Declined")
        )
    );
    assert_eq!(
        calls(&fixture.log),
        ["authenticate login", "elicitation decline"]
    );
}

#[test]
fn cancelling_declines_a_waiting_url_sign_in() {
    let fixture = fixture("url", json!({}));
    let (sign_in, flow) = waiting_for_consent(&fixture);
    sign_in.cancel("fake", "client", &flow).unwrap();
    assert_eq!(
        sign_in
            .respond(
                "fake",
                "client",
                &flow,
                "el1",
                &json!({"type":"browser","action":"accept"})
            )
            .unwrap_err(),
        ("respond", INACTIVE.to_owned())
    );
    assert_eq!(sign_in.view("fake", "client")["phase"], "cancelled");
}

/// Waits until the flow's state satisfies `done`.
fn until(sign_in: &SignIn, done: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let state = sign_in.view("fake", "client");
        if done(&state) {
            return state;
        }
        assert!(Instant::now() < deadline, "{state}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Starts the terminal method and waits for its login to prompt.
fn waiting_at_the_terminal(fixture: &Fixture, changed: Arc<AtomicBool>) -> (Arc<SignIn>, String) {
    let sign_in = Arc::new(SignIn::default());
    let started = sign_in
        .start(
            &fixture.state,
            "fake",
            "client",
            Some("shell"),
            |_: &str| true,
            move |_: &str| changed.store(true, Ordering::SeqCst),
        )
        .unwrap();
    let state = until(&sign_in, |state| {
        state["interaction"]["output"]
            .as_str()
            .is_some_and(|output| output.contains("Enter code:"))
    });
    assert_eq!(
        (state["phase"].as_str(), state["interaction"]["id"].as_str()),
        (Some("waiting"), Some("terminal"))
    );
    let output = state["interaction"]["output"].as_str().unwrap();
    assert!(
        state["interaction"]["outputOffset"].as_u64().unwrap()
            >= output.encode_utf16().count() as u64
    );
    assert!(sign_in.view("fake", "other")["interaction"].is_null());
    (sign_in, started["flowId"].as_str().unwrap().to_owned())
}

#[test]
fn terminal_sign_in_types_into_the_login_then_verifies_with_a_fresh_agent() {
    let fixture = fixture("ok", json!({}));
    let changed = Arc::new(AtomicBool::new(false));
    let (sign_in, flow) = waiting_at_the_terminal(&fixture, changed.clone());
    let browser = json!({"type":"browser","action":"accept"});
    assert_eq!(
        sign_in
            .respond("fake", "client", &flow, "terminal", &browser)
            .unwrap_err(),
        ("respond", UNAVAILABLE.to_owned())
    );
    let typed = json!({"type":"terminal","data":"123\r","size":{"cols":100,"rows":30}});
    sign_in
        .respond("fake", "client", &flow, "terminal", &typed)
        .unwrap();

    let state = settled(&sign_in, "fake", "client", &["waiting", "verifying"]);
    assert_eq!(
        (state["phase"].as_str(), state["interaction"].is_null()),
        (Some("succeeded"), true),
        "{state}"
    );
    assert_eq!(calls(&fixture.log), ["login 123 yes", "session/new"]);
    assert!(changed.load(Ordering::SeqCst));
}

#[test]
fn a_failed_terminal_login_reports_its_last_lines() {
    let fixture = fixture("ok", json!({}));
    let changed = Arc::new(AtomicBool::new(false));
    let (sign_in, flow) = waiting_at_the_terminal(&fixture, changed.clone());
    let typed = json!({"type":"terminal","data":"999\r"});
    sign_in
        .respond("fake", "client", &flow, "terminal", &typed)
        .unwrap();

    let state = settled(&sign_in, "fake", "client", &["waiting"]);
    let message = state["message"].as_str().unwrap();
    assert_eq!(state["phase"], "failed", "{state}");
    assert!(
        message.starts_with("The provider login command did not finish successfully. ")
            && message.ends_with("Wrong code"),
        "{message}"
    );
    assert_eq!(calls(&fixture.log), ["login 999 yes"]);
    assert!(!changed.load(Ordering::SeqCst));
    assert_eq!(
        sign_in
            .respond("fake", "client", &flow, "terminal", &typed)
            .unwrap_err(),
        ("respond", INACTIVE.to_owned())
    );
}

#[test]
fn cancelling_ends_the_terminal_login() {
    let fixture = fixture("ok", json!({}));
    let changed = Arc::new(AtomicBool::new(false));
    let (sign_in, flow) = waiting_at_the_terminal(&fixture, changed.clone());
    sign_in.cancel("fake", "client", &flow).unwrap();
    let typed = json!({"type":"terminal","data":"123\r"});
    assert_eq!(
        sign_in
            .respond("fake", "client", &flow, "terminal", &typed)
            .unwrap_err(),
        ("respond", INACTIVE.to_owned())
    );
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(sign_in.view("fake", "client")["phase"], "cancelled");
    assert!(calls(&fixture.log).is_empty());
    assert!(!changed.load(Ordering::SeqCst));
}
