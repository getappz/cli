use serde_json::{Value, json};
use std::{
    fs,
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
struct Host {
    child: Child,
    base: PathBuf,
    url: String,
}
impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
impl Host {
    fn start(base: &Path, label: &str) -> Self {
        let state = base.join("userdata");
        fs::create_dir_all(&state).unwrap();
        fs::write(
            state.join("settings.json"),
            r#"{"linkedEnvironmentsEnabled":true}"#,
        )
        .unwrap();
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut child = cli(base)
            .args([
                "serve",
                "--port",
                &port.to_string(),
                "--host",
                "127.0.0.1",
                "--no-browser",
            ])
            .env("T3CODE_ENVIRONMENT_LABEL", label)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while !state.join("server-runtime.json").exists() {
            assert!(deadline > Instant::now() && child.try_wait().unwrap().is_none());
            std::thread::sleep(Duration::from_millis(25))
        }
        Self {
            child,
            base: base.into(),
            url: format!("http://127.0.0.1:{port}"),
        }
    }
    fn run(&self, args: &[&str]) -> String {
        let o = cli(&self.base).args(args).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8(o.stdout).unwrap()
    }
    fn credential(&self, scope: Option<&str>) -> String {
        let mut args = vec!["auth", "pairing", "create", "--json"];
        if let Some(s) = scope {
            args.extend(["--scope", s])
        }
        let v: Value = serde_json::from_str(&self.run(&args)).unwrap();
        v["credential"].as_str().unwrap().to_string()
    }
}
fn cli(base: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_appz-code"));
    c.env("HOME", base)
        .env("USERPROFILE", base)
        .env("T3CODE_HOME", base)
        .env("PATH", "");
    c
}
#[test]
fn link_reach_and_revoke_between_two_standalone_servers() {
    let tmp = tempfile::tempdir().unwrap();
    let a = Host::start(&tmp.path().join("a"), "Machine A");
    let b = Host::start(&tmp.path().join("b"), "Machine B");
    let read = b.credential(Some("orchestration:read"));
    let own = a.credential(Some("orchestration:read"));
    for code in [own.clone(), format!(" {} ", own.to_ascii_lowercase())] {
        let refused = cli(&a.base)
            .args([
                "environment",
                "link",
                &b.url,
                "--pairing-code",
                &code,
                "--access",
                "read-only",
            ])
            .output()
            .unwrap();
        assert!(!refused.status.success());
        let message = String::from_utf8_lossy(&refused.stderr);
        assert!(message.contains("created on this environment"), "{message}");
    }
    let peer_db = rusqlite::Connection::open(b.base.join("userdata/statev2.sqlite")).unwrap();
    peer_db
        .execute(
            "UPDATE auth_pairing_links SET proof_key_thumbprint='device-key' WHERE credential=?",
            [&read],
        )
        .unwrap();
    assert!(
        !cli(&a.base)
            .args([
                "environment",
                "link",
                &b.url,
                "--pairing-code",
                &read,
                "--access",
                "read-only"
            ])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(
        peer_db
            .query_row(
                "SELECT consumed_at IS NULL FROM auth_pairing_links WHERE credential=?",
                [&read],
                |r| r.get::<_, bool>(0)
            )
            .unwrap()
    );
    peer_db
        .execute(
            "UPDATE auth_pairing_links SET proof_key_thumbprint=NULL WHERE credential=?",
            [&read],
        )
        .unwrap();
    let insufficient = cli(&a.base)
        .args([
            "environment",
            "link",
            &b.url,
            "--pairing-code",
            &read,
            "--access",
            "full-access",
        ])
        .output()
        .unwrap();
    assert!(!insufficient.status.success());
    let line = a.run(&[
        "environment",
        "link",
        &b.url,
        "--pairing-code",
        &read,
        "--access",
        "read-only",
    ]);
    assert!(line.contains("Linked Machine B"));
    let listed: Value = serde_json::from_str(&a.run(&["environment", "list", "--json"])).unwrap();
    assert_eq!(listed[0]["status"], "reachable");
    // Policy that locks linking off stops the probe and says why.
    let policy = tmp.path().join("policy.json");
    fs::write(&policy, r#"{"schemaVersion":1,"organization":"Example Corp","settings":{"linkedEnvironmentsEnabled":{"value":false,"locked":true}}}"#).unwrap();
    let denied = cli(&a.base)
        .env("T3CODE_DEV_MANAGED_POLICY_PATH", &policy)
        .args(["environment", "list", "--json"])
        .output()
        .unwrap();
    assert!(
        denied.status.success(),
        "{}",
        String::from_utf8_lossy(&denied.stderr)
    );
    let denied: Value = serde_json::from_slice(&denied.stdout).unwrap();
    assert_eq!(denied[0]["status"], "unreachable", "{denied}");
    assert_eq!(
        denied[0]["lastError"],
        "Example Corp's policy does not allow linked environments."
    );
    let db = rusqlite::Connection::open(a.base.join("userdata/statev2.sqlite")).unwrap();
    let secret: String = db
        .query_row("SELECT secret_name FROM peer_environment_links", [], |r| {
            r.get(0)
        })
        .unwrap();
    let path = a
        .base
        .join("userdata/secrets")
        .join(format!("{secret}.bin"));
    let token = fs::read_to_string(&path).unwrap();
    // Without its token a link can make no call, so only linking again helps.
    fs::remove_file(&path).unwrap();
    let lost: Value = serde_json::from_str(&a.run(&["environment", "list", "--json"])).unwrap();
    assert_eq!(lost[0]["status"], "expired", "{lost}");
    fs::write(&path, &token).unwrap();
    let auth = format!("Bearer {token}");
    let mcp = |payload: Value| {
        ureq::post(&format!("{}/mcp", b.url))
            .set("Authorization", &auth)
            .set("Content-Type", "application/json")
            .set("Accept", "application/json, text/event-stream")
            .send_bytes(&serde_json::to_vec(&payload).unwrap())
    };
    // Nearly spent, as after weeks of use: this call renews it and says until when.
    let session = "SELECT expires_at FROM auth_sessions WHERE subject='mcp-client'";
    let soon: String = peer_db
        .query_row(
            "SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now','+5 days')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    peer_db
        .execute(
            "UPDATE auth_sessions SET expires_at=? WHERE subject='mcp-client'",
            [&soon],
        )
        .unwrap();
    let response = mcp(json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}})).unwrap();
    let renewed: String = peer_db.query_row(session, [], |r| r.get(0)).unwrap();
    assert!(renewed > soon, "{renewed}");
    assert_eq!(
        response.header("t3-link-expires-at"),
        Some(renewed.as_str())
    );
    let tools = response.into_string().unwrap();
    assert!(tools.contains("t3_project_list"));
    assert!(!tools.contains("t3_thread_new"));
    assert!(
        !cli(&a.base)
            .args([
                "environment",
                "link",
                &b.url,
                "--pairing-code",
                &read,
                "--access",
                "read-only"
            ])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(
        a.run(&[
            "environment",
            "unlink",
            listed[0]["environmentId"].as_str().unwrap()
        ])
        .contains("ended its session there")
    );
    assert!(!path.exists());
    assert!(matches!(
        mcp(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})),
        Err(ureq::Error::Status(401, _))
    ));
    let empty: Value = serde_json::from_str(&a.run(&["environment", "list", "--json"])).unwrap();
    assert_eq!(empty, json!([]));
}

