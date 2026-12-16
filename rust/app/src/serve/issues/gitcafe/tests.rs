use super::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::sync::{Arc, Mutex};

type Sent = Arc<Mutex<Vec<String>>>;

/// A GitCafe that answers by path, keeping what it was asked.
fn fake(
    answer: impl Fn(&str) -> Result<Value, Failure> + Sync,
) -> (impl Fn(&str, Value) -> Result<Value, Failure> + Sync, Sent) {
    let sent = Sent::default();
    let log = sent.clone();
    let api = move |path: &str, _: Value| {
        log.lock().unwrap().push(path.to_owned());
        Ok(answer(path)?.to_string().into())
    };
    (api, sent)
}

fn issue(number: u64) -> Value {
    json!({"number":number,"title":"Broken","description":"Steps","stateType":"canceled",
        "author":{"kind":"local","actorId":"1","handle":"ann","displayName":"Ann",
            "avatarUrl":"/a.png","bot":true},
        "createdAt":"2026-01-01T00:00:00.000Z","updatedAt":"2026-01-02T00:00:00.000Z",
        "closedAt":"2026-01-02T00:00:00.000Z","labels":[{"name":"Bug","color":null}],
        "assignees":[{"actor":{"kind":"unavailable"}}]})
}

#[test]
fn a_listing_narrows_by_one_label_id_and_matches_the_rest_on_rows() {
    let (api, sent) = fake(|path| {
        Ok(match path {
            "/auth/principal" => json!({"actorId":"a1","handle":"me"}),
            path if path.contains("/labels") => {
                json!({"items":[{"id":"l1","name":"bug"}],"next":null})
            }
            _ => json!({"items":[issue(1)],"next":"n2"}),
        })
    });
    let input = json!({"state":"closed","involvement":"authored","labels":["bug"],
        "sort":"created"});
    let (entries, next) = list(&api, "git.cafe", "a/b", &input, None, 500).unwrap();
    assert_eq!(next, "n2");
    assert_eq!(
        entries[0]["state"],
        json!({"category":"closed","name":"Canceled","closeReason":"canceled"})
    );
    assert_eq!(entries[0]["author"]["avatarUrl"], "https://git.cafe/a.png");
    assert_eq!(entries[0]["author"]["isBot"], true);
    assert_eq!(entries[0]["assignees"], json!([]));
    assert_eq!(
        sent.lock().unwrap().last().unwrap(),
        "/repos/a/b/issues/?limit=100&sort=created&direction=desc&statuses=closed&author=a1&labels=l1"
    );
    // A label the repository lacks means no rows, and a repeated cursor ends the listing.
    let none = list(&api, "git.cafe", "a/b", &json!({"labels":["ui"]}), None, 5).unwrap();
    assert!(none.0.is_empty());
    let after = json!("n2");
    let (_, next) = list(&api, "git.cafe", "a/b", &json!({}), Some(&after), 5).unwrap();
    assert_eq!(next, Value::Null);
    assert!(list(&api, "git.cafe", "a/..", &json!({}), None, 5).is_err());
}

#[test]
fn a_detail_stands_without_comments_and_nothing_is_written() {
    let (api, sent) = fake(|path| {
        if path.contains("/comments/") {
            return Err(failure("failed", "no"));
        }
        Ok(issue(1))
    });
    let found = detail(&api, "git.cafe", "a/b", "1").unwrap();
    assert_eq!(found["commentsUnavailable"], true);
    assert_eq!(found["comments"], json!([]));
    assert_eq!(found["body"], "Steps");
    assert_eq!(
        detail(&api, "git.cafe", "a/b", "01").unwrap_err().reason,
        "not-found"
    );
    let before = sent.lock().unwrap().len();
    for name in [
        "create",
        "comment",
        "update",
        "setState",
        "react",
        "templates",
    ] {
        assert!(run(name, "git.cafe", "a/b", &json!({"key":"1"}), &api).is_err());
    }
    assert_eq!(sent.lock().unwrap().len(), before);
}

