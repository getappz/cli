//! How a dead login, an API key and a bad key are reported.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;

/// Answers like api.appz.dev: `session` is a login, `key` an org API key,
/// anything else is refused.
fn api() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut req = Vec::new();
            let mut buf = [0; 1024];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buf) {
                    Ok(n) if n > 0 => req.extend_from_slice(&buf[..n]),
                    _ => break,
                }
            }
            let req = String::from_utf8_lossy(&req);
            let session = req.contains("Bearer session\r\n");
            let key = req.contains("Bearer key\r\n");
            let (status, body) = if req.contains("/api/auth/get-session") {
                let user = r#"{"user":{"email":"a@b.co"},"session":{"activeOrganizationId":"o1"}}"#;
                (200, if session { user } else { "null" })
            } else if session || (key && req.contains("/v0/")) {
                (200, "[]")
            } else {
                (401, r#"{"error":"unauthorized"}"#)
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    url
}

/// Run `appz` with `login` stored and `key` in `APPZ_TOKEN`; stdout + stderr.
fn appz(login: Option<&str>, key: Option<&str>, args: &[&str]) -> String {
    let home = tempfile::tempdir().unwrap();
    if let Some(token) = login {
        let dir = home.path().join(".appz");
        std::fs::create_dir(&dir).unwrap();
        let auth = serde_json::json!({ "token": token, "email": "old@b.co" });
        std::fs::write(dir.join("auth.json"), auth.to_string()).unwrap();
    }
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_appz"));
    cmd.current_dir(home.path())
        .env("APPZ_VAULT_HOME_OVERRIDE", home.path())
        .env("APPZ_VAULT_KEYRING", "off")
        .env("APPZ_API_URL", api())
        .env_remove("APPZ_TEAM_ID")
        .env_remove("APPZ_TOKEN");
    if let Some(key) = key {
        cmd.env("APPZ_TOKEN", key);
    }
    let out = cmd.args(args).output().unwrap();
    String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned()
}

#[test]
fn whoami_reports_an_expired_login() {
    let out = appz(Some("dead"), None, &["whoami"]);
    assert!(
        out.contains("your login has expired. Run `appz login`"),
        "{out}"
    );
    let out = appz(Some("dead"), None, &["--json", "whoami"]);
    assert!(out.contains(r#""authenticated":false"#), "{out}");
}

#[test]
fn whoami_tells_users_keys_and_bad_keys_apart() {
    let out = appz(Some("session"), None, &["whoami"]);
    assert!(out.contains("a@b.co") && out.contains("o1"), "{out}");
    let out = appz(Some("dead"), Some("key"), &["whoami"]);
    assert!(
        out.contains("acts for a team") && !out.contains("old@b.co"),
        "{out}"
    );
    let out = appz(None, Some("bad"), &["whoami"]);
    assert!(out.contains("APPZ_TOKEN was rejected"), "{out}");
}

#[test]
fn team_ls_names_the_credential_that_failed() {
    let out = appz(Some("dead"), None, &["team", "ls"]);
    assert!(out.contains("your login has expired"), "{out}");
    assert!(!out.contains("APPZ_TOKEN"), "{out}");
    let out = appz(None, Some("key"), &["team", "ls"]);
    assert!(
        out.contains("team commands need your login session"),
        "{out}"
    );
}

#[test]
fn every_command_picks_the_token_in_the_same_order() {
    for cmd in [&["whoami"][..], &["project", "ls"], &["env", "cloud", "ls"]] {
        let run = |login, key, flag: Option<&str>| {
            let mut args = cmd.to_vec();
            args.extend(flag.iter().flat_map(|t| ["--token", t]));
            appz(login, key, &args)
        };
        let rejected = |out: &str| out.contains("rejected") || out.contains("expired");
        let out = run(Some("session"), Some("bad"), None);
        assert!(rejected(&out), "APPZ_TOKEN beats the login, {cmd:?}: {out}");
        let out = run(Some("session"), Some("key"), Some("bad"));
        assert!(rejected(&out), "--token beats APPZ_TOKEN, {cmd:?}: {out}");
        let out = run(Some("dead"), Some("bad"), Some("key"));
        assert!(!rejected(&out), "--token is used, {cmd:?}: {out}");
        let out = run(Some("session"), None, None);
        assert!(!rejected(&out), "the login is the fallback, {cmd:?}: {out}");
    }
}

#[test]
fn an_empty_token_flag_is_an_error() {
    let out = appz(Some("session"), None, &["whoami", "--token", ""]);
    assert!(out.contains("--token"), "{out}");
}