#[test]
fn failed_pkce_verification_cannot_mint_or_replay_a_grant() {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
    use sha2::{Digest, Sha256};
    let tmp = tempfile::tempdir().unwrap();
    let b = Host::start(tmp.path(), "target");
    let redirect = "http://127.0.0.1/t3code-peer-link";
    let verifier = "a".repeat(43);
    let post = |endpoint: &str, v: Value| -> Value {
        let r = ureq::post(&format!("{}{endpoint}", b.url))
            .set("Content-Type", "application/json")
            .send_bytes(&serde_json::to_vec(&v).unwrap())
            .unwrap();
        serde_json::from_str(&r.into_string().unwrap()).unwrap()
    };
    let registration = post(
        "/oauth/mcp/register",
        json!({"client_name":"Appz Studio · test","redirect_uris":[redirect],"software_id":"t3code-peer-link"}),
    );
    assert_eq!(
        registration["software_id"], "t3code-peer-link",
        "{registration}"
    );
    let cid = registration["client_id"].as_str().unwrap();
    let resource = format!("{}/mcp", b.url);
    let pairing = b.credential(Some("orchestration:read"));
    let approval = post(
        "/oauth/mcp/decision",
        json!({"authorization":{"response_type":"code","client_id":cid,"redirect_uri":redirect,"code_challenge":B64.encode(Sha256::digest(verifier.as_bytes())),"code_challenge_method":"S256","state":"state","resource":resource},"decision":{"_tag":"pairing-code","access":"read-only","code":pairing}}),
    );
    let link = url::Url::parse(approval["redirectTo"].as_str().unwrap()).unwrap();
    let code = link
        .query_pairs()
        .find(|(k, _)| k == "code")
        .unwrap()
        .1
        .to_string();
    for supplied in [&"x".repeat(43), &verifier] {
        let result = ureq::post(&format!("{}/oauth/mcp/token", b.url)).send_form(&[
            ("grant_type", "authorization_code"),
            ("client_id", cid),
            ("redirect_uri", redirect),
            ("code", &code),
            ("code_verifier", supplied),
            ("resource", &resource),
        ]);
        assert!(matches!(result, Err(ureq::Error::Status(400, _))));
    }
    let db = rusqlite::Connection::open(tmp.path().join("userdata/statev2.sqlite")).unwrap();
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM auth_sessions WHERE subject='mcp-client'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
}

