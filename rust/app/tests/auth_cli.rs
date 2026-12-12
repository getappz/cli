use serde_json::Value;
use std::{
    path::Path,
    process::{Command, Output},
};
use tempfile::tempdir;
fn run(base: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_appz-code"))
        .arg("auth")
        .args(args)
        .env("T3CODE_HOME", base)
        .env("HOME", base)
        .env("USERPROFILE", base)
        .env("PATH", "")
        .output()
        .unwrap()
}
fn output(base: &Path, args: &[&str]) -> String {
    let o = run(base, args);
    assert!(
        o.status.success(),
        "{:?}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8(o.stdout).unwrap()
}
fn json(base: &Path, args: &[&str]) -> Value {
    serde_json::from_str(&output(base, args)).unwrap()
}
#[test]
fn issue_list_revoke_and_device_trust_on_temporary_state() {
    let tmp = tempdir().unwrap();
    let base = tmp.path();
    let p = json(
        base,
        &[
            "pairing",
            "create",
            "--ttl",
            "15 minutes",
            "--scope",
            "orchestration:read",
            "--label",
            "Sample",
            "--base-url",
            "https://example.test/anything",
            "--json",
        ],
    );
    assert!(
        p["pairUrl"]
            .as_str()
            .unwrap()
            .starts_with("https://example.test/pair#token=")
    );
    let listed = json(base, &["pairing", "list", "--json"]);
    assert_eq!(listed[0]["id"], p["id"]);
    assert!(listed[0].get("credential").is_none());
    output(base, &["pairing", "revoke", p["id"].as_str().unwrap()]);
    assert_eq!(
        json(base, &["pairing", "list", "--json"]),
        serde_json::json!([])
    );
    let issued = json(
        base,
        &[
            "session",
            "issue",
            "--label",
            "runner",
            "--scope",
            "orchestration:read",
            "--json",
        ],
    );
    assert_eq!(issued["client"]["deviceType"], "bot");
    assert_eq!(issued["subject"], "cli-issued-session");
    let listed = json(base, &["session", "list", "--json"]);
    assert_eq!(listed[0]["sessionId"], issued["sessionId"]);
    assert!(listed[0].get("token").is_none());
    let db = rusqlite::Connection::open(base.join("userdata/statev2.sqlite")).unwrap();
    db.execute("INSERT INTO auth_pairing_links(id,credential,method,scopes,subject,created_at,expires_at,proof_key_thumbprint,requires_connect_approval,requested_client_json) VALUES('req','dummy','one-time-token','[]','one-time-token','2025-01-01','2099-01-01','ABCDEFGHxyz',1,'{\"deviceType\":\"mobile\",\"label\":\"Phone\"}')",[]).unwrap();
    let list = json(base, &["connect-device", "list", "--json"]);
    let code = list["waiting"][0]["verificationCode"].as_str().unwrap();
    assert_eq!(code, "2345-6789");
    output(base, &["connect-device", "approve", code]);
    assert_eq!(
        json(base, &["connect-device", "list", "--json"])["trusted"][0]["client"]["label"],
        "Phone"
    );
    db.execute(
        "UPDATE auth_sessions SET proof_key_thumbprint='ABCDEFGHxyz' WHERE session_id=?",
        [issued["sessionId"].as_str().unwrap()],
    )
    .unwrap();
    output(
        base,
        &["session", "revoke", issued["sessionId"].as_str().unwrap()],
    );
    assert_eq!(
        json(base, &["connect-device", "list", "--json"]),
        serde_json::json!({"waiting":[],"trusted":[]})
    );
    assert_eq!(
        json(base, &["session", "list", "--json"]),
        serde_json::json!([])
    );
}
#[test]
fn bearer_authenticates_and_live_revocation_prevents_ticket_use() {
    use std::{
        io::Read,
        net::TcpListener,
        process::{Child, Stdio},
        time::{Duration, Instant},
    };
    struct Server(Child);
    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let home = tempdir().unwrap();
    let base = home.path();
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut server = Server(
        Command::new(env!("CARGO_BIN_EXE_appz-code"))
            .args([
                "serve",
                "--host",
                "127.0.0.1",
                "--port",
                &port.to_string(),
                "--no-browser",
                "--base-dir",
            ])
            .arg(base)
            .env("PATH", "")
            .env("HOME", base)
            .env("USERPROFILE", base)
            .env("T3CODE_HOME", base)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let end = Instant::now() + Duration::from_secs(20);
    while !base.join("userdata/server-runtime.json").is_file() {
        assert!(Instant::now() < end && server.0.try_wait().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(30))
    }
    let v = json(
        base,
        &[
            "session",
            "issue",
            "--scope",
            "orchestration:read",
            "--json",
        ],
    );
    let bearer = format!("Bearer {}", v["token"].as_str().unwrap());
    let url = format!("http://127.0.0.1:{port}/api/auth/session");
    let get = || -> Value {
        let mut raw = String::new();
        ureq::get(&url)
            .set("Authorization", &bearer)
            .call()
            .unwrap()
            .into_reader()
            .read_to_string(&mut raw)
            .unwrap();
        serde_json::from_str(&raw).unwrap()
    };
    assert_eq!(get()["authenticated"], true);
    for (path, body) in [
        (
            "/api/projects/design",
            serde_json::json!({"action":"clear","projectId":"unused"}),
        ),
        (
            "/api/design/turn",
            serde_json::json!({"design":true,"type":"message.dispatch"}),
        ),
    ] {
        let response = ureq::post(&format!("http://127.0.0.1:{port}{path}"))
            .set("Authorization", &bearer)
            .set("Content-Type", "application/json")
            .send_string(&body.to_string());
        assert!(matches!(response, Err(ureq::Error::Status(403, _))));
    }
    let ticket = format!("http://127.0.0.1:{port}/api/auth/websocket-ticket/rpc");
    assert_eq!(
        ureq::post(&ticket)
            .set("Authorization", &bearer)
            .call()
            .unwrap()
            .status(),
        200
    );
    output(
        base,
        &["session", "revoke", v["sessionId"].as_str().unwrap()],
    );
    assert!(matches!(
        ureq::post(&ticket).set("Authorization", &bearer).call(),
        Err(ureq::Error::Status(401, _))
    ));
}
