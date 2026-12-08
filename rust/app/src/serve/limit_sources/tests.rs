use super::*;

#[test]
fn quota_schema_strips_unknown_fields_and_checks_ranges() {
    let mut response = json!({"version":1,"accounts":[{
        "id":" demo ","label":" Demo account ","secret":"never-forward",
        "windows":[{"id":"weekly","kind":"weekly","label":"Weekly","usedPercent":42,"secret":"never-forward"}]
    }]});
    assert_eq!(
        quota_accounts(&response),
        Some(json!([{"id":"demo","label":"Demo account",
        "windows":[{"id":"weekly","kind":"weekly","label":"Weekly","usedPercent":42}]}]))
    );
    response["accounts"][0]["windows"][0]["usedPercent"] = 101.into();
    assert!(quota_accounts(&response).is_none());
}

#[test]
fn source_settings_keep_credentials_out_of_config() {
    let saved = json!({"usageLimitSources":{
        "hub":{"kind":"cliproxy","url":"https://hub.invalid/management.html","managementKey":"secret"},
        "quota":{"kind":"http","url":"https://quota.invalid/","managementKey":"secret"},
        "invalid":{"kind":"http","url":"http://user:secret@"}
    }});
    let settings = client_settings(&saved);
    assert_eq!(settings["hub"]["managementKey"], REDACTED);
    assert_eq!(settings["quota"]["managementKey"], REDACTED);
    assert_eq!(settings["invalid"]["url"], "invalid");
    assert!(valid_url("ftp://hub.invalid/").is_none());
    assert!(valid_url("http://embedded:secret@hub.invalid/").is_none());
}

#[test]
fn malformed_hub_url_without_a_key_keeps_its_settings_and_reports_missing_key() {
    let dir = tempfile::tempdir().unwrap();
    let source = json!({"kind":"cliproxy","url":"localhost:8317","managementKey":""});
    let saved = json!({"usageLimitSources":{"hub":source}});
    assert_eq!(client_settings(&saved)["hub"]["url"], "localhost:8317");
    let snapshot = read_source(dir.path(), "hub", &source);
    assert_eq!(snapshot["label"], "hub");
    assert_eq!(snapshot["error"], CREDENTIAL_MISSING);
    assert!(snapshot.get("endpoint").is_none());
}

fn request(listener: &std::net::TcpListener, response: &str) -> String {
    use std::io::{BufRead, BufReader, Read, Write};
    let (mut stream, _) = listener.accept().unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut reader = BufReader::new(&stream);
    let mut headers = String::new();
    loop {
        let mut line = String::new();
        assert!(reader.read_line(&mut line).unwrap() > 0);
        if line == "\r\n" {
            break;
        }
        headers.push_str(&line);
    }
    let size = headers
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().unwrap())
        })
        .unwrap_or(0);
    let mut body = vec![0; size];
    reader.read_exact(&mut body).unwrap();
    write!(stream, "{response}").unwrap();
    headers + &String::from_utf8(body).unwrap()
}