#[test]
fn linking_that_is_off_on_either_machine_explains_headless_setup() {
    let tmp = tempfile::tempdir().unwrap();
    let a = Host::start(&tmp.path().join("a"), "Machine A");
    let b = Host::start(&tmp.path().join("b"), "Machine B");
    let code = b.credential(Some("orchestration:read"));
    let refusal = || {
        let output = cli(&a.base)
            .args([
                "environment",
                "link",
                &b.url,
                "--pairing-code",
                &code,
                "--access",
                "read-only",
            ])
            .output()
            .unwrap();
        assert!(!output.status.success());
        String::from_utf8_lossy(&output.stderr)
            .trim_end()
            .to_owned()
    };
    let off = |host: &Host| {
        fs::write(
            host.base.join("userdata/settings.json"),
            r#"{"linkedEnvironmentsEnabled":false}"#,
        )
        .unwrap()
    };
    off(&b);
    assert_eq!(
        refusal(),
        r#"The peer refused to register this environment: Linked environments is off on that machine. Turn it on in its Settings → Labs, or without a desktop, set "linkedEnvironmentsEnabled": true in userdata/settings.json in its T3 home (~/.t3 by default). Both linked machines need it on."#
    );
    off(&a);
    assert_eq!(
        refusal(),
        r#"Linked environments is off on this machine. Turn it on in Settings → Labs, or without a desktop, set "linkedEnvironmentsEnabled": true in userdata/settings.json in the T3 home (~/.t3 by default). Both linked machines need it on."#
    );
}

#[test]
fn a_refused_pairing_code_reports_node_s_reason() {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
    use sha2::{Digest, Sha256};
    let tmp = tempfile::tempdir().unwrap();
    let b = Host::start(tmp.path(), "target");
    let redirect = "http://127.0.0.1/t3code-peer-link";
    let post = |endpoint: &str, body: Value| {
        ureq::post(&format!("{}{endpoint}", b.url))
            .set("Content-Type", "application/json")
            .send_bytes(&serde_json::to_vec(&body).unwrap())
    };
    let registration: Value = serde_json::from_reader(
        post("/oauth/mcp/register", json!({"client_name":"Appz Studio · test","redirect_uris":[redirect],"software_id":"t3code-peer-link"}))
            .unwrap()
            .into_reader(),
    )
    .unwrap();
    let cid = registration["client_id"].as_str().unwrap();
    let challenge = B64.encode(Sha256::digest("a".repeat(43).as_bytes()));
    // Node answers 400 with its AuthMcpApprovalError, which the linking side shows.
    let decide = |code: &str, access: &str| -> (u16, Value) {
        let reply = post(
            "/oauth/mcp/decision",
            json!({
                "authorization":{"response_type":"code","client_id":cid,"redirect_uri":redirect,"code_challenge":challenge,"code_challenge_method":"S256","state":"state","resource":format!("{}/mcp", b.url)},
                "decision":{"_tag":"pairing-code","access":access,"code":code}
            }),
        );
        let reply = match reply {
            Ok(r) => r,
            Err(ureq::Error::Status(_, r)) => r,
            Err(e) => panic!("{e}"),
        };
        (
            reply.status(),
            serde_json::from_reader(reply.into_reader()).unwrap(),
        )
    };
    let refused = |message: &str| {
        (
            400,
            json!({"_tag":"AuthMcpApprovalError","message":message}),
        )
    };
    let code = b.credential(Some("orchestration:read"));
    assert_eq!(
        decide(&code, "full-access"),
        refused(
            "That pairing code cannot grant this access. It has not been used, so choose an access level it grants, or create a code with the standard scopes."
        )
    );
    // The refused code was not spent, so a level it grants still approves, typed in groups.
    let grouped = format!("{}-{} {}", &code[..4], &code[4..8], &code[8..]).to_lowercase();
    let approved = decide(&grouped, "read-only");
    assert_eq!(approved.0, 200, "{}", approved.1);
    let used = refused("That pairing code is unknown, expired, or already used.");
    assert_eq!(decide(&code, "read-only"), used);
    assert_eq!(decide("not-a-code", "read-only"), used);
    assert_eq!(
        decide("auto-23456789ABCD", "auto"),
        refused("Linking needs a plain pairing code, not an app approval code.")
    );
}