#[test]
fn a_token_stays_with_its_host() {
    assert_eq!(
        environment_token("git.cafe", None, Some(" t ")),
        Some("t".into())
    );
    assert_eq!(environment_token("staging.git.cafe", None, Some("t")), None);
    assert_eq!(
        environment_token(
            "staging.git.cafe",
            Some("https://staging.git.cafe/api"),
            Some("t")
        ),
        Some("t".into())
    );
    assert_eq!(password("username=x\npassword=abc\n"), Some("abc".into()));
    let refused = api(Path::new("."), "evil.test")("/auth/principal", json!({}));
    assert_eq!(refused.unwrap_err().reason, "failed");
}

/// Answers each connection with the next response, and returns what was asked.
pub(in crate::serve::issues) fn server(
    responses: Vec<String>,
) -> (String, std::thread::JoinHandle<Vec<String>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let served = std::thread::spawn(move || {
        responses
            .iter()
            .map(|response| {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let (mut asked, mut length) = (String::new(), 0);
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let line = line.trim_end();
                    if line.is_empty() {
                        break;
                    }
                    let lower = line.to_ascii_lowercase();
                    if let Some(n) = lower.strip_prefix("content-length: ") {
                        length = n.parse().unwrap();
                    }
                    asked.push_str(&lower);
                    asked.push('\n');
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                asked.push_str(&String::from_utf8(body).unwrap());
                stream.write_all(response.as_bytes()).unwrap();
                asked
            })
            .collect()
    });
    (origin, served)
}

