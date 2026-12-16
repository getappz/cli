use super::super::gitcafe::tests::{fake_cli, reply, server};
use super::*;
use std::sync::{Arc, Mutex};

type Sent = Arc<Mutex<Vec<(String, Value)>>>;

/// A Source that answers by path, keeping what it was asked.
fn fake(
    answer: impl Fn(&str) -> Value + Sync,
) -> (impl Fn(&str, Value) -> Result<Value, Failure> + Sync, Sent) {
    let sent = Sent::default();
    let log = sent.clone();
    let api = move |path: &str, options: Value| {
        log.lock().unwrap().push((path.to_owned(), options));
        Ok(answer(path).to_string().into())
    };
    (api, sent)
}

fn issue(number: u64, state: &str) -> Value {
    json!({"number":number,"title":"Broken","state":state,"author":"ann",
        "createdAt":number * 1000,"labels":["bug"],"assignees":[{"username":"me"}]})
}

#[test]
fn open_and_closed_merge_newest_first_across_pages_without_loss() {
    let (api, _) = fake(|path| {
        let second = path.contains("cursor=p2");
        match (path.contains("state=open"), second) {
            (true, false) => json!({"items":[issue(9,"open"),issue(7,"open")],"next":"p2"}),
            (true, true) => json!({"items":[issue(3,"open")],"next":null}),
            _ => json!({"items":[issue(8,"closed"),issue(2,"closed")],"next":null}),
        }
    });
    let mut cursor = Value::Null;
    let mut seen = Vec::new();
    for _ in 0..5 {
        let (entries, next) = list(&api, "a/b", &json!({}), None, Some(&cursor), 2).unwrap();
        seen.extend(
            entries
                .iter()
                .map(|e| e["key"].as_str().unwrap().to_owned()),
        );
        cursor = next;
        if cursor.is_null() {
            break;
        }
    }
    assert_eq!(seen, ["9", "8", "7", "3", "2"]);
    assert_eq!(cursor, Value::Null);
}

#[test]
fn a_detail_keeps_visible_entries_and_writes_go_to_their_own_routes() {
    let (api, sent) = fake(|path| match path {
        "/user" => json!({"username":"me"}),
        "/repos/a/b/issues" => json!({"number":4}),
        _ => {
            let mut found = issue(4, "open");
            found["timeline"] = json!([
                {"id":1,"comment":"hi","author":"ann","at":5000},
                {"id":2,"comment":"spam","at":6000,"moderation":"hidden"},
                {"event":"linked_from","actor":"bo","at":7000},
                {"event":"pinned","at":8000}]);
            found["next"] = json!("more");
            found["fixedBy"] = json!([{"number":5,"title":" ","state":"merged"}]);
            found
        }
    });
    let found = detail(&api, "a/b", "4").unwrap();
    assert_eq!(found["updatedAt"], "1970-01-01T00:00:08.000Z");
    assert_eq!(found["comments"].as_array().unwrap().len(), 1);
    assert_eq!(found["events"][0]["kind"], "referenced");
    assert_eq!(found["commentsCursor"], "more");
    assert_eq!(found["linkedPullRequests"][0]["title"], "#5");

    sent.lock().unwrap().clear();
    let input = json!({"title":"T","body":" ","labels":["bug"],"assignees":[]});
    run("create", "a/b", &input, &api).unwrap();
    let writes: Vec<Value> = sent
        .lock()
        .unwrap()
        .iter()
        .map(|(path, o)| json!([path, o["method"], o["body"]]))
        .collect();
    assert_eq!(
        writes,
        [
            json!(["/repos/a/b/issues", "POST", {"title":"T"}]),
            json!(["/repos/a/b/issues/4/labels", "PUT", {"labels":["bug"]}]),
        ]
    );
    assert!(run("comment", "a/b", &json!({"key":"../x","body":"b"}), &api).is_err());
}

#[test]
fn an_issue_url_is_sources_own_and_the_token_stays_there() {
    assert_eq!(
        parse_url("https://source.tanstack.com/@TanStack/router/issues/3"),
        Some((HOST.into(), "tanstack/router".into(), 3))
    );
    assert_eq!(parse_url("https://evil.test/@a/b/issues/3"), None);
    let refused = api(Path::new("."), "evil.test")("/user", json!({}));
    assert_eq!(refused.unwrap_err().reason, "failed");
}