fn response(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

#[test]
fn http_source_uses_node_saved_token_and_refuses_redirects() {
    let dir = tempfile::tempdir().unwrap();
    let secrets = dir.path().join("secrets");
    fs::create_dir(&secrets).unwrap();
    fs::write(
        secrets.join("usage-limit-source-cXVvdGE.bin"),
        "fixture-token",
    )
    .unwrap();
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let other = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let redirect = format!(
        "HTTP/1.1 302 Found\r\nLocation: http://{}/private\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        other.local_addr().unwrap()
    );
    let worker = std::thread::spawn(move || {
        let first = request(&listener, &response(r#"{"version":1,"accounts":[]}"#));
        let second = request(&listener, &redirect);
        for request in [first, second] {
            let request = request.to_ascii_lowercase();
            assert!(request.starts_with("get /quota http/1.1"));
            assert!(request.contains("accept: application/json"));
            assert!(request.contains("authorization: bearer fixture-token"));
        }
    });
    let source =
        json!({"kind":"http","url":format!("http://{address}/quota"),"managementKey":REDACTED});
    let first = read_source(dir.path(), "quota", &source);
    let second = read_source(dir.path(), "quota", &source);
    worker.join().unwrap();
    assert_eq!(first["quotaAccounts"], json!([]));
    assert_eq!(second["error"], "Could not read the HTTP quota source.");
    other.set_nonblocking(true).unwrap();
    assert_eq!(
        other.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn pooled_claude_source_uses_management_routes_and_reports_unread_providers() {
    let dir = tempfile::tempdir().unwrap();
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let worker = std::thread::spawn(move || {
        let files = response(
            r#"{"files":[{"id":"claude.json","auth_index":"a","provider":"claude","email":"fixture@example.invalid"},{"id":"other","auth_index":"b","provider":"unsupported"}]}"#,
        );
        let first = request(&listener, &files);
        assert!(first.starts_with("GET /prefix/v0/management/auth-files "));
        let provider = response(&json!({"status_code":200,"body":r#"{"five_hour":{"utilization":42,"resets_at":"2026-12-08T02:00:00Z"}}"#}).to_string());
        let second = request(&listener, &provider);
        assert!(second.starts_with("POST /prefix/v0/management/api-call "));
        assert!(second.contains("https://api.anthropic.com/api/oauth/usage"));
        assert!(second.contains("Bearer $TOKEN$"));
        let third = request(
            &listener,
            &response(r#"{"models":[{"id":"claude-fixture"}]}"#),
        );
        assert!(third.starts_with("GET /prefix/v0/management/auth-files/models?name=claude.json "));
    });
    let source = json!({"kind":"cliproxy","url":format!("http://{address}/prefix/management.html"),
        "managementKey":"fixture-token"});
    let snapshot = read_source(dir.path(), "hub", &source);
    worker.join().unwrap();
    assert_eq!(snapshot["origin"], format!("http://{address}"));
    assert_eq!(snapshot["endpoint"], format!("http://{address}/prefix"));
    assert_eq!(snapshot["unreadProviders"], json!(["unsupported"]));
    let account = &snapshot["accounts"][0];
    assert_eq!(account["driver"], "claudeAgent");
    assert_eq!(account["models"], json!(["claude-fixture"]));
    assert_eq!(account["usageLimits"]["windows"][0]["usedPercent"], 42.0);
}

#[test]
fn invalid_claude_hub_payload_is_a_failed_probe() {
    let dir = tempfile::tempdir().unwrap();
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let worker = std::thread::spawn(move || {
        request(
            &listener,
            &response(r#"{"files":[{"id":"claude.json","auth_index":"a","provider":"claude"}]}"#),
        );
        request(
            &listener,
            &response(
                &json!({"status_code":200,"body":r#"{"five_hour":{"utilization":"unexpected","resets_at":null}}"#})
                    .to_string(),
            ),
        );
        request(&listener, &response(r#"{"models":[]}"#));
    });
    let source = json!({"kind":"cliproxy","url":format!("http://{address}"),
        "managementKey":"fixture-token"});
    let snapshot = read_source(dir.path(), "hub", &source);
    worker.join().unwrap();
    assert_eq!(
        snapshot["accounts"][0]["usageLimits"]["unavailable"],
        json!({"reason":"probeFailed","message":"The hub could not read this account's usage."})
    );
}

#[test]
fn source_setting_edits_store_secrets_and_bind_redacted_echoes_to_the_endpoint() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("settings.json");
    let mut saved = json!({});
    let source =
        |url: &str, key: &str| json!({"hub":{"kind":"cliproxy","url":url,"managementKey":key}});
    let original = "https://hub.invalid/management.html";
    let mut changes = SecretChanges::default();
    changes
        .patch(dir.path(), &mut saved, &source(original, "fixture-token"))
        .unwrap();
    changes
        .commit(&target, saved.to_string().as_bytes())
        .unwrap();
    assert!(
        !fs::read_to_string(&target)
            .unwrap()
            .contains("fixture-token")
    );
    assert_eq!(
        credentials(dir.path(), "hub", &saved["usageLimitSources"]["hub"]).unwrap(),
        "fixture-token"
    );

    let mut changes = SecretChanges::default();
    assert!(
        changes
            .patch(dir.path(), &mut saved, &source(original, REDACTED))
            .is_some()
    );
    assert!(
        changes
            .patch(
                dir.path(),
                &mut saved,
                &source("https://elsewhere.invalid", REDACTED)
            )
            .is_none()
    );
    assert!(
        changes
            .patch(
                dir.path(),
                &mut saved,
                &source("http://user:password@hub.invalid", "")
            )
            .is_none()
    );
    assert_eq!(saved["usageLimitSources"]["hub"]["url"], original);

    changes
        .patch(dir.path(), &mut saved, &json!({"hub":null}))
        .unwrap();
    changes
        .commit(&target, saved.to_string().as_bytes())
        .unwrap();
    assert!(saved["usageLimitSources"].as_object().unwrap().is_empty());
    assert!(!settings::secret_path(dir.path(), "hub").exists());
}