pub(in crate::serve::issues) fn reply(status: u16, headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status} X\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// A CLI that runs one of two scripts, named without the extension Windows adds.
pub(in crate::serve::issues) fn fake_cli(dir: &Path, name: &str, sh: &str, cmd: &str) -> String {
    let path = dir.join(name);
    #[cfg(windows)]
    {
        let _ = sh;
        let script = format!("@echo off\r\n{cmd}\r\n");
        std::fs::write(path.with_extension("cmd"), script).unwrap();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = cmd;
        std::fs::write(&path, format!("#!/bin/sh\n{sh}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path.display().to_string()
}

#[test]
fn a_read_carries_the_token_only_below_the_api() {
    let (origin, served) = server(vec![
        reply(301, "Location: /api/repos/a/c\r\n", ""),
        reply(200, "", "{}"),
    ]);
    assert_eq!(get(&origin, "t", "/repos/a/b").unwrap(), "{}");
    let asked = served.join().unwrap();
    assert!(asked[0].starts_with("get /api/repos/a/b http/1.1\n"));
    assert!(asked[1].starts_with("get /api/repos/a/c http/1.1\n"));
    for header in [
        "authorization: bearer t\n",
        "accept: application/json\n",
        "user-agent: t3code\n",
    ] {
        assert!(asked[1].contains(header), "{header}");
    }
    for elsewhere in ["/login", "http://elsewhere.test/api/x"] {
        let location = format!("Location: {elsewhere}\r\n");
        let (origin, served) = server(vec![reply(302, &location, "")]);
        let refused = get(&origin, "t", "/repos/a/b").unwrap_err();
        assert_eq!(refused.detail, "GitCafe answered HTTP 302.");
        served.join().unwrap();
    }
}

#[test]
fn a_refusal_keeps_its_status_and_its_own_words() {
    for (status, body, reason, detail) in [
        (401, r#"{"title":"Sign in"}"#, "unauthenticated", "Sign in"),
        (404, r#"{"detail":"No\n  such"}"#, "not-found", "No such"),
        (429, "", "rate-limited", "GitCafe answered HTTP 429."),
        (403, "<html>", "failed", "GitCafe answered HTTP 403."),
    ] {
        let (origin, served) = server(vec![reply(status, "", body)]);
        let refused = get(&origin, "t", "/x").unwrap_err();
        assert_eq!((refused.reason, refused.detail.as_str()), (reason, detail));
        served.join().unwrap();
    }
    let (origin, served) = server(Vec::new());
    served.join().unwrap();
    let gone = get(&origin, "t", "/x").unwrap_err();
    assert_eq!(gone.detail, "Could not reach GitCafe.");
}

#[test]
fn settings_then_the_environment_then_the_cli_hand_over_a_token() {
    let dir = tempfile::tempdir().unwrap();
    let save = |token: Value| {
        let settings = json!({"sourceControlHosts":{"gitcafe":{"token":token}}});
        std::fs::write(dir.path().join("settings.json"), settings.to_string()).unwrap();
    };
    let asked = std::cell::Cell::new(0);
    let ask = || {
        asked.set(asked.get() + 1);
        Ok(format!("cli{}", asked.get()))
    };
    let env = |name: &str| (name == "CAFE_TOKEN").then(|| "env".to_owned());
    let none = |_: &str| None;
    let read =
        |host: &str, env: &dyn Fn(&str) -> Option<String>| token_from(dir.path(), host, env, &ask);
    save("saved".into());
    assert_eq!(read("git.cafe", &env).unwrap(), "saved");
    // The saved token is git.cafe's alone.
    assert_eq!(read("staging.git.cafe", &env).unwrap(), "cli1");
    save(json!({"provider":"gone"}));
    assert_eq!(
        read("git.cafe", &env).unwrap_err().reason,
        "unauthenticated"
    );
    save("".into());
    assert_eq!(read("git.cafe", &env).unwrap(), "env");
    assert_eq!(read("git.cafe", &none).unwrap(), "cli2");
    assert_eq!(read("git.cafe", &none).unwrap(), "cli2");
    tokens().remove("git.cafe");
    assert_eq!(read("git.cafe", &none).unwrap(), "cli3");
    // A port names another server.
    let ported = environment_token("git.cafe", Some("git.cafe:8443"), Some("t"));
    assert_eq!(ported, None);
}

#[test]
fn cafe_hands_over_its_credential_through_the_helper() {
    let dir = tempfile::tempdir().unwrap();
    let cli = |name: &str, sh: &str, cmd: &str| fake_cli(dir.path(), name, sh, cmd);
    let good = cli(
        "cafe",
        "asked=$(cat)\necho \"password=$CAFE_NO_UPDATE_CHECK $* \"$asked",
        // `set /p` loses the second line of piped input.
        "setlocal enabledelayedexpansion\r\nfor /f \"delims=\" %%l in ('findstr \"^\"') do set \"got=!got! %%l\"\r\necho password=%CAFE_NO_UPDATE_CHECK% %*!got!",
    );
    assert_eq!(
        cli_token(&good, "git.cafe", &|| false).unwrap(),
        "1 auth http credential --host https://git.cafe/api get protocol=https host=git.cafe"
    );
    for (name, sh, cmd) in [
        ("signed-out", "exit 1", "exit /b 1"),
        ("silent", "echo username=x", "echo username=x"),
    ] {
        let refused = cli_token(&cli(name, sh, cmd), "git.cafe", &|| false).unwrap_err();
        assert_eq!(refused.reason, "unauthenticated", "{name}");
    }
    let absent = dir.path().join("absent").display().to_string();
    assert_eq!(
        cli_token(&absent, "git.cafe", &|| false)
            .unwrap_err()
            .reason,
        "missing-tool"
    );
}

#[test]
fn a_read_keeps_the_eight_million_byte_limit() {
    let body = "a".repeat(BODY_LIMIT as usize + 1);
    let (origin, served) = server(vec![reply(200, "", &body)]);
    assert_eq!(get(&origin, "t", "/x").unwrap().len(), BODY_LIMIT as usize);
    served.join().unwrap();
}