#[test]
fn a_write_keeps_its_method_and_body_only_where_the_redirect_does() {
    let options = json!({"method":"POST","body":{"title":"T"}});
    let (origin, served) = server(vec![
        reply(307, "Location: /api/v1/repos/a/c/issues\r\n", ""),
        reply(200, "", "{}"),
    ]);
    let answer = send(&origin, "t", "/repos/a/b/issues", &options);
    assert_eq!(answer.unwrap(), "{}");
    let asked = served.join().unwrap();
    assert!(asked[1].starts_with("post /api/v1/repos/a/c/issues http/1.1\n"));
    assert!(asked[1].contains("content-type: application/json\n"));
    assert!(asked[1].contains("authorization: bearer t\n"));
    assert!(asked[1].ends_with(r#"{"title":"T"}"#));
    let moved = reply(303, "Location: /api/v1/repos/a/c/issues\r\n", "");
    let (origin, served) = server(vec![moved]);
    let refused = send(&origin, "t", "/repos/a/b/issues", &options).unwrap_err();
    assert_eq!(refused.detail, "TanStack Source answered HTTP 303.");
    served.join().unwrap();
}

#[test]
fn a_refused_call_says_why_and_when_to_retry() {
    for (status, body, reason, detail) in [
        (
            401,
            r#"{"message":"Sign in"}"#,
            "unauthenticated",
            "Sign in",
        ),
        (
            403,
            r#"{"error":"Read only","message":"x"}"#,
            "failed",
            "Read only",
        ),
        (404, "", "not-found", "TanStack Source answered HTTP 404."),
        (
            429,
            "",
            "rate-limited",
            "TanStack Source answered HTTP 429.",
        ),
    ] {
        let (origin, served) = server(vec![reply(status, "Retry-After: 60\r\n", body)]);
        let refused = send(&origin, "t", "/user", &json!({})).unwrap_err();
        assert_eq!((refused.reason, refused.detail.as_str()), (reason, detail));
        assert_eq!(refused.retry_at.is_some(), status == 429);
        served.join().unwrap();
    }
}

#[test]
fn the_saved_token_then_src_token_then_the_chosen_login_answer() {
    let dir = tempfile::tempdir().unwrap();
    let save = |settings: Value| {
        let settings = json!({"sourceControlHosts":{TRACKER:settings}});
        std::fs::write(dir.path().join("settings.json"), settings.to_string()).unwrap();
    };
    let asked = std::cell::RefCell::new(Vec::new());
    let ask = |account: Option<&str>| {
        asked.borrow_mut().push(account.map(str::to_owned));
        match account {
            Some(_) => Err(failure("unauthenticated", "gone")),
            None => Ok("cli".to_owned()),
        }
    };
    let env = |name: &str| (name == "SRC_TOKEN").then(|| " env ".to_owned());
    let elsewhere = |name: &str| Some(format!("{name}.test"));
    let read = |env: &dyn Fn(&str) -> Option<String>| token_from(dir.path(), env, &ask);
    save(json!({"tokens":{HOST:" saved "}}));
    assert_eq!(read(&env).unwrap(), "saved");
    save(json!({"tokens":{HOST:"saved"},"hosts":{HOST:{"enabled":false}}}));
    assert_eq!(read(&env).unwrap_err().reason, "unauthenticated");
    save(json!({"tokens":{HOST:{"provider":"gone"}}}));
    assert_eq!(read(&env).unwrap_err().reason, "unauthenticated");
    save(json!({"hosts":{HOST:{"account":" gone-account "}}}));
    assert_eq!(read(&env).unwrap(), "env");
    assert!(asked.borrow().is_empty());
    // Another host's SRC_TOKEN stays there, and a lost account falls back to src's own.
    assert_eq!(read(&elsewhere).unwrap(), "cli");
    assert_eq!(read(&elsewhere).unwrap(), "cli");
    assert_eq!(*asked.borrow(), [Some("gone-account".to_owned()), None]);
}

#[test]
fn src_is_asked_for_the_chosen_accounts_token() {
    let dir = tempfile::tempdir().unwrap();
    let cli = |name: &str, sh: &str, cmd: &str| fake_cli(dir.path(), name, sh, cmd);
    let good = cli(
        "src",
        "echo \"$SRC_NO_TELEMETRY $*\"",
        "echo %SRC_NO_TELEMETRY% %*",
    );
    assert_eq!(
        cli_token(&good, Some("ann"), &|| false).unwrap(),
        "1 auth token --hostname source.tanstack.com --user ann"
    );
    for (name, sh, cmd) in [
        ("signed-out", "exit 1", "exit /b 1"),
        ("silent", "true", "rem"),
    ] {
        let refused = cli_token(&cli(name, sh, cmd), None, &|| false).unwrap_err();
        assert_eq!(refused.reason, "unauthenticated", "{name}");
    }
    let absent = dir.path().join("absent").display().to_string();
    assert_eq!(
        cli_token(&absent, None, &|| false).unwrap_err().reason,
        "missing-tool"
    );
}
