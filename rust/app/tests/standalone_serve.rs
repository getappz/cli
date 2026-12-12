use serde_json::Value;
use std::{
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn request(port: u16, path: &str, method: &str) -> (u16, Vec<u8>) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(4)))
        .unwrap();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut bytes = vec![];
    stream.read_to_end(&mut bytes).unwrap();
    let sep = bytes.windows(4).position(|s| s == b"\r\n\r\n").unwrap();
    let code = std::str::from_utf8(&bytes[..sep])
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (code, bytes[sep + 4..].to_vec())
}

#[test]
fn starts_standalone_with_packaged_assets_and_no_node() {
    let temp = tempfile::tempdir().unwrap();
    let isolated = temp.path();
    let executable = isolated.join(if cfg!(windows) {
        "appz-code.exe"
    } else {
        "appz-code"
    });
    fs::copy(env!("CARGO_BIN_EXE_appz-code"), &executable).unwrap();
    let public = isolated.join("client");
    fs::create_dir_all(public.join("assets")).unwrap();
    fs::write(public.join("index.html"), "<html>standalone</html>").unwrap();
    fs::write(public.join("assets/application.js"), "fixture-js").unwrap();
    let base = isolated.join("home");
    let version = env!("CARGO_PKG_VERSION");
    let outcome = serde_json::json!({
        "id": "update-fixture", "fromVersion": "0.0.1",
        "targetVersion": version, "status": "committed"
    });
    let runtime_dir = base.join("runtime");
    fs::create_dir_all(&runtime_dir).unwrap();
    let mut recorded = outcome.clone();
    recorded["dbPath"] = "must not be published".into();
    fs::write(
        runtime_dir.join("service-state.json"),
        serde_json::json!({"protocol": 4, "activeVersion": version, "update": recorded})
            .to_string(),
    )
    .unwrap();
    let pinned = runtime_dir.join("standalone").join(version);
    fs::create_dir_all(&pinned).unwrap();
    fs::hard_link(&executable, pinned.join(executable.file_name().unwrap())).unwrap();
    let reservation = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = reservation.local_addr().unwrap().port();
    drop(reservation);
    let launch = |exe: &Path| {
        let mut cmd = Command::new(exe);
        cmd.args(["serve", "--port", &port.to_string(), "--base-dir"])
            .arg(&base)
            .args(["--host", "127.0.0.1", "--no-browser"])
            .env("PATH", "")
            .env("T3CODE_HOME", &base)
            .env("HOME", &base)
            .env("USERPROFILE", &base)
            .env("T3CODE_ENVIRONMENT_LABEL", "Rust fixture")
            .env("T3CODE_NATIVE_SERVICE_LAUNCHER", "1")
            .current_dir(isolated)
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        cmd
    };
    let mut server = Server(launch(&executable).spawn().unwrap());
    let state = base.join("userdata");
    let runtime = state.join("server-runtime.json");
    let end = Instant::now() + Duration::from_secs(20);
    while !runtime.exists() {
        assert!(
            server.0.try_wait().unwrap().is_none(),
            "server exited before readiness"
        );
        assert!(Instant::now() < end, "server failed to publish readiness");
        thread::sleep(Duration::from_millis(30));
    }
    let published: Value = serde_json::from_slice(&fs::read(&runtime).unwrap()).unwrap();
    assert_eq!(published["pid"], server.0.id());
    assert_eq!(published["port"], port);
    assert!(
        !launch(&executable)
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    );
    let (code, body) = request(port, "/.well-known/t3/environment", "GET");
    assert_eq!(code, 200);
    let descriptor: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(descriptor["label"], "Rust fixture");
    assert_eq!(
        descriptor["environmentId"],
        fs::read_to_string(state.join("environment-id"))
            .unwrap()
            .trim()
    );
    let db = rusqlite::Connection::open_with_flags(
        state.join("statev2.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let head: i64 = db
        .query_row(
            "SELECT max(migration_id) FROM effect_sql_migrations",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(descriptor["databaseMigration"], head);
    assert!(head >= 127);
    assert_eq!(
        request(port, "/", "GET"),
        (200, b"<html>standalone</html>".to_vec())
    );
    assert_eq!(
        request(port, "/assets/application.js", "GET"),
        (200, b"fixture-js".to_vec())
    );
    assert_eq!(
        request(port, "/assets/application.js", "HEAD"),
        (200, vec![])
    );
    assert_eq!(
        request(port, "/%2e%2e/userdata/statev2.sqlite", "GET").0,
        404
    );
    let session: Value =
        serde_json::from_slice(&request(port, "/api/auth/session", "GET").1).unwrap();
    assert_eq!(session["authenticated"], false);
    for (method, path) in [
        ("POST", "/api/auth/websocket-ticket/rpc"),
        ("GET", "/ws?orchestrationProtocol=2"),
        ("GET", "/mcp"),
    ] {
        assert_eq!(request(port, path, method).0, 401, "{path}");
    }
    assert_eq!(request(port, "/oauth/token", "POST").0, 415);
    assert_eq!(request(port, "/ws", "GET").0, 426);
    let workflow = || {
        Command::new(&executable)
            .args(["workflow", "store", "list", "--json", "--base-dir"])
            .arg(&base)
            .env("PATH", "")
            .env("T3CODE_HOME", &base)
            .output()
            .unwrap()
    };
    let disabled = workflow();
    assert!(!disabled.status.success());
    assert!(
        String::from_utf8_lossy(&disabled.stderr).contains("Workflows are off on this server"),
        "{}",
        String::from_utf8_lossy(&disabled.stderr)
    );
    fs::write(state.join("settings.json"), r#"{"workflowsEnabled":true}"#).unwrap();
    let empty = workflow();
    assert!(
        empty.status.success(),
        "{}",
        String::from_utf8_lossy(&empty.stderr)
    );
    assert_eq!(empty.stdout, b"[]\n");
    let writer = rusqlite::Connection::open(state.join("statev2.sqlite")).unwrap();
    writer.execute_batch("INSERT INTO workflow_runs
        (run_id, workflow, idempotency_key, version, engine_tag, title, status, tags_json,
         subject_key, started_at, updated_at, ended_at)
        VALUES ('run-1', 'review', 'key-1', 1, 'review-v1', 'Review', 'completed', '[\"release\"]', 'item-1', '2026-12-04', '2026-12-04', '2026-12-04'),
               ('run-2', 'review', 'key-2', 1, 'review-v1', 'Skip', 'skipped', '[]', NULL, '2026-12-05', '2026-12-05', '2026-12-05');
        INSERT INTO workflow_steps (run_id, name, kind, status, attempts, result_json, started_at, ended_at)
        VALUES ('run-1', 'inspect', 'step', 'completed', 2, 'true', '2026-12-04', '2026-12-04'),
               ('run-1', 'pool', 'queue', 'running', 1, NULL, '2026-12-04', NULL);
        UPDATE workflow_steps SET thread_id = 'thread-1', environment_id = 'env-1' WHERE run_id = 'run-1' AND name = 'inspect';
        INSERT INTO workflow_run_references (run_id, kind, key, address_json, title, steps_json, origin, noted_at)
        VALUES ('run-1', 'issue', 'issue-1', '{}', 'Issue', '[]', 'step', '2026-12-04'),
               ('run-1', 'issue', '[\"github\",\"\",\"owner/repo\",\"7\"]', '{}', 'Issue identity', '[]', 'step', '2026-12-04'),
               ('run-2', 'pullRequest', '[\"github.com\",\"owner/repo\",8]', '{}', 'Pull request', '[]', 'step', '2026-12-05'),
               ('run-2', 'pullRequest', '[\"dev.azure.com\",\"org/project/_git/r%c3%a9po\",9]', '{}', 'Azure pull request', '[]', 'step', '2026-12-05'),
               ('run-2', 'pullRequest', '[\"forge.example:8443\",\"owner/repo\",10]', '{}', 'Forgejo pull request', '[]', 'step', '2026-12-05');
        INSERT INTO workflow_waits (run_id, name, workflow, token, schema_json, request_json, opened_at, signalled_at)
        VALUES ('run-1', 'review', 'review', 'token-1', '{}', '{\"kind\":\"review\"}', '2026-12-04', NULL),
               ('run-1', 'answered', 'review', 'token-2', '{}', '{\"kind\":\"review\"}', '2026-12-04', '2026-12-05'),
               ('run-1', 'wait', 'review', 'token-3', '{}', NULL, '2026-12-04', NULL);").unwrap();
    drop(writer);
    let list_runs = |filters: &[&str]| {
        let result = Command::new(&executable)
            .args(["workflow", "list", "--json", "--base-dir"])
            .arg(&base)
            .args(filters)
            .env("PATH", "")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        serde_json::from_slice::<Value>(&result.stdout).unwrap()
    };
    let default_runs = list_runs(&[]);
    assert_eq!(default_runs.as_array().unwrap().len(), 1);
    assert_eq!(default_runs[0]["runId"], "run-1");
    assert_eq!(default_runs[0]["tags"], serde_json::json!(["release"]));
    assert_eq!(list_runs(&["--status", "skipped"])[0]["runId"], "run-2");
    assert_eq!(
        list_runs(&["--tag", "release", "--subject", "item-1"]),
        default_runs
    );
    assert_eq!(list_runs(&["--subject", "issue-1"]), default_runs);
    assert_eq!(list_runs(&["--subject", "other"]), serde_json::json!([]));
    let questions = |kind| {
        let result = Command::new(&executable)
            .args(["workflow", "questions", "--json", "--base-dir"])
            .arg(&base)
            .args(["--kind", kind])
            .env("PATH", "")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        serde_json::from_slice::<Value>(&result.stdout).unwrap()
    };
    assert_eq!(
        questions("review"),
        serde_json::json!([{
            "runId":"run-1", "name":"review", "kind":"review", "request":{"kind":"review"},
            "askedAt":"2026-12-04", "thread":{"threadId":"thread-1","environmentId":"env-1"}
        }])
    );
    assert_eq!(questions("unknown"), serde_json::json!([]));
    let show_run = |run: &str| {
        Command::new(&executable)
            .args(["workflow", "show", run, "--json", "--base-dir"])
            .arg(&base)
            .env("PATH", "")
            .output()
            .unwrap()
    };
    let shown = show_run("run-1");
    assert!(
        shown.status.success(),
        "{}",
        String::from_utf8_lossy(&shown.stderr)
    );
    let shown: Value = serde_json::from_slice(&shown.stdout).unwrap();
    assert_eq!(shown["run"], default_runs[0]);
    assert_eq!(shown["steps"][0]["name"], "inspect");
    assert_eq!(shown["steps"][0]["attempts"], 2);
    assert_eq!(shown["steps"][0]["result"], true);
    assert_eq!(shown["steps"][1]["ahead"], 0);
    let missing = show_run("missing");
    assert!(!missing.status.success());
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("Workflow run missing was not found.")
    );
    let unrevoked: i64 = db
        .query_row(
            "SELECT count(*) FROM auth_sessions WHERE subject='mcp-client' AND revoked_at IS NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(unrevoked, 0);
    paired_workflow(&executable, &base, port, &descriptor, &outcome);

    drop(server);
    let restarted = Server(launch(&executable).spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(20);
    while serde_json::from_slice::<Value>(&fs::read(&runtime).unwrap_or_default())
        .ok()
        .is_none_or(|value| value["pid"] != restarted.0.id())
    {
        assert!(
            Instant::now() < deadline,
            "restarted server did not publish readiness"
        );
        thread::sleep(Duration::from_millis(30));
    }
    let session = Command::new(&executable)
        .args([
            "auth",
            "session",
            "issue",
            "--scope",
            "orchestration:read",
            "--token-only",
            "--base-dir",
        ])
        .arg(&base)
        .output()
        .unwrap();
    assert!(session.status.success());
    let token = std::str::from_utf8(&session.stdout).unwrap().trim();
    let header = format!("Authorization: Bearer {token}\r\n");
    let (status, _, delivered) = auth_request(
        port,
        "/api/delivered-files?threadId=shell-thread",
        "GET",
        &header,
        "",
    );
    assert_eq!(status, 200);
    let download = delivered["files"][0]["downloadUrl"].as_str().unwrap();
    assert_eq!(
        request(port, download, "GET"),
        (200, b"fixture report".to_vec())
    );
}

fn auth_request(
    port: u16,
    path: &str,
    method: &str,
    headers: &str,
    body: &str,
) -> (u16, String, Value) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    write!(stream,"{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{headers}\r\n{body}",body.len()).unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let (headers, body) = raw.split_once("\r\n\r\n").unwrap();
    (
        headers
            .split_ascii_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap(),
        headers.to_string(),
        serde_json::from_str(body).unwrap_or(Value::Null),
    )
}
fn paired_workflow(executable: &Path, base: &Path, port: u16, descriptor: &Value, outcome: &Value) {
    use tungstenite::{Message, connect};
    let output = Command::new(executable)
        .args([
            "pair",
            "--scope",
            "orchestration:read",
            "--scope",
            "settings:write",
            "--scope",
            "orchestration:operate",
            "--scope",
            "environment:maintain",
            "--base-dir",
        ])
        .arg(base)
        .env("PATH", "")
        .env("HOME", base)
        .env("USERPROFILE", base)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let output = String::from_utf8(output.stdout).unwrap();
    let code = output
        .lines()
        .find_map(|l| l.strip_prefix("Token: "))
        .unwrap();
    let body = serde_json::json!({"credential":code}).to_string();
    let exchange =
        |headers| auth_request(port, "/api/auth/browser-session", "POST", headers, &body);
    assert_eq!(exchange("Origin: http://elsewhere.invalid\r\n").0, 401);
    let (status, headers, state) = exchange("");
    assert_eq!(status, 200, "{state}");
    assert_eq!(exchange("").0, 401);
    let cookie = headers
        .lines()
        .find_map(|s| s.strip_prefix("set-cookie: "))
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let header = format!("Cookie: {cookie}\r\n");
    let (_, session_headers, session) = auth_request(port, "/api/auth/session", "GET", &header, "");
    // The cookie's lifetime follows the session, which each use keeps alive.
    assert!(
        session_headers.contains(&format!(
            "set-cookie: {cookie}; HttpOnly; Path=/; SameSite=Lax; Max-Age=2592000"
        )),
        "{session_headers}"
    );
    assert_eq!(
        session["permissions"],
        serde_json::json!([
            "orchestration:read",
            "settings:write",
            "orchestration:operate",
            "environment:maintain"
        ])
    );
    let ticket = |aud: &str| {
        let (status, _, body) = auth_request(
            port,
            &format!("/api/auth/websocket-ticket/{aud}"),
            "POST",
            &header,
            "",
        );
        assert_eq!(status, 200);
        body["ticket"].as_str().unwrap().to_string()
    };
    let url = |ticket: &str| {
        format!("ws://127.0.0.1:{port}/ws?orchestrationProtocol=2&wsTicket={ticket}")
    };
    assert!(connect(url(&ticket("media"))).is_err());
    let token = ticket("rpc");
    assert!(connect(url(&format!("{token}x"))).is_err());
    let (mut ws, _) = connect(url(&token)).unwrap();
    if let tungstenite::stream::MaybeTlsStream::Plain(stream) = ws.get_mut() {
        stream
            .set_read_timeout(Some(Duration::from_secs(4)))
            .unwrap();
    }
    let connected = || -> Vec<(String, bool)> {
        let output = Command::new(executable)
            .args(["auth", "session", "list", "--json", "--base-dir"])
            .arg(base)
            .env("PATH", "")
            .env("HOME", base)
            .env("USERPROFILE", base)
            .output()
            .unwrap();
        assert!(
            output.status.success() && output.stderr.is_empty(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let listed: Value = serde_json::from_slice(&output.stdout).unwrap();
        listed
            .as_array()
            .unwrap()
            .iter()
            .map(|v| {
                (
                    v["method"].as_str().unwrap().to_owned(),
                    v["connected"].as_bool().unwrap(),
                )
            })
            .collect()
    };
    // The CLI's own short session is gone by the time it lists.
    assert_eq!(connected(), [("browser-session-cookie".to_owned(), true)]);
    let text = Command::new(executable)
        .args(["auth", "session", "list", "--base-dir"])
        .arg(base)
        .env("PATH", "")
        .env("HOME", base)
        .env("USERPROFILE", base)
        .output()
        .unwrap();
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(
        text.lines().next().unwrap().ends_with(" connected"),
        "{text}"
    );
    // Listing other sessions takes access:read.
    assert_eq!(
        auth_request(port, "/api/auth/clients", "GET", &header, "").0,
        403
    );
    assert_eq!(
        auth_request(port, "/api/auth/clients", "GET", "", "").0,
        401
    );
    let config_request = |id, tag| {
        Message::Text(
            serde_json::json!({"_tag":"Request","id":id,"tag":tag,"payload":{},"headers":[]})
                .to_string()
                .into(),
        )
    };
    ws.send(config_request("lifecycle", "subscribeServerLifecycle"))
        .unwrap();
    let lifecycle: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(lifecycle["_tag"], "Chunk");
    assert_eq!(lifecycle["requestId"], "lifecycle");
    let events = lifecycle["values"].as_array().unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["type"], "welcome");
    assert_eq!(events[1]["type"], "ready");
    assert_eq!(events[0]["sequence"], 1);
    assert_eq!(events[1]["sequence"], 2);
    for event in events {
        assert_eq!(event["version"], 1);
        assert_eq!(&event["payload"]["environment"], descriptor);
    }
    let cwd = base.parent().unwrap();
    assert_eq!(
        Path::new(events[0]["payload"]["cwd"].as_str().unwrap())
            .canonicalize()
            .unwrap(),
        cwd.canonicalize().unwrap()
    );
    assert_eq!(
        events[0]["payload"]["projectName"],
        cwd.file_name().unwrap().to_str().unwrap()
    );
    chrono::DateTime::parse_from_rfc3339(events[1]["payload"]["at"].as_str().unwrap()).unwrap();
    assert_eq!(&events[1]["payload"]["updateOutcome"], outcome);
    ws.send(Message::Text(
        r#"{"_tag":"Ack","requestId":"lifecycle"}"#.into(),
    ))
    .unwrap();
    ws.send(Message::Text(
        r#"{"_tag":"Interrupt","requestId":"lifecycle"}"#.into(),
    ))
    .unwrap();
    let ended: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(ended["requestId"], "lifecycle");
    assert_eq!(ended["exit"]["cause"][0]["_tag"], "Interrupt");
    let version = env!("CARGO_PKG_VERSION");
    let state = base.join("runtime/service-state.json");
    let before = fs::read(&state).unwrap();
    let update_request = |id, tag, target, stage_only| {
        Message::Text(
            serde_json::json!({
                "_tag": "Request", "id": id, "tag": tag, "headers": [],
                "payload": {"targetVersion": target, "stageOnly": stage_only},
            })
            .to_string()
            .into(),
        )
    };
    ws.send(update_request(
        "update-invalid",
        "server.updateServer",
        "latest",
        true,
    ))
    .unwrap();
    let rejected: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(
        rejected["exit"]["cause"][0]["error"],
        serde_json::json!({
            "_tag": "ServerSelfUpdateError", "reason": "'latest' is not an exact t3 version.",
        })
    );
    let staged = serde_json::json!({"targetVersion": version, "method": "boot-service"});
    ws.send(update_request(
        "update-stage",
        "server.updateServer",
        version,
        true,
    ))
    .unwrap();
    let result: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(result["exit"]["value"], staged);
    ws.send(update_request(
        "update-progress",
        "server.updateServerWithProgress",
        version,
        true,
    ))
    .unwrap();
    for expected in [
        serde_json::json!({"type": "progress", "stage": "downloading"}),
        serde_json::json!({"type": "complete", "result": staged}),
    ] {
        let frame: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(frame["requestId"], "update-progress");
        assert_eq!(frame["_tag"], "Chunk");
        assert_eq!(frame["values"], serde_json::json!([expected]));
        ws.send(Message::Text(
            r#"{"_tag":"Ack","requestId":"update-progress"}"#.into(),
        ))
        .unwrap();
    }
    let ended: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(ended["exit"]["_tag"], "Success");
    ws.send(update_request(
        "update-activate",
        "server.updateServer",
        version,
        false,
    ))
    .unwrap();
    let rejected: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(
        rejected["exit"]["cause"][0]["error"]["_tag"],
        "ServerSelfUpdateError"
    );
    assert_eq!(fs::read(state).unwrap(), before);
    let settings_path = base.join("userdata").join("settings.json");
    fs::write(&settings_path, r#"{"workflowsEnabled":true,"usageModelAliases":{"old":"model","keep":"other"},"projectSettingsOverrides":{"project-shell":{"defaultAutoPull":true}},"providerInstances":{"private":{"config":{"apiKey":"fixture-secret"}}}}"#).unwrap();
    ws.send(Message::Text(r#"{"_tag":"Request","id":98,"tag":"subscribeServerConfig","payload":{"workspaceSnapshotsOnDemand":true},"headers":[]}"#.into())).unwrap();
    let snapshot: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(snapshot["_tag"], "Chunk");
    assert_eq!(snapshot["requestId"], 98);
    assert_eq!(snapshot["values"][0]["type"], "snapshot");
    assert_eq!(snapshot["values"][0]["version"], 1);
    let config = &snapshot["values"][0]["config"];
    assert_eq!(config["environment"]["label"], "Rust fixture");
    assert_eq!(
        config["auth"]["sessionCookieName"],
        cookie.split_once('=').unwrap().0
    );
    assert_eq!(config["settings"]["workflowsEnabled"], true);
    assert!(!snapshot.to_string().contains("fixture-secret"));
    ws.send(config_request("98", "server.probe")).unwrap();
    let probe: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(probe["requestId"], "98");
    chrono::DateTime::parse_from_rfc3339(probe["exit"]["value"]["serverTime"].as_str().unwrap())
        .unwrap();
    ws.send(config_request("100", "server.getConfig")).unwrap();
    let unary: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(unary["exit"]["value"]["environment"], config["environment"]);
    assert!(!unary.to_string().contains("fixture-secret"));
    let settings_patch = |id, patch: Value| {
        Message::Text(
            serde_json::json!({
                "_tag":"Request", "id":id, "tag":"server.updateSettings", "headers":[],
                "payload":{"patch":patch},
            })
            .to_string()
            .into(),
        )
    };
    let default_model = serde_json::json!({
        "instanceId":"codex", "model":"gpt-test",
        "options":[{"id":"reasoningEffort","value":"high"}],
    });
    ws.send(settings_patch("settings-save", serde_json::json!({
        "defaultModelSelection":default_model,
        "addProjectBaseDirectory":"  ~/workspace  ",
        "ghqCloneLayout":true,
        "newWorktreesStartFromOrigin":false,
        "worktreeSubmodules":"top-level",
        "branchNamingMode":"static",
        "branchNamePrefix":"  topic  ",
        "branchNameInstructions":"  Use short names.  ",
        "projectSettingsOverrides":{"project-shell":{"branchNamePrefix":"  project  ","defaultProjectScripts":[],"defaultModelSelection":default_model}},
        "workflowsEnabled":false,
        "usageHistoryRetentionDays":30,
        "usageModelAliases":{"old":null,"new":"model"},
        "usagePriceOverrides":{"model":{"inputCostPerMillionTokens":1,"outputCostPerMillionTokens":2}},
    }))).unwrap();
    let saved: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(saved["requestId"], "settings-save");
    assert_eq!(saved["exit"]["_tag"], "Success", "{saved}");
    assert_eq!(saved["exit"]["value"]["workflowsEnabled"], false);
    assert!(!saved.to_string().contains("fixture-secret"));
    let written = fs::read(&settings_path).unwrap();
    let on_disk: Value = serde_json::from_slice(&written).unwrap();
    assert_eq!(
        saved["exit"]["value"]["defaultModelSelection"],
        default_model
    );
    assert_eq!(on_disk["defaultModelSelection"], default_model);
    assert_eq!(
        saved["exit"]["value"]["addProjectBaseDirectory"],
        "~/workspace"
    );
    assert_eq!(saved["exit"]["value"]["newWorktreesStartFromOrigin"], false);
    assert_eq!(saved["exit"]["value"]["worktreeSubmodules"], "top-level");
    assert_eq!(saved["exit"]["value"]["branchNamingMode"], "static");
    assert_eq!(saved["exit"]["value"]["branchNamePrefix"], "topic");
    assert_eq!(
        saved["exit"]["value"]["branchNameInstructions"],
        "Use short names."
    );
    assert_eq!(
        saved["exit"]["value"]["projectSettingsOverrides"]["project-shell"],
        serde_json::json!({
            "branchNamePrefix":"project", "defaultProjectScripts":[], "defaultModelSelection":default_model
        })
    );
    assert_eq!(on_disk["addProjectBaseDirectory"], "~/workspace");
    assert_eq!(saved["exit"]["value"]["ghqCloneLayout"], true);
    assert_eq!(on_disk["ghqCloneLayout"], true);
    assert_eq!(on_disk["branchNamePrefix"], "topic");
    assert_eq!(
        on_disk["projectSettingsOverrides"]["project-shell"]["branchNamePrefix"],
        "project"
    );
    assert_eq!(
        on_disk["projectSettingsOverrides"]["project-shell"]["defaultModelSelection"],
        default_model
    );
    assert!(on_disk.get("workflowsEnabled").is_none());
    assert_eq!(on_disk["usageHistoryRetentionDays"], 30);
    assert_eq!(
        on_disk["usageModelAliases"],
        serde_json::json!({"keep":"other","new":"model"})
    );
    assert_eq!(
        on_disk["usagePriceOverrides"]["model"]["outputCostPerMillionTokens"],
        2
    );
    assert_eq!(
        on_disk["providerInstances"]["private"]["config"]["apiKey"],
        "fixture-secret"
    );
    ws.send(Message::Text(r#"{"_tag":"Ack","requestId":98}"#.into()))
        .unwrap();
    let update: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(update["requestId"], 98);
    assert_eq!(
        update["values"][0]["config"]["settings"]["defaultModelSelection"],
        default_model
    );
    assert_eq!(
        update["values"][0]["config"]["settings"]["addProjectBaseDirectory"],
        "~/workspace"
    );
    assert_eq!(
        update["values"][0]["config"]["settings"]["ghqCloneLayout"],
        true
    );
    assert_eq!(
        update["values"][0]["config"]["settings"]["branchNamePrefix"],
        "topic"
    );
    assert_eq!(
        update["values"][0]["config"]["settings"]["workflowsEnabled"],
        false
    );
    ws.send(Message::Text(
        r#"{"_tag":"Interrupt","requestId":98}"#.into(),
    ))
    .unwrap();
    let ended: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(ended["requestId"], 98);
    assert_eq!(ended["exit"]["cause"][0]["_tag"], "Interrupt");
    ws.send(settings_patch(
        "settings-invalid",
        serde_json::json!({
            "workflowsEnabled":true, "usageHistoryRetentionDays":0,
        }),
    ))
    .unwrap();
    let rejected: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(
        rejected["exit"]["cause"][0]["error"]["_tag"],
        "ServerSettingsError"
    );
    assert_eq!(fs::read(&settings_path).unwrap(), written);
    ws.send(settings_patch(
        "settings-invalid-path",
        serde_json::json!({
            "workflowsEnabled":true, "addProjectBaseDirectory":42,
        }),
    ))
    .unwrap();
    let rejected: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(
        rejected["exit"]["cause"][0]["error"]["_tag"],
        "ServerSettingsError"
    );
    assert_eq!(fs::read(&settings_path).unwrap(), written);
    ws.send(settings_patch(
        "settings-invalid-worktree",
        serde_json::json!({
            "branchNamePrefix":"discard", "worktreeSubmodules":"invalid",
        }),
    ))
    .unwrap();
    let rejected: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(
        rejected["exit"]["cause"][0]["error"]["operation"],
        "normalize"
    );
    assert_eq!(fs::read(&settings_path).unwrap(), written);
    ws.send(settings_patch("settings-invalid-model", serde_json::json!({
        "defaultModelSelection":{"instanceId":"codex","model":"gpt-test","options":[{"id":"reasoningEffort","value":42}]},
    }))).unwrap();
    let rejected: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(
        rejected["exit"]["cause"][0]["error"]["operation"],
        "normalize"
    );
    assert_eq!(fs::read(&settings_path).unwrap(), written);
    ws.send(settings_patch(
        "settings-reset",
        serde_json::json!({
            "defaultModelSelection":null,
            "addProjectBaseDirectory":"",
            "ghqCloneLayout":false,
            "worktreeSubmodules":null,
            "projectSettingsOverrides":{"project-shell":{"defaultProjectScripts":[]}},
        }),
    ))
    .unwrap();
    let reset: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(
        reset["exit"]["value"]["addProjectBaseDirectory"], "",
        "{reset}"
    );
    assert!(
        reset["exit"]["value"]["worktreeSubmodules"].is_null(),
        "{reset}"
    );
    assert_eq!(
        reset["exit"]["value"]["projectSettingsOverrides"]["project-shell"],
        serde_json::json!({
            "defaultProjectScripts":[]
        })
    );
    let reset_on_disk: Value = serde_json::from_slice(&fs::read(&settings_path).unwrap()).unwrap();
    assert!(reset_on_disk.get("ghqCloneLayout").is_none());
    assert_eq!(
        reset["exit"]["value"].get("defaultModelSelection"),
        Some(&Value::Null)
    );
    assert!(reset_on_disk.get("defaultModelSelection").is_none());
    assert_eq!(
        reset_on_disk["projectSettingsOverrides"]["project-shell"],
        serde_json::json!({
            "defaultProjectScripts":[]
        })
    );
    fs::write(settings_path, r#"{"workflowsEnabled":true}"#).unwrap();
    let shell_db = rusqlite::Connection::open(base.join("userdata/statev2.sqlite")).unwrap();
    let at = "2026-12-05T01:02:03.000Z";
    shell_db.execute("INSERT INTO projection_projects (project_id,title,workspace_root,scripts_json,created_at,updated_at) VALUES ('project-shell','Shell project',?1,'[]',?2,?2)", rusqlite::params![base.to_str().unwrap(), at]).unwrap();
    let thread = serde_json::json!({"createdBy":"user","creationSource":"web","modelSelection":{"instanceId":"codex","model":"gpt-test"},"lineage":{"rootThreadId":"shell-thread","parentThreadId":null,"relationshipToParent":null}});
    shell_db.execute("INSERT INTO orchestration_v2_projection_threads (thread_id,project_id,title,default_provider,provider_instance_id,runtime_mode,interaction_mode,created_at,updated_at,payload_json) VALUES ('shell-thread','project-shell','Shell thread','codex','codex','full-access','default',?1,?1,?2)", rusqlite::params![at, thread.to_string()]).unwrap();
    shell_db.execute("INSERT INTO orchestration_v2_projection_threads (thread_id,project_id,title,default_provider,provider_instance_id,runtime_mode,interaction_mode,created_at,updated_at,archived_at,payload_json) VALUES ('archive-thread','project-shell','Archived','codex','codex','full-access','default',?1,?1,?1,json_set(?2,'$.lineage.rootThreadId','archive-thread'))", rusqlite::params![at, thread.to_string()]).unwrap();
    shell_db.execute("INSERT INTO orchestration_events(event_id,aggregate_kind,stream_id,stream_version,event_type,occurred_at,actor_kind,payload_json,metadata_json,application_event_version) VALUES ('shell-test-1','thread','shell-thread',0,'thread.created',?1,'user','{}','{}',2)", [at]).unwrap();
    let (status, headers, shell) =
        auth_request(port, "/api/orchestration/shell", "GET", &header, "");
    assert_eq!(status, 200);
    assert!(
        headers
            .to_ascii_lowercase()
            .contains("cache-control: no-store")
    );
    assert_eq!(shell["projects"][0]["id"], "project-shell");
    assert_eq!(shell["threads"][0]["id"], "shell-thread");
    assert_eq!(shell["threads"][0]["status"], "idle");
    assert_eq!(shell["threads"][0]["latestVisibleMessage"], Value::Null);
    assert_eq!(shell["threads"][0]["itemCount"], 0);
    assert_eq!(shell["threads"].as_array().unwrap().len(), 1);
    assert_eq!(
        auth_request(port, "/api/orchestration/shell", "GET", "", "").0,
        401
    );
    ws.send(config_request(
        "102",
        "orchestration.getArchivedShellSnapshot",
    ))
    .unwrap();
    let archive: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    let archive = &archive["exit"]["value"];
    assert_eq!(archive["threads"][0]["id"], "archive-thread");
    assert_eq!(archive["threads"].as_array().unwrap().len(), 1);
    assert_eq!(archive["snapshotSequence"], shell["snapshotSequence"]);

    ws.send(Message::Text(r#"{"_tag":"Request","id":"101","tag":"orchestration.subscribeShell","payload":{"requestCompletionMarker":true},"headers":[]}"#.into())).unwrap();
    let frame: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(frame["requestId"], "101");
    assert_eq!(
        frame["values"][0],
        serde_json::json!({"kind":"snapshot","snapshot":shell})
    );
    assert_eq!(frame["values"][1]["kind"], "synchronized");
    shell_db.execute_batch("BEGIN; UPDATE orchestration_v2_projection_threads SET title='Renamed' WHERE thread_id='shell-thread';
        INSERT INTO orchestration_v2_projection_runs(run_id,thread_id,ordinal,provider,provider_instance_id,status,requested_at,payload_json) VALUES ('shell-run','shell-thread',1,'codex','codex','running','2026-12-05T01:02:04.000Z','{\"modelSelection\":{\"instanceId\":\"codex\",\"model\":\"gpt-test\"},\"userMessageId\":\"message-1\",\"startedAt\":\"2026-12-05T01:02:04.000Z\"}');
        INSERT INTO orchestration_events(event_id,aggregate_kind,stream_id,stream_version,event_type,occurred_at,actor_kind,payload_json,metadata_json,application_event_version) VALUES ('shell-test-2','thread','shell-thread',1,'thread.updated','2026-12-05T01:02:04.000Z','user','{}','{}',2); COMMIT;").unwrap();
    ws.send(Message::Text(r#"{"_tag":"Ack","requestId":"101"}"#.into()))
        .unwrap();
    let updated: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(
        updated["values"][0]["snapshot"]["threads"][0]["title"],
        "Renamed"
    );
    assert_eq!(
        updated["values"][0]["snapshot"]["threads"][0]["activeRunId"],
        "shell-run"
    );
    assert_eq!(
        updated["values"][0]["snapshot"]["threads"][0]["status"],
        "running"
    );
    assert!(
        updated["values"][0]["snapshot"]["snapshotSequence"].as_u64()
            > shell["snapshotSequence"].as_u64()
    );

    // Automations a Node server saved are listed as Node lists them.
    shell_db.execute_batch("INSERT INTO scheduled_tasks (task_id,title,prompt,enabled,schedule_json,project_id,thread_id,
        workspace_strategy_json,model_selection_json,runtime_mode,interaction_mode,created_by,creation_source,created_at,
        updated_at,next_run_at,last_run_at,last_run_status,last_run_error,run_count,webhook_token,webhook_secret,
        last_run_webhook_delivery_id,thread_mode,pending_outcome_thread_id,pending_outcome_message_id)
        VALUES ('scheduled-task:hook','Hook','Summarize',1,'{\"type\":\"webhook\",\"signature\":null}',
        'project-shell',NULL,'{\"type\":\"root\"}','{\"instanceId\":\"codex\",\"model\":\"gpt-test\"}','full-access','default',
        'user','web','2026-12-05T01:02:03.000Z','2026-12-05T01:02:03.000Z',NULL,NULL,'never',NULL,0,'token-1',NULL,NULL,
        'new_thread',NULL,NULL);").unwrap();
    let set_scopes = |scopes: &str| {
        shell_db
            .execute(
                "UPDATE auth_sessions SET scopes=?1 WHERE session_id=?2",
                rusqlite::params![scopes, session["sessionId"].as_str().unwrap()],
            )
            .unwrap();
    };
    set_scopes(r#"["orchestration:read","settings:write","environment:maintain"]"#);
    ws.send(Message::Text(r#"{"_tag":"Request","id":"automations","tag":"scheduledTasks.subscribe","payload":{},"headers":[]}"#.into())).unwrap();
    let automations: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(automations["requestId"], "automations", "{automations}");
    let listed = &automations["values"][0];
    assert!(
        listed["timeZone"]
            .as_str()
            .is_some_and(|zone| !zone.is_empty()),
        "{listed}"
    );
    assert_eq!(
        listed["tasks"].as_array().map(Vec::len),
        Some(1),
        "{listed}"
    );
    assert_eq!(
        listed["tasks"][0]["schedule"]["type"], "webhook",
        "{listed}"
    );
    assert_eq!(listed["tasks"][0]["threadMode"], "new_thread", "{listed}");
    // This session cannot operate, so like Node it is not shown the webhook URL.
    assert!(listed["tasks"][0].get("webhook").is_none(), "{listed}");
    ws.send(Message::Text(
        r#"{"_tag":"Interrupt","requestId":"automations"}"#.into(),
    ))
    .unwrap();
    let closed: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(closed["exit"]["cause"][0]["_tag"], "Interrupt", "{closed}");
    set_scopes(&session["permissions"].to_string());
    let present = |path: &str| {
        let mut mcp = Command::new(env!("CARGO_BIN_EXE_appz-code"))
            .arg("__deliver-files-mcp")
            .arg(base.join("userdata"))
            .arg("shell-run")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(
            mcp.stdin.take().unwrap(),
            "{}",
            serde_json::json!({
                "jsonrpc":"2.0","id":1,"method":"tools/call",
                "params":{"name":"present_files","arguments":{"path":path}}
            })
        )
        .unwrap();
        let output = mcp.wait_with_output().unwrap();
        assert!(output.status.success());
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    fs::write(base.join("report.md"), b"fixture report").unwrap();
    assert_eq!(present("../report.md")["result"]["isError"], true);
    let delivered = present("report.md");
    assert_eq!(
        delivered["result"]["structuredContent"]["name"], "report.md",
        "{delivered}"
    );
    fs::remove_file(base.join("report.md")).unwrap();
    let deliveries = "/api/delivered-files?threadId=shell-thread";
    assert_eq!(auth_request(port, deliveries, "GET", "", "").0, 401);
    let (status, _, list) = auth_request(port, deliveries, "GET", &header, "");
    assert_eq!(status, 200);
    assert_eq!(list["files"][0]["runId"], "shell-run");
    let download = list["files"][0]["downloadUrl"].as_str().unwrap();
    assert_eq!(
        request(port, download, "GET"),
        (200, b"fixture report".to_vec())
    );
    let (_, _, other) = auth_request(
        port,
        "/api/delivered-files?threadId=archive-thread",
        "GET",
        &header,
        "",
    );
    assert_eq!(other["files"], serde_json::json!([]));
    ws.send(Message::Text(
        r#"{"_tag":"Interrupt","requestId":"101"}"#.into(),
    ))
    .unwrap();
    let ended: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(ended["exit"]["cause"][0]["_tag"], "Interrupt");
    let message = serde_json::json!({"id":"message-1","threadId":"shell-thread","runId":"shell-run","nodeId":null,"role":"user","text":"Saved question","attachments":[],"streaming":false,"createdBy":"user","creationSource":"web","createdAt":at,"updatedAt":at});
    let item = serde_json::json!({"id":"item-1","threadId":"shell-thread","runId":"shell-run","nodeId":null,"providerThreadId":null,"providerTurnId":null,"nativeItemRef":null,"parentItemId":null,"ordinal":1,"type":"user_message","status":"completed","title":null,"startedAt":at,"completedAt":at,"updatedAt":at,"messageId":"message-1","text":"Saved question","inputIntent":"turn_start","attachments":[],"createdBy":"user","creationSource":"web"});
    shell_db.execute("INSERT INTO orchestration_v2_projection_messages(message_id,thread_id,run_id,role,streaming,created_at,updated_at,payload_json) VALUES ('message-1','shell-thread','shell-run','user',0,?1,?1,?2)", rusqlite::params![at, message.to_string()]).unwrap();
    shell_db.execute("INSERT INTO orchestration_v2_projection_turn_items(turn_item_id,thread_id,run_id,ordinal,type,status,updated_at,payload_json) VALUES ('item-1','shell-thread','shell-run',1,'user_message','completed',?1,?2)", rusqlite::params![at, item.to_string()]).unwrap();
    let thread_request = |id, tag, thread_id| {
        Message::Text(serde_json::json!({"_tag":"Request","id":id,"tag":tag,"payload":{"threadId":thread_id,"requestCompletionMarker":true},"headers":[]}).to_string().into())
    };
    ws.send(thread_request(
        "103",
        "orchestration.getThreadProjection",
        "shell-thread",
    ))
    .unwrap();
    let unary: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    let projection = &unary["exit"]["value"];
    assert_eq!(projection["thread"]["id"], "shell-thread");
    assert_eq!(projection["runs"][0]["status"], "running");
    assert_eq!(projection["messages"][0]["text"], "Saved question");
    assert_eq!(
        projection["visibleTurnItems"][0],
        serde_json::json!({"position":0,"visibility":"local","sourceThreadId":"shell-thread","sourceItemId":"item-1","item":item})
    );
    for (path, bounded) in [
        ("/api/orchestration/threads/shell-thread", false),
        ("/api/orchestration/threads/shell-thread/bounded", true),
    ] {
        let (status, _, snapshot) = auth_request(port, path, "GET", &header, "");
        assert_eq!(status, 200, "{snapshot}");
        assert_eq!(snapshot["projection"], *projection);
        if bounded {
            assert_eq!(snapshot["latestLocalTurnOrdinal"], 1);
            assert_eq!(snapshot["hasMoreHistory"], false);
        }
    }
    let (status, _, missing) = auth_request(
        port,
        "/api/orchestration/threads/missing-thread/bounded",
        "GET",
        &header,
        "",
    );
    assert_eq!(status, 404);
    assert_eq!(missing["reason"], "thread_not_found");
    ws.send(thread_request(
        "104",
        "orchestration.subscribeThread",
        "shell-thread",
    ))
    .unwrap();
    let stream: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(stream["values"][0]["projection"], *projection);
    assert_eq!(stream["values"][1]["kind"], "synchronized");
    shell_db.execute_batch("BEGIN; UPDATE orchestration_v2_projection_runs SET status='completed' WHERE run_id='shell-run';
        INSERT INTO orchestration_events(event_id,aggregate_kind,stream_id,stream_version,event_type,occurred_at,actor_kind,payload_json,metadata_json,application_event_version)
        SELECT 'shell-test-3','thread',thread_id,2,'run.updated','2026-12-05T01:02:05.000Z','server',
            json_set(payload_json,'$.id',run_id,'$.threadId',thread_id,'$.ordinal',ordinal,
                '$.requestedAt',requested_at,'$.status',status,'$.providerInstanceId',provider_instance_id,
                '$.providerThreadId',NULL,'$.rootNodeId',NULL,'$.activeAttemptId',NULL,'$.checkpointId',NULL,
                '$.contextHandoffId',NULL,'$.completedAt','2026-12-05T01:02:05.000Z'),'{}',2
        FROM orchestration_v2_projection_runs WHERE run_id='shell-run'; COMMIT;").unwrap();
    ws.send(Message::Text(r#"{"_tag":"Ack","requestId":"104"}"#.into()))
        .unwrap();
    let update: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(update["values"][0]["event"]["type"], "run.updated");
    assert_eq!(
        update["values"][0]["event"]["payload"]["status"],
        "completed"
    );
    assert!(
        update["values"][0]["sequence"].as_u64() > stream["values"][0]["snapshotSequence"].as_u64()
    );
    ws.send(Message::Text(
        r#"{"_tag":"Interrupt","requestId":"104"}"#.into(),
    ))
    .unwrap();
    let ended: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(ended["exit"]["cause"][0]["_tag"], "Interrupt");
    ws.send(thread_request(
        "105",
        "orchestration.subscribeThread",
        "missing-thread",
    ))
    .unwrap();
    let missing: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(
        missing["exit"]["cause"][0]["error"]["_tag"],
        "OrchestrationV2GetThreadProjectionError"
    );
    shell_db.execute_batch(
        "WITH RECURSIVE ord(n) AS (VALUES(2) UNION ALL SELECT n+1 FROM ord WHERE n<152)
         INSERT INTO orchestration_v2_projection_turn_items
           (turn_item_id,thread_id,run_id,ordinal,type,status,updated_at,payload_json)
         SELECT 'item-'||n,thread_id,run_id,n,type,status,updated_at,
           json_set(payload_json,'$.id','item-'||n,'$.ordinal',n,'$.messageId','message-'||n)
         FROM orchestration_v2_projection_turn_items, ord WHERE turn_item_id='item-1';
         WITH RECURSIVE ord(n) AS (VALUES(2) UNION ALL SELECT n+1 FROM ord WHERE n<152)
         INSERT INTO orchestration_v2_projection_messages
           (message_id,thread_id,run_id,role,streaming,created_at,updated_at,payload_json)
         SELECT 'message-'||n,thread_id,run_id,role,streaming,created_at,updated_at,
           json_set(payload_json,'$.id','message-'||n)
         FROM orchestration_v2_projection_messages, ord WHERE message_id='message-1';
         INSERT INTO orchestration_v2_projection_messages
           (message_id,thread_id,run_id,role,streaming,created_at,updated_at,payload_json)
         SELECT 'detached-answer',thread_id,run_id,'assistant',0,created_at,updated_at,
           json_set(payload_json,'$.id','detached-answer','$.role','assistant','$.text','Saved answer')
         FROM orchestration_v2_projection_messages WHERE message_id='message-1';
         INSERT INTO orchestration_v2_projection_runtime_requests
           (runtime_request_id,thread_id,node_id,kind,status,created_at,payload_json)
         VALUES ('unrelated-closed-request','shell-thread','old-node','auth_refresh','resolved',
           '2026-12-05T01:02:03.000Z','{\"id\":\"unrelated-closed-request\"}');"
    ).unwrap();
    let path = "/api/orchestration/threads/shell-thread";
    let (status, _, bounded) = auth_request(port, &format!("{path}/bounded"), "GET", &header, "");
    assert_eq!(status, 200);
    assert_eq!(bounded["latestLocalTurnOrdinal"], 152);
    assert_eq!(
        bounded["projection"]["turnItems"].as_array().unwrap().len(),
        10
    );
    let retained_messages: std::collections::BTreeSet<_> = bounded["projection"]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["id"].as_str().unwrap().to_owned())
        .collect();
    let expected_messages = (1..=152)
        .map(|ordinal| format!("message-{ordinal}"))
        .chain(["detached-answer".to_owned()])
        .collect();
    assert_eq!(retained_messages, expected_messages);
    assert_eq!(
        bounded["projection"]["runtimeRequests"],
        serde_json::json!([])
    );
    assert_eq!(
        bounded["projection"]["visibleTurnItems"][0]["sourceItemId"],
        "item-143"
    );
    let compact_query = "compactTurnItems=1&dedupeBodies=1&compactIds=1";
    let (status, _, compact) = auth_request(
        port,
        &format!("{path}/bounded?{compact_query}"),
        "GET",
        &header,
        "",
    );
    assert_eq!(status, 200);
    assert_eq!(compact["turnItemsOmitLocalVisible"], true);
    assert_eq!(compact["projection"]["turnItems"], serde_json::json!([]));
    let row = &compact["projection"]["visibleTurnItems"][0];
    assert_eq!(
        compact["ids"][row["sourceItemId"].as_u64().unwrap() as usize],
        "item-143"
    );
    assert_eq!(row["item"]["textOmitted"], true);
    assert_eq!(row["item"]["text"], "");

    let mut cursor = bounded["historyCursor"].as_str().unwrap().to_owned();
    let initial_cursor = cursor.clone();
    let wrong_thread = format!("/api/orchestration/threads/archive-thread/history?cursor={cursor}");
    assert_eq!(auth_request(port, &wrong_thread, "GET", &header, "").0, 400);
    let invalid = format!("{path}/history?cursor=bad");
    assert_eq!(auth_request(port, &invalid, "GET", "", "").0, 401);
    let (status, _, error) = auth_request(port, &invalid, "GET", &header, "");
    assert_eq!(status, 400);
    assert_eq!(error["reason"], "invalid_history_cursor");
    for last in (2..=142).rev().step_by(20) {
        let first = (last - 1_usize).saturating_sub(19) + 1;
        let history = format!("{path}/history?cursor={cursor}&compactIds=1&deferWork=1");
        let (status, _, page) = auth_request(port, &history, "GET", &header, "");
        assert_eq!(status, 200);
        assert_eq!(page["snapshotSequence"], bounded["snapshotSequence"]);
        assert_eq!(page["hasMoreHistory"], first > 1);
        let items = page["items"].as_array().unwrap();
        assert_eq!(items.len(), last - first + 1);
        for (position, item) in items.iter().enumerate() {
            assert_eq!(item["position"], position);
            let id = item["sourceItemId"].as_u64().unwrap() as usize;
            assert_eq!(page["ids"][id], format!("item-{}", first + position));
        }
        if first > 1 {
            cursor = page["nextCursor"].as_str().unwrap().to_owned();
        } else {
            assert!(page["nextCursor"].is_null());
        }
    }
    shell_db.execute_batch(
        "UPDATE orchestration_v2_projection_threads
         SET payload_json=json_set(payload_json,'$.forkedFrom',
           json_object('type','run','threadId','shell-thread','runId','shell-run')),
           fork_run_ids_json='[\"shell-run\"]'
         WHERE thread_id='archive-thread';
         INSERT INTO orchestration_v2_projection_turn_items
           (turn_item_id,thread_id,run_id,ordinal,type,status,updated_at,payload_json)
         SELECT 'parent-tool',thread_id,run_id,153,'dynamic_tool',status,updated_at,
           json_set(json_remove(payload_json,'$.inputIntent','$.messageId','$.text','$.attachments'),
             '$.id','parent-tool','$.ordinal',153,'$.type','dynamic_tool',
             '$.toolName','lookup','$.input',json_object('query','needle'),
              '$.output',json_object('body','result','structuredContent',json_object(
                'thread',json_object('threadId','target-thread','title','Private title'),
                'taskId','target-task',
                'htmlRender',json_object('attachmentId','html-id','title','Report','height',120),
                't3McpApp',json_object('attachmentId','app-id','server','example',
                  'tool','lookup','resourceUri','ui://example/report')),
                'content',json_array(
               json_object('type','image','mimeType','image/png','data','AA=='))))
         FROM orchestration_v2_projection_turn_items WHERE turn_item_id='item-1';
         INSERT INTO orchestration_v2_projection_turn_items
           (turn_item_id,thread_id,run_id,ordinal,type,status,updated_at,payload_json)
         SELECT 'child-note','archive-thread',NULL,1,'system_notice',status,updated_at,
           json_set(json_remove(payload_json,'$.inputIntent','$.messageId','$.text','$.attachments'),
             '$.id','child-note','$.threadId','archive-thread','$.runId',NULL,
             '$.type','system_notice','$.message','Child only')
         FROM orchestration_v2_projection_turn_items WHERE turn_item_id='item-1';
         INSERT INTO orchestration_v2_projection_runs
           (run_id,thread_id,ordinal,provider,provider_instance_id,status,requested_at,payload_json)
         SELECT 'later-run',thread_id,2,provider,provider_instance_id,status,requested_at,payload_json
           FROM orchestration_v2_projection_runs WHERE run_id='shell-run';
         INSERT INTO orchestration_v2_projection_turn_items
           (turn_item_id,thread_id,run_id,ordinal,type,status,updated_at,payload_json)
         SELECT 'later-tool',thread_id,'later-run',154,type,status,updated_at,
           json_set(payload_json,'$.id','later-tool','$.runId','later-run','$.ordinal',154)
         FROM orchestration_v2_projection_turn_items WHERE turn_item_id='parent-tool';"
    ).unwrap();
    let child = "/api/orchestration/threads/archive-thread";
    let (status, _, page) = auth_request(port, &format!("{child}/bounded"), "GET", &header, "");
    assert_eq!(status, 200);
    let rows = page["projection"]["visibleTurnItems"].as_array().unwrap();
    assert_eq!(rows.last().unwrap()["sourceItemId"], "child-note");
    assert_eq!(rows[rows.len() - 2]["visibility"], "synthetic");
    let tool = &rows[rows.len() - 3];
    assert_eq!(tool["visibility"], "inherited");
    assert_eq!(tool["sourceItemId"], "parent-tool");
    assert_eq!(tool["item"]["input"]["query"], "needle");
    assert_eq!(tool["item"]["outputOmitted"], true);
    let compact_output = serde_json::json!({
        "thread":{"threadId":"target-thread"},
        "taskId":"target-task",
        "htmlRender":{"attachmentId":"html-id","title":"Report","height":120},
        "t3McpApp":{"attachmentId":"app-id","server":"example","tool":"lookup",
            "resourceUri":"ui://example/report"},
    });
    assert_eq!(tool["item"]["output"], compact_output);
    assert_eq!(page["projection"]["turnItems"].as_array().unwrap().len(), 1);
    let detail = rpc(
        &mut ws,
        "290",
        "orchestration.getTurnItem",
        serde_json::json!({"threadId":"shell-thread","itemId":"parent-tool"}),
    );
    let output = &detail["exit"]["value"]["item"]["output"];
    assert_eq!(output["body"], "result");
    assert_eq!(
        output["content"][0],
        serde_json::json!({"type":"image","mimeType":"image/png"})
    );

    let work_cursor = {
        use base64::Engine as _;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            serde_json::json!({
                "v":1,"seq":page["snapshotSequence"],"st":"shell-thread",
                "si":"parent-tool","p":153,"inclusive":true
            })
            .to_string(),
        )
    };
    let (status, _, work) = auth_request(
        port,
        &format!("{child}/history?view=work&throughEntryId=parent-tool&cursor={work_cursor}"),
        "GET",
        &header,
        "",
    );
    assert_eq!(status, 200);
    assert_eq!(work["items"].as_array().unwrap().len(), 1);
    assert_eq!(work["items"][0]["sourceItemId"], "parent-tool");
    assert_eq!(work["items"][0]["item"]["output"], compact_output);
    assert_eq!(work["items"][0]["item"]["outputOmitted"], true);
    let hidden = rpc(
        &mut ws,
        "291",
        "orchestration.getTurnItem",
        serde_json::json!({"threadId":"archive-thread","itemId":"later-tool"}),
    );
    assert!(hidden["exit"]["value"]["item"].is_null());
    let inherited_detail = rpc(
        &mut ws,
        "295",
        "orchestration.getTurnItem",
        serde_json::json!({"threadId":"archive-thread","itemId":"parent-tool"}),
    );
    assert!(inherited_detail["exit"]["value"]["item"].is_null());
    let cursor = page["historyCursor"].as_str().unwrap();
    let (status, _, older) = auth_request(
        port,
        &format!("{child}/history?cursor={cursor}"),
        "GET",
        &header,
        "",
    );
    assert_eq!(status, 200);
    assert_eq!(older["items"][0]["sourceThreadId"], "shell-thread");
    let shown = Command::new(executable)
        .args([
            "thread",
            "show",
            "archive-thread",
            "--json",
            "--messages",
            "2",
            "--base-dir",
        ])
        .arg(base)
        .env("PATH", "")
        .env("HOME", base)
        .env("USERPROFILE", base)
        .output()
        .unwrap();
    assert!(
        shown.status.success(),
        "{}",
        String::from_utf8_lossy(&shown.stderr)
    );
    let shown: Value = serde_json::from_slice(&shown.stdout).unwrap();
    assert_eq!(shown["thread"]["itemCount"], 155);
    assert_eq!(shown["messages"][0]["messageId"], "message-151");
    assert_eq!(shown["messages"][1]["messageId"], "message-152");
    let archive = rpc(
        &mut ws,
        "292",
        "orchestration.getArchivedShellSnapshot",
        serde_json::json!({}),
    );
    assert_eq!(archive["exit"]["value"]["threads"][0]["itemCount"], 1);
    assert_eq!(
        archive["exit"]["value"]["threads"][0]["visibleItemCount"],
        155
    );
    shell_db
        .execute(
            "UPDATE orchestration_v2_projection_threads
         SET payload_json=json_set(payload_json,'$.forkedFrom.runId','missing-run')
         WHERE thread_id='archive-thread'",
            [],
        )
        .unwrap();
    let (status, _, missing_source_run) =
        auth_request(port, &format!("{child}/bounded"), "GET", &header, "");
    assert_eq!(status, 200);
    let rows = missing_source_run["projection"]["visibleTurnItems"]
        .as_array()
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["visibility"], "synthetic");
    assert_eq!(rows[1]["sourceItemId"], "child-note");
    shell_db
        .execute(
            "UPDATE orchestration_v2_projection_threads
         SET payload_json=json_set(payload_json,'$.forkedFrom.runId','shell-run')
         WHERE thread_id='archive-thread'",
            [],
        )
        .unwrap();
    shell_db
        .execute_batch(
            "WITH RECURSIVE ord(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ord WHERE n<151)
         INSERT INTO orchestration_v2_projection_turn_items
           (turn_item_id,thread_id,run_id,ordinal,type,status,updated_at,payload_json)
         SELECT 'deferred-tool-'||n,thread_id,run_id,154+n,type,status,updated_at,
           json_set(payload_json,'$.id','deferred-tool-'||n,'$.ordinal',154+n)
         FROM orchestration_v2_projection_turn_items, ord WHERE turn_item_id='parent-tool';",
        )
        .unwrap();
    let (status, _, folded) = auth_request(
        port,
        &format!("{child}/bounded?deferWork=1"),
        "GET",
        &header,
        "",
    );
    assert_eq!(status, 200);
    let folded = folded["projection"]["visibleTurnItems"].as_array().unwrap();
    let anchor = folded
        .iter()
        .find(|row| row["sourceItemId"] == "parent-tool")
        .unwrap();
    assert_eq!(anchor["item"]["deferredWork"]["itemCount"], 152);
    let cursor = anchor["item"]["deferredWork"]["cursor"].as_str().unwrap();
    let (status, _, expanded) = auth_request(
        port,
        &format!("{child}/history?view=work&throughEntryId=parent-tool&cursor={cursor}"),
        "GET",
        &header,
        "",
    );
    assert_eq!(status, 200);
    let work = expanded["items"].as_array().unwrap();
    assert_eq!(work.len(), 75);
    assert_eq!(work.last().unwrap()["sourceItemId"], "deferred-tool-151");
    assert!(expanded["hasMoreHistory"].as_bool().unwrap());
    shell_db
        .execute(
            "DELETE FROM orchestration_v2_projection_turn_items
        WHERE turn_item_id LIKE 'deferred-tool-%'",
            [],
        )
        .unwrap();
    shell_db.execute_batch(
        "WITH RECURSIVE ord(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ord WHERE n<201)
         INSERT INTO orchestration_v2_projection_turn_items
           (turn_item_id,thread_id,run_id,ordinal,type,status,updated_at,payload_json)
         SELECT 'child-checkpoint',thread_id,NULL,2,'checkpoint',status,updated_at,
           json_set(payload_json,'$.id','child-checkpoint','$.type','checkpoint','$.files',
             json((SELECT json_group_array(json_object('path','file-'||n,'additions',1,'deletions',0)) FROM ord)))
         FROM orchestration_v2_projection_turn_items WHERE turn_item_id='child-note';"
    ).unwrap();
    let (status, _, checkpoint) = auth_request(port, child, "GET", &header, "");
    assert_eq!(status, 200);
    let checkpoint = &checkpoint["projection"]["turnItems"][1];
    assert_eq!(checkpoint["files"].as_array().unwrap().len(), 200);
    assert_eq!(checkpoint["filesTotal"]["count"], 201);
    assert_eq!(checkpoint["filesTotal"]["additions"], 201);
    shell_db
        .execute(
            "DELETE FROM orchestration_v2_projection_turn_items
        WHERE turn_item_id='child-checkpoint'",
            [],
        )
        .unwrap();

    shell_db
        .execute(
            "UPDATE orchestration_v2_projection_threads
         SET payload_json=json_set(payload_json,'$.lineage.sideChat',json('true'))
         WHERE thread_id='archive-thread'",
            [],
        )
        .unwrap();
    let (status, _, side_chat) = auth_request(port, child, "GET", &header, "");
    assert_eq!(status, 200);
    let local = side_chat["projection"]["visibleTurnItems"]
        .as_array()
        .unwrap();
    assert_eq!(local.len(), 1);
    assert_eq!(local[0]["sourceItemId"], "child-note");
    shell_db.execute_batch(
        "UPDATE orchestration_v2_projection_threads SET payload_json=json_remove(payload_json,'$.forkedFrom','$.lineage.sideChat'),
          fork_run_ids_json=NULL WHERE thread_id='archive-thread';
         DELETE FROM orchestration_v2_projection_turn_items WHERE turn_item_id IN ('child-note','later-tool','parent-tool');
         DELETE FROM orchestration_v2_projection_runs WHERE run_id='later-run';"
    ).unwrap();
    shell_db
        .execute_batch(
            "INSERT INTO orchestration_v2_projection_turn_items
           (turn_item_id,thread_id,run_id,ordinal,type,status,updated_at,payload_json)
         SELECT 'item-0',thread_id,run_id,0,type,status,updated_at,'broken json'
         FROM orchestration_v2_projection_turn_items WHERE turn_item_id='item-1';
         INSERT INTO orchestration_v2_projection_messages
           (message_id,thread_id,run_id,role,streaming,created_at,updated_at,payload_json)
         SELECT 'message-0',thread_id,run_id,role,streaming,created_at,updated_at,'broken json'
         FROM orchestration_v2_projection_messages WHERE message_id='message-1';",
        )
        .unwrap();
    let (status, _, snapshot) = auth_request(port, &format!("{path}/bounded"), "GET", &header, "");
    assert_eq!(status, 200);
    assert_eq!(snapshot, bounded);
    ws.send(Message::Text(r#"{"_tag":"Request","id":"106","tag":"orchestration.subscribeThread","payload":{"threadId":"shell-thread","acceptBoundedSnapshot":true,"requestCompletionMarker":true},"headers":[]}"#.into())).unwrap();
    let frame: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    ws.send(Message::Text(r#"{"_tag":"Request","id":"114","tag":"orchestration.subscribeThread","payload":{"threadId":"shell-thread","acceptBoundedSnapshot":true,"acceptCompactTurnItems":true,"acceptDedupedBodies":true,"acceptCompactIds":true},"headers":[]}"#.into())).unwrap();
    let compact_frame: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    let mut compact_expected = compact;
    compact_expected["kind"] = "snapshot".into();
    assert_eq!(compact_frame["values"][0], compact_expected);
    ws.send(Message::Text(
        r#"{"_tag":"Interrupt","requestId":"114"}"#.into(),
    ))
    .unwrap();
    let ended: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(ended["exit"]["cause"][0]["_tag"], "Interrupt");
    let mut expected = bounded;
    expected["kind"] = "snapshot".into();
    assert_eq!(frame["values"][0], expected);
    assert_eq!(frame["values"][1]["kind"], "synchronized");
    shell_db
        .execute_batch(
            "DELETE FROM orchestration_v2_projection_turn_items WHERE turn_item_id='item-0';
         DELETE FROM orchestration_v2_projection_messages WHERE message_id='message-0';",
        )
        .unwrap();
    ws.send(thread_request(
        "107",
        "orchestration.subscribeThread",
        "shell-thread",
    ))
    .unwrap();
    let full: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(full["requestId"], "107");
    assert_eq!(
        full["values"][0]["projection"]["turnItems"]
            .as_array()
            .unwrap()
            .len(),
        152
    );
    assert!(full["values"][0].get("historyCursor").is_none());
    for request_id in ["107", "106"] {
        ws.send(Message::Text(
            serde_json::json!({"_tag":"Interrupt","requestId":request_id})
                .to_string()
                .into(),
        ))
        .unwrap();
        let ended: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(ended["requestId"], request_id);
        assert_eq!(ended["exit"]["cause"][0]["_tag"], "Interrupt");
    }
    let resume = |id, after_sequence| {
        Message::Text(
            serde_json::json!({
                "_tag":"Request","id":id,"tag":"orchestration.subscribeThread","headers":[],
                "payload":{"threadId":"shell-thread","afterSequence":after_sequence,
                    "acceptBoundedSnapshot":true,"requestCompletionMarker":true}
            })
            .to_string()
            .into(),
        )
    };
    let current_sequence = expected["snapshotSequence"].as_u64().unwrap();
    ws.send(resume("108", current_sequence)).unwrap();
    let resumed: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(resumed["requestId"], "108");
    assert_eq!(resumed["values"].as_array().unwrap().len(), 1);
    assert_eq!(resumed["values"][0]["kind"], "synchronized");
    ws.send(Message::Text(r#"{"_tag":"Ack","requestId":"108"}"#.into()))
        .unwrap();
    shell_db.execute_batch(
        "BEGIN;
         UPDATE orchestration_v2_projection_threads SET title='Renamed again' WHERE thread_id='shell-thread';
         INSERT INTO orchestration_events (event_id,aggregate_kind,stream_id,stream_version,event_type,occurred_at,actor_kind,payload_json,metadata_json,application_event_version)
         VALUES ('shell-test-4','thread','shell-thread',3,'thread.created','2026-12-05T01:02:05.000Z','user','{}','{}',2);
         COMMIT;"
    ).unwrap();
    let updated: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(updated["requestId"], "108");
    assert_eq!(updated["values"].as_array().unwrap().len(), 1);
    assert_eq!(
        updated["values"][0]["projection"]["thread"]["title"],
        "Renamed again"
    );
    let latest_sequence = updated["values"][0]["snapshotSequence"].as_u64().unwrap();
    assert!(latest_sequence > current_sequence);
    ws.send(Message::Text(
        r#"{"_tag":"Interrupt","requestId":"108"}"#.into(),
    ))
    .unwrap();
    let ended: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(ended["exit"]["cause"][0]["_tag"], "Interrupt");
    for (id, cursor) in [("109", current_sequence), ("110", latest_sequence + 1)] {
        ws.send(resume(id, cursor)).unwrap();
        let refreshed: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(refreshed["requestId"], id);
        assert_eq!(refreshed["values"][0], updated["values"][0]);
        assert_eq!(refreshed["values"][1]["kind"], "synchronized");
        ws.send(Message::Text(
            serde_json::json!({"_tag":"Interrupt","requestId":id})
                .to_string()
                .into(),
        ))
        .unwrap();
        let ended: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(ended["exit"]["cause"][0]["_tag"], "Interrupt");
    }
    ws.send(resume("111", latest_sequence)).unwrap();
    let ready: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(ready["values"][0]["kind"], "synchronized");
    ws.send(Message::Text(r#"{"_tag":"Ack","requestId":"111"}"#.into()))
        .unwrap();
    let tx = shell_db.unchecked_transaction().unwrap();
    for (version, id, text) in [
        (4, "message-151", "First edit"),
        (5, "message-152", "Second edit"),
    ] {
        tx.execute(
            "UPDATE orchestration_v2_projection_messages SET payload_json=json_set(payload_json,'$.text',?2,
               '$.attachments',json_array(json_object('type','image','id','attachment-id',
                   'name','capture.png','mimeType','image/png','sizeBytes',42)))
             WHERE message_id=?1",
            rusqlite::params![id, text],
        ).unwrap();
        tx.execute(
            "INSERT INTO orchestration_events
             (event_id,aggregate_kind,stream_id,stream_version,event_type,occurred_at,actor_kind,payload_json,metadata_json,application_event_version)
             SELECT 'shell-test-'||(?2+1),'thread',thread_id,?2,'message.updated',?3,'user',payload_json,'{\"runId\":\"shell-run\"}',2
             FROM orchestration_v2_projection_messages WHERE message_id=?1",
            rusqlite::params![id, version, at],
        ).unwrap();
    }
    tx.execute(
        "INSERT INTO orchestration_events
         (event_id,aggregate_kind,stream_id,stream_version,event_type,occurred_at,actor_kind,payload_json,metadata_json,application_event_version)
         SELECT 'shell-test-tool','thread',thread_id,6,'turn-item.updated',?1,'server',
           json_set(json_remove(payload_json,'$.inputIntent','$.messageId','$.text','$.attachments'),
             '$.id','replayed-tool','$.ordinal',153,'$.type','dynamic_tool',
              '$.toolName','send_to_user','$.input',json_object('message','hello'),
              '$.output',json_object('content',json_array(json_object('type','text','text',
                json_object('text',printf('%s',json_object('is_error',json('true'),'sentMessage','hello','body','full body'))))))),
           '{}',2 FROM orchestration_v2_projection_turn_items WHERE turn_item_id='item-1'",
        [at],
    ).unwrap();
    tx.execute(
        "INSERT INTO orchestration_v2_projection_turn_items
         (turn_item_id,thread_id,run_id,ordinal,type,status,updated_at,payload_json)
         SELECT 'replayed-tool',stream_id,'shell-run',153,'dynamic_tool','completed',occurred_at,payload_json
         FROM orchestration_events WHERE event_id='shell-test-tool'",
        [],
    ).unwrap();
    tx.execute(
        "INSERT INTO orchestration_events
         (event_id,aggregate_kind,stream_id,stream_version,event_type,occurred_at,actor_kind,payload_json,metadata_json,application_event_version)
         SELECT 'shell-test-reasoning','thread',stream_id,7,'turn-item.updated',?1,'server',
           json_set(json_remove(payload_json,'$.toolName','$.input','$.output'),
             '$.id','replayed-reasoning','$.ordinal',154,'$.type','reasoning',
             '$.text','Checking the result','$.streaming',json('false')), '{}',2
           FROM orchestration_events WHERE event_id='shell-test-tool'",
        [at],
    ).unwrap();
    tx.execute(
        "INSERT INTO orchestration_events
         (event_id,aggregate_kind,stream_id,stream_version,event_type,occurred_at,actor_kind,payload_json,metadata_json,application_event_version)
         VALUES ('shell-test-unknown','thread','shell-thread',8,'future.event',?1,'server','{}','{}',2)",
        [at],
    ).unwrap();
    tx.execute(
        "INSERT INTO orchestration_events
         (event_id,aggregate_kind,stream_id,stream_version,event_type,occurred_at,actor_kind,payload_json,metadata_json,application_event_version)
         SELECT 'shell-test-message-item','thread',thread_id,9,'turn-item.updated',?1,'server',
           json_set(payload_json,'$.text','First edit'), '{}',2
           FROM orchestration_v2_projection_turn_items WHERE turn_item_id='item-151'",
        [at],
    ).unwrap();
    let files: Vec<_> = (0..201)
        .map(|index| {
            serde_json::json!({
                "path":format!("file-{index}"),"kind":"modified","additions":1,"deletions":0
            })
        })
        .collect();
    let checkpoint = serde_json::json!({
        "id":"replay-checkpoint","threadId":"shell-thread","scopeId":"scope","runId":"shell-run",
        "nodeId":"node","parentCheckpointId":null,"ordinalWithinScope":1,"appRunOrdinal":1,
        "ref":"checkpoint-ref","status":"ready","files":files,"capturedAt":at
    });
    tx.execute(
        "INSERT INTO orchestration_events
         (event_id,aggregate_kind,stream_id,stream_version,event_type,occurred_at,actor_kind,payload_json,metadata_json,application_event_version)
         VALUES ('shell-test-checkpoint','thread','shell-thread',10,'checkpoint.captured',?1,'server',?2,'{}',2)",
        rusqlite::params![at, checkpoint.to_string()],
    ).unwrap();
    tx.commit().unwrap();
    let live: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(live["requestId"], "111");
    let events = live["values"].as_array().unwrap();
    assert_eq!(events.len(), 6);
    for (index, text) in ["First edit", "Second edit"].into_iter().enumerate() {
        assert_eq!(events[index]["kind"], "event");
        assert_eq!(
            events[index]["sequence"],
            latest_sequence + index as u64 + 1
        );
        assert_eq!(events[index]["event"]["type"], "message.updated");
        assert_eq!(events[index]["event"]["threadId"], "shell-thread");
        assert_eq!(events[index]["event"]["runId"], "shell-run");
        assert_eq!(events[index]["event"]["payload"]["text"], text);
        assert_eq!(
            events[index]["event"]["payload"]["attachments"][0]["id"],
            "attachment-id"
        );
    }
    assert_eq!(events[2]["event"]["type"], "turn-item.updated");
    assert_eq!(events[2]["event"]["payload"]["toolName"], "send_to_user");
    assert_eq!(events[2]["event"]["payload"]["input"]["message"], "hello");
    assert_eq!(events[2]["event"]["payload"]["outputOmitted"], true);
    assert_eq!(
        events[2]["event"]["payload"]["output"],
        serde_json::json!({"isError":true,"sentMessage":"hello"})
    );
    assert_eq!(events[3]["event"]["payload"]["type"], "reasoning");
    assert_eq!(events[3]["event"]["payload"]["text"], "Checking the result");
    assert_eq!(events[4]["event"]["payload"]["text"], "First edit");
    assert_eq!(events[4]["sequence"], latest_sequence + 6);
    assert_eq!(
        events[5]["event"]["payload"]["files"]
            .as_array()
            .unwrap()
            .len(),
        200
    );
    assert_eq!(events[5]["event"]["payload"]["filesTotal"]["count"], 201);
    ws.send(Message::Text(
        r#"{"_tag":"Interrupt","requestId":"111"}"#.into(),
    ))
    .unwrap();
    let ended: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(ended["exit"]["cause"][0]["_tag"], "Interrupt");
    ws.send(Message::Text(serde_json::json!({
        "_tag":"Request","id":"112","tag":"orchestration.subscribeThread","headers":[],
        "payload":{"threadId":"shell-thread","afterSequence":latest_sequence,
            "acceptBoundedSnapshot":true,"acceptDedupedBodies":true,"requestCompletionMarker":true}
    }).to_string().into())).unwrap();
    let replay: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(replay["requestId"], "112");
    assert_eq!(replay["values"].as_array().unwrap().len(), 7);
    assert_eq!(replay["values"][0], events[0]);
    assert_eq!(replay["values"][1], events[1]);
    assert_eq!(replay["values"][2], events[2]);
    assert_eq!(replay["values"][3], events[3]);
    assert_eq!(replay["values"][4]["event"]["payload"]["textOmitted"], true);
    assert_eq!(replay["values"][4]["event"]["payload"]["text"], "");
    assert_eq!(replay["values"][5], events[5]);
    assert_eq!(replay["values"][6]["kind"], "synchronized");
    ws.send(Message::Text(
        r#"{"_tag":"Interrupt","requestId":"112"}"#.into(),
    ))
    .unwrap();
    let ended: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(ended["exit"]["cause"][0]["_tag"], "Interrupt");
    shell_db
        .execute(
            "INSERT INTO orchestration_v2_projection_metadata
         (projection_name,schema_version,last_sequence,updated_at)
         VALUES ('event-log-pruned-through',1,?1,?2)",
            rusqlite::params![latest_sequence as i64 + 1, at],
        )
        .unwrap();
    ws.send(resume("113", latest_sequence)).unwrap();
    let pruned: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(pruned["requestId"], "113");
    assert_eq!(pruned["values"].as_array().unwrap().len(), 2);
    assert_eq!(pruned["values"][0]["kind"], "snapshot");
    assert_eq!(pruned["values"][0]["snapshotSequence"], latest_sequence + 7);
    let sent_message = pruned["values"][0]["projection"]["visibleTurnItems"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["sourceItemId"] == "replayed-tool")
        .unwrap();
    assert_eq!(
        sent_message["item"]["output"],
        serde_json::json!({"isError":true,"sentMessage":"hello"})
    );
    assert_eq!(pruned["values"][1]["kind"], "synchronized");
    ws.send(Message::Text(
        r#"{"_tag":"Interrupt","requestId":"113"}"#.into(),
    ))
    .unwrap();
    let ended: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(ended["exit"]["cause"][0]["_tag"], "Interrupt");
    shell_db.execute("DELETE FROM orchestration_v2_projection_metadata WHERE projection_name='event-log-pruned-through'", []).unwrap();
    shell_db.execute(
        "INSERT INTO orchestration_events
         (event_id,aggregate_kind,stream_id,stream_version,event_type,occurred_at,actor_kind,payload_json,metadata_json,application_event_version)
         VALUES ('shell-test-corrupt','thread','shell-thread',11,'message.updated',?1,'user','{}','{}',2)",
        [at],
    ).unwrap();
    ws.send(resume("116", latest_sequence + 7)).unwrap();
    let malformed: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(malformed["requestId"], "116");
    assert_eq!(
        malformed["exit"]["cause"][0]["error"]["_tag"],
        "OrchestrationV2GetThreadProjectionError"
    );
    assert_eq!(
        malformed["exit"]["cause"][0]["error"]["message"],
        "Failed while replaying orchestration V2 thread shell-thread"
    );

    shell_db.execute("DELETE FROM orchestration_v2_projection_turn_items WHERE turn_item_id IN ('item-143','replayed-tool')", []).unwrap();
    shell_db
        .execute(
            "INSERT INTO orchestration_v2_projection_turn_items
         (turn_item_id,thread_id,run_id,ordinal,type,status,updated_at,payload_json)
         SELECT 'item-153',thread_id,run_id,153,type,status,updated_at,'broken json'
         FROM orchestration_v2_projection_turn_items WHERE turn_item_id='item-152'",
            [],
        )
        .unwrap();
    let (status, _, page) = auth_request(
        port,
        &format!("{path}/history?cursor={initial_cursor}"),
        "GET",
        &header,
        "",
    );
    assert_eq!(status, 200);
    assert_eq!(page["items"][19]["sourceItemId"], "item-142");
    shell_db
        .execute(
            "DELETE FROM orchestration_v2_projection_turn_items WHERE turn_item_id='item-153'",
            [],
        )
        .unwrap();
    shell_db
        .execute_batch(
            "WITH RECURSIVE ord(n) AS (VALUES(153) UNION ALL SELECT n+1 FROM ord WHERE n<1250)
         INSERT INTO orchestration_v2_projection_turn_items
           (turn_item_id,thread_id,run_id,ordinal,type,status,updated_at,payload_json)
         SELECT 'item-'||n,thread_id,run_id,n,type,status,updated_at,
           json_set(payload_json,'$.id','item-'||n,'$.ordinal',n,'$.messageId','message-'||n)
         FROM orchestration_v2_projection_turn_items,ord WHERE turn_item_id='item-152';",
        )
        .unwrap();
    let (_, _, recent) = auth_request(port, &format!("{path}/bounded"), "GET", &header, "");
    let cursor = recent["historyCursor"].as_str().unwrap();
    let (status, _, detached) = auth_request(
        port,
        &format!("{path}/history?cursor={cursor}&throughEntryId=message-20&detach=1"),
        "GET",
        &header,
        "",
    );
    assert_eq!(status, 200);
    assert_eq!(detached["detached"], true);
    let items = detached["items"].as_array().unwrap();
    assert_eq!(items.len(), 20);
    assert_eq!(items[0]["sourceItemId"], "item-17");
    assert_eq!(items[19]["sourceItemId"], "item-36");
    assert!(detached["nextCursor"].is_string());
    let (status, _, nearby) = auth_request(
        port,
        &format!("{path}/history?cursor={cursor}&throughEntryId=message-1230&detach=1"),
        "GET",
        &header,
        "",
    );
    assert_eq!(status, 200);
    assert!(nearby.get("detached").is_none());
    assert_eq!(nearby["items"][0]["sourceItemId"], "item-1230");
    shell_db.execute("DELETE FROM orchestration_v2_projection_turn_items WHERE ordinal>152 AND thread_id='shell-thread'", []).unwrap();

    ws.send(Message::Text(serde_json::json!({"_tag":"Request","id":"91","tag":"peerLinks.names","payload":{},"headers":[]}).to_string().into())).unwrap();
    let result: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(
        result,
        serde_json::json!({"_tag":"Exit","requestId":"91","exit":{"_tag":"Success","value":{"links":[]}}})
    );
    let tx = shell_db.unchecked_transaction().unwrap();
    tx.execute(
        "UPDATE orchestration_v2_projection_threads SET deleted_at=?1
        WHERE thread_id='archive-thread'",
        [at],
    )
    .unwrap();
    tx.execute(
        "INSERT INTO orchestration_events
         (event_id,aggregate_kind,stream_id,stream_version,event_type,occurred_at,actor_kind,payload_json,metadata_json,application_event_version)
         SELECT 'archive-old-event','thread','archive-thread',1,'message.updated',?1,'server',
            json_set(payload_json,'$.id','archive-message','$.threadId','archive-thread',
                '$.runId',NULL,'$.text','Deleted conversation content'),'{}',2
         FROM orchestration_v2_projection_messages WHERE message_id='message-1'",
        [at],
    ).unwrap();
    tx.execute(
        "INSERT INTO orchestration_events
         (event_id,aggregate_kind,stream_id,stream_version,event_type,occurred_at,actor_kind,payload_json,metadata_json,application_event_version)
         SELECT 'archive-deleted','thread',thread_id,2,'thread.deleted',?1,'server',
            json_set(payload_json,'$.id',thread_id,'$.projectId',project_id,'$.title',title,
                '$.createdAt',created_at,'$.updatedAt',updated_at,'$.deletedAt',deleted_at), '{}',2
         FROM orchestration_v2_projection_threads WHERE thread_id='archive-thread'",
        [at],
    ).unwrap();
    tx.commit().unwrap();
    ws.send(Message::Text(
        serde_json::json!({
            "_tag":"Request","id":"115","tag":"orchestration.subscribeThread","headers":[],
            "payload":{"threadId":"archive-thread","afterSequence":0,"requestCompletionMarker":true}
        })
        .to_string()
        .into(),
    ))
    .unwrap();
    let replay: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(replay["requestId"], "115");
    assert_eq!(replay["values"].as_array().unwrap().len(), 2);
    assert_eq!(replay["values"][0]["event"]["type"], "thread.deleted");
    assert_eq!(replay["values"][1]["kind"], "synchronized");
    ws.send(Message::Text(
        r#"{"_tag":"Interrupt","requestId":"115"}"#.into(),
    ))
    .unwrap();
    let ended: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(ended["exit"]["cause"][0]["_tag"], "Interrupt");
    let workflow_request = |run_id| {
        Message::Text(serde_json::json!({"_tag":"Request","id":"93","tag":"workflows.get","payload":{"runId":run_id},"headers":[]}).to_string().into())
    };
    ws.send(workflow_request("run-1")).unwrap();
    let run: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(run["exit"]["value"]["run"]["runId"], "run-1");
    assert_eq!(run["exit"]["value"]["references"][0]["key"], "issue-1");
    ws.send(workflow_request("missing")).unwrap();
    let missing: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(
        missing["exit"]["cause"][0]["error"],
        serde_json::json!({
            "_tag":"WorkflowRequestError", "message":"Workflow run missing was not found."
        })
    );
    for (payload, expected_runs, expected_questions) in [
        (serde_json::json!({"subject":"item-1"}), vec!["run-1"], 1),
        (
            serde_json::json!({"subject":"different-url","issue":{"projectId":"project-1","tracker":"github","scope":"Owner/Repo","key":"7"}}),
            vec!["run-1"],
            1,
        ),
        (
            serde_json::json!({"subject":"item-1","issue":{"projectId":"project-1","tracker":"github","scope":"Owner/Repo","key":"7"}}),
            vec!["run-1"],
            1,
        ),
        (
            serde_json::json!({"subject":"item-1","pullRequest":{"projectId":"project-1","host":"GitHub.com","repository":"Owner/Repo","number":8}}),
            vec!["run-2", "run-1"],
            1,
        ),
        (
            serde_json::json!({"subject":"different-url","pullRequest":{"projectId":"project-1","host":"ssh.dev.azure.com","repository":"v3/Org/Project/R%C3%89po","number":9}}),
            vec!["run-2"],
            0,
        ),
        (
            serde_json::json!({"subject":"https://forge.example:8443/owner/repo/pulls/10","pullRequest":{"projectId":"project-1","host":"forge.example","repository":"Owner/Repo","number":10}}),
            vec!["run-2"],
            0,
        ),
        (serde_json::json!({"subject":"unrelated"}), vec![], 0),
    ] {
        ws.send(Message::Text(serde_json::json!({"_tag":"Request","id":"97","tag":"workflows.about","payload":payload,"headers":[]}).to_string().into())).unwrap();
        let reply: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        let value = &reply["exit"]["value"];
        let runs = value["runs"]
            .as_array()
            .unwrap_or_else(|| panic!("{reply}"));
        let ids: Vec<_> = runs
            .iter()
            .map(|run| run["runId"].as_str().unwrap())
            .collect();
        assert_eq!(ids, expected_runs);
        assert_eq!(
            value["questions"].as_array().unwrap().len(),
            expected_questions
        );
    }
    let db = rusqlite::Connection::open(base.join("userdata/statev2.sqlite")).unwrap();
    let rpc = |body: Value| Message::Text(body.to_string().into());
    let request = |id, tag| {
        rpc(
            serde_json::json!({"_tag":"Request","id":id,"tag":tag,"payload":{"changes":true},"headers":[]}),
        )
    };
    let ack = |id| rpc(serde_json::json!({"_tag":"Ack","requestId":id}));
    let interrupt = |id| rpc(serde_json::json!({"_tag":"Interrupt","requestId":id}));
    ws.send(request("94", "workflows.subscribe")).unwrap();
    let initial: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(initial["_tag"], "Chunk");
    assert_eq!(initial["requestId"], "94");
    assert_eq!(initial["values"][0]["runs"].as_array().unwrap().len(), 2);
    assert_eq!(initial["values"][0]["questions"][0]["name"], "review");
    ws.send(request("95", "workflows.counts")).unwrap();
    let counts: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(counts["requestId"], "95");
    assert_eq!(
        counts["values"][0],
        serde_json::json!({"needsYou":1,"active":0,"total":2})
    );
    db.execute_batch(
        "UPDATE workflow_runs SET title = 'Reviewed' WHERE run_id = 'run-1';
        UPDATE workflow_waits SET signalled_at = '2026-12-05' WHERE name = 'review';",
    )
    .unwrap();
    ws.send(rpc(serde_json::json!({"_tag":"Request","id":"96","tag":"workflows.subscribe","payload":{},"headers":[]}))).unwrap();
    let whole: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(
        whole["requestId"], "96",
        "unacknowledged streams must not send updates"
    );
    assert_eq!(whole["values"][0]["questions"], serde_json::json!([]));
    ws.send(ack("94")).unwrap();
    let update: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(update["requestId"], "94");
    assert_eq!(update["values"][0]["_tag"], "changed");
    assert_eq!(update["values"][0]["runs"][0]["title"], "Reviewed");
    assert_eq!(
        update["values"][0]["closed"],
        serde_json::json!([{"runId":"run-1","name":"review"}])
    );
    ws.send(ack("95")).unwrap();
    let counts: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(counts["requestId"], "95");
    assert_eq!(counts["values"][0]["needsYou"], 0);
    ws.send(interrupt("95")).unwrap();
    let stopped: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(stopped["requestId"], "95");
    assert_eq!(stopped["exit"]["cause"][0]["_tag"], "Interrupt");
    db.execute(
        "UPDATE workflow_steps SET detail='step updated' WHERE run_id='run-1'",
        [],
    )
    .unwrap();
    ws.send(ack("96")).unwrap();
    let whole: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(whole["requestId"], "96");
    assert_eq!(whole["values"][0]["runs"].as_array().unwrap().len(), 2);
    assert!(whole["values"][0].get("_tag").is_none());
    ws.send(interrupt("96")).unwrap();
    let stopped: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(stopped["requestId"], "96");
    let provider = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = provider.local_addr().unwrap();
    let model_request=serde_json::json!({"_tag":"Request","id":"92","tag":"server.listTextGeneratorModels","headers":[],"payload":{"id":"fixture","config":{"kind":"openaiCompatible","baseUrl":format!("http://{addr}/v1"),"apiKey":"fixture-key"}}}).to_string();
    ws.send(Message::Text(model_request.clone().into()))
        .unwrap();
    provider.set_nonblocking(true).unwrap();
    let end = Instant::now() + Duration::from_secs(4);
    let mut incoming = loop {
        if let Ok((socket, _)) = provider.accept() {
            break socket;
        }
        assert!(Instant::now() < end, "model provider was not contacted");
        thread::sleep(Duration::from_millis(15));
    };
    incoming.set_nonblocking(false).unwrap();
    incoming
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut raw = vec![];
    let mut byte = [0];
    while !raw.ends_with(b"\r\n\r\n") {
        incoming.read_exact(&mut byte).unwrap();
        raw.push(byte[0]);
    }
    let wire = String::from_utf8(raw).unwrap();
    assert!(wire.starts_with("GET /v1/models "));
    assert!(
        wire.to_lowercase()
            .contains("authorization: bearer fixture-key")
    );
    ws.send(Message::Text(r#"{"_tag":"Ping"}"#.into())).unwrap();
    assert_eq!(ws.read().unwrap().to_text().unwrap(), r#"{"_tag":"Pong"}"#);
    let body = r#"{"data":[{"id":"z"},{"id":"a","name":"Model A"}]}"#;
    write!(
        incoming,
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let result: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(result["requestId"], "92");
    assert_eq!(
        result["exit"]["value"]["models"],
        serde_json::json!([{"id":"a","name":"Model A"},{"id":"z","name":"z"}])
    );
    db.execute(
        "INSERT INTO workflow_runs
         (run_id, workflow, idempotency_key, version, engine_tag, title, status, started_at, updated_at)
         VALUES ('socket-cancel', 'review', 'socket-cancel', 1, 'review/1', 'Socket run', 'paused',
                 '2026-12-05', '2026-12-05')",
        [],
    ).unwrap();
    let cancel_request = |id: &str, run_id: &str| {
        rpc(
            serde_json::json!({"_tag":"Request","id":id,"tag":"workflows.cancel",
            "payload":{"runId":run_id,"reason":"superseded"},"headers":[]}),
        )
    };
    ws.send(cancel_request("cancel", "socket-cancel")).unwrap();
    let cancelled: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(
        cancelled,
        serde_json::json!({
            "_tag":"Exit","requestId":"cancel","exit":{"_tag":"Success","value":null}
        })
    );
    let outcome: (String, String) = db
        .query_row(
            "SELECT status, detail FROM workflow_runs WHERE run_id = 'socket-cancel'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(outcome, ("cancelled".into(), "superseded".into()));
    db.execute(
        "UPDATE auth_sessions SET scopes='[\"orchestration:read\"]' WHERE session_id=?1",
        [session["sessionId"].as_str().unwrap()],
    )
    .unwrap();
    ws.send(cancel_request("cancel-denied", "socket-cancel"))
        .unwrap();
    let denied: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(
        denied["exit"]["cause"][0]["error"]["requiredScope"],
        "orchestration:operate"
    );
    ws.send(Message::Text(model_request.into())).unwrap();
    let denied: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(denied["exit"]["_tag"], "Failure");
    assert!(provider.accept().is_err());
    for tag in [
        "server.updateServer",
        "server.updateServerWithProgress",
        "server.commitDesktopUpdate",
    ] {
        ws.send(update_request("update-denied", tag, version, true))
            .unwrap();
        let denied: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(denied["requestId"], "update-denied");
        assert_eq!(
            denied["exit"]["cause"][0]["error"]["requiredScope"],
            "orchestration:operate"
        );
        assert_eq!(
            denied["exit"]["cause"][0]["error"]["requiredPermission"],
            "environment:maintain"
        );
    }
    db.execute(
        "UPDATE auth_sessions SET scopes='[\"settings:write\"]' WHERE session_id=?1",
        [session["sessionId"].as_str().unwrap()],
    )
    .unwrap();
    let ended: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(ended["requestId"], "94");
    assert_eq!(
        ended["exit"]["cause"][0]["error"]["requiredPermission"],
        "orchestration:read"
    );
    assert_eq!(
        auth_request(port, "/api/orchestration/shell", "GET", &header, "").0,
        401
    );
    ws.send(rpc(serde_json::json!({"_tag":"Request","id":"97","tag":"workflows.about","payload":{"subject":"item-1"},"headers":[]}))).unwrap();
    let denied: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(
        denied["exit"]["cause"][0]["error"]["requiredPermission"],
        "orchestration:read"
    );
    ws.send(workflow_request("run-1")).unwrap();
    let denied: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(
        denied["exit"]["cause"][0]["error"]["requiredPermission"],
        "orchestration:read"
    );
    db.execute(
        "UPDATE auth_sessions SET revoked_at=issued_at WHERE session_id=?1",
        [session["sessionId"].as_str().unwrap()],
    )
    .unwrap();
    assert!(matches!(ws.read().unwrap(), Message::Close(_)));
    assert!(connect(url(&token)).is_err());
    assert_eq!(
        auth_request(port, "/api/auth/websocket-ticket/rpc", "POST", &header, "").0,
        401
    );
}

/// An automation a Node server saved fires on its schedule: its prompt starts a thread, the row
/// records the run and moves to its next run, and the run's outcome is followed.
#[test]
fn runs_due_automations_on_their_schedule() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("home");
    let project = temp.path().join("project");
    fs::create_dir_all(&project).unwrap();
    let reservation = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = reservation.local_addr().unwrap().port();
    drop(reservation);
    let mut server = Server(
        Command::new(env!("CARGO_BIN_EXE_appz-code"))
            .args(["serve", "--port", &port.to_string(), "--base-dir"])
            .arg(&base)
            .args(["--host", "127.0.0.1", "--no-browser"])
            .env("PATH", "")
            .env("T3CODE_HOME", &base)
            .env("HOME", &base)
            .env("USERPROFILE", &base)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let state = base.join("userdata");
    let end = Instant::now() + Duration::from_secs(30);
    while !state.join("server-runtime.json").exists() {
        assert!(
            server.0.try_wait().unwrap().is_none(),
            "server exited before readiness"
        );
        assert!(Instant::now() < end, "server failed to publish readiness");
        thread::sleep(Duration::from_millis(30));
    }
    let db = rusqlite::Connection::open(state.join("statev2.sqlite")).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let at = "2026-12-01T00:00:00.000Z";
    db.execute("INSERT INTO projection_projects (project_id,title,workspace_root,scripts_json,created_at,updated_at) VALUES ('project-auto','Automations',?1,'[]',?2,?2)", rusqlite::params![project.to_str().unwrap(), at]).unwrap();
    // Saved by Node: an every-five-minutes task whose run time has come.
    db.execute_batch("INSERT INTO scheduled_tasks (task_id,title,prompt,enabled,schedule_json,project_id,thread_id,
        workspace_strategy_json,model_selection_json,runtime_mode,interaction_mode,created_by,creation_source,created_at,
        updated_at,next_run_at,last_run_at,last_run_status,last_run_error,run_count,webhook_token,webhook_secret,
        last_run_webhook_delivery_id,thread_mode,pending_outcome_thread_id,pending_outcome_message_id)
        VALUES ('scheduled-task:e2e','Daily digest','Summarize the day',1,'{\"type\":\"interval\",\"everyMs\":300000}',
        'project-auto',NULL,'{\"type\":\"root\"}','{\"instanceId\":\"codex\",\"model\":\"gpt-test\"}','full-access','default',
        'user','web','2026-12-01T00:00:00.000Z','2026-12-01T00:00:00.000Z','2026-12-01T00:05:00.000Z',NULL,'never',NULL,0,NULL,NULL,
        NULL,'continue',NULL,NULL);").unwrap();
    let task = || {
        db.query_row(
            "SELECT run_count,last_run_status,last_run_error,next_run_at,last_run_at,thread_id,pending_outcome_message_id
             FROM scheduled_tasks WHERE task_id='scheduled-task:e2e'",
            [],
            |row| Ok(serde_json::json!({
                "runCount": row.get::<_, i64>(0)?, "status": row.get::<_, String>(1)?,
                "error": row.get::<_, Option<String>>(2)?, "next": row.get::<_, Option<String>>(3)?,
                "last": row.get::<_, Option<String>>(4)?, "thread": row.get::<_, Option<String>>(5)?,
                "pending": row.get::<_, Option<String>>(6)?,
            })),
        )
        .unwrap()
    };
    let end = Instant::now() + Duration::from_secs(30);
    while task()["runCount"] == 0 {
        assert!(
            Instant::now() < end,
            "the due automation did not run: {}",
            task()
        );
        thread::sleep(Duration::from_millis(100));
    }
    let fired = task();
    assert!(
        ["succeeded", "failed"].contains(&fired["status"].as_str().unwrap()),
        "{fired}"
    );
    assert_eq!(fired["runCount"], 1, "{fired}");
    // Five minutes after the run, and the first run of a continuing task binds its thread.
    let at =
        |key: &str| chrono::DateTime::parse_from_rfc3339(fired[key].as_str().unwrap()).unwrap();
    let wait = (at("next") - at("last")).num_seconds();
    assert!(
        (300..310).contains(&wait),
        "next run is {wait}s after the run: {fired}"
    );
    let thread_id = fired["thread"]
        .as_str()
        .unwrap_or_else(|| panic!("the run's thread was not bound: {fired}"));
    let (title, message): (String, String) = db
        .query_row(
            "SELECT t.title, m.payload_json FROM orchestration_v2_projection_threads t
             JOIN orchestration_v2_projection_messages m ON m.thread_id=t.thread_id WHERE t.thread_id=?1",
            [thread_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let message: Value = serde_json::from_str(&message).unwrap();
    assert_eq!(title, "Daily digest");
    assert_eq!(message["text"], "Summarize the day");
    assert_eq!(message["scheduledTaskId"], "scheduled-task:e2e");
    assert_eq!(
        (
            message["createdBy"].as_str(),
            message["creationSource"].as_str()
        ),
        (Some("user"), Some("web"))
    );
    // No provider is installed here, so the turn fails; the failure is followed back onto the row.
    let end = Instant::now() + Duration::from_secs(30);
    while task()["pending"] != Value::Null {
        assert!(
            Instant::now() < end,
            "the run's outcome was not followed: {}",
            task()
        );
        thread::sleep(Duration::from_millis(100));
    }
    let followed = task();
    assert_eq!(followed["status"], "failed", "{followed}");
    assert!(
        followed["error"]
            .as_str()
            .is_some_and(|error| error.contains("codex")),
        "{followed}"
    );
    assert_eq!(followed["runCount"], 1, "{followed}");
}

type Socket = tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>;

/// One request and its reply; the frames of other requests are not expected in between.
fn rpc(ws: &mut Socket, id: &str, tag: &str, payload: Value) -> Value {
    let request =
        serde_json::json!({"_tag":"Request","id":id,"tag":tag,"payload":payload,"headers":[]});
    ws.send(tungstenite::Message::Text(request.to_string().into()))
        .unwrap();
    let reply: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(reply["requestId"], id, "{reply}");
    reply
}

/// The automations `scheduledTasks.subscribe` shows right now.
fn listed_automations(ws: &mut Socket, id: &str) -> Vec<Value> {
    let first = rpc(ws, id, "scheduledTasks.subscribe", serde_json::json!({}));
    let tasks = first["values"][0]["tasks"]
        .as_array()
        .unwrap_or_else(|| panic!("{first}"))
        .clone();
    ws.send(tungstenite::Message::Text(
        format!(r#"{{"_tag":"Interrupt","requestId":"{id}"}}"#).into(),
    ))
    .unwrap();
    let closed: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(closed["exit"]["cause"][0]["_tag"], "Interrupt", "{closed}");
    tasks
}

/// Automations are created, paused, run by hand and deleted over the socket as Node's RPCs do, the
/// list stream shows each change, and a session that cannot operate changes nothing.
#[test]
fn edits_and_runs_automations_over_the_socket() {
    use tungstenite::connect;
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("home");
    let project = temp.path().join("project");
    fs::create_dir_all(&project).unwrap();
    let reservation = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = reservation.local_addr().unwrap().port();
    drop(reservation);
    let _server = Server(
        Command::new(env!("CARGO_BIN_EXE_appz-code"))
            .args(["serve", "--port", &port.to_string(), "--base-dir"])
            .arg(&base)
            .args(["--host", "127.0.0.1", "--no-browser"])
            .env("PATH", "")
            .env("T3CODE_HOME", &base)
            .env("HOME", &base)
            .env("USERPROFILE", &base)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let state = base.join("userdata");
    let end = Instant::now() + Duration::from_secs(30);
    while !state.join("server-runtime.json").exists() {
        assert!(Instant::now() < end, "server failed to publish readiness");
        thread::sleep(Duration::from_millis(30));
    }
    let db = rusqlite::Connection::open(state.join("statev2.sqlite")).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let at = "2026-12-01T00:00:00.000Z";
    db.execute("INSERT INTO projection_projects (project_id,title,workspace_root,scripts_json,created_at,updated_at) VALUES ('project-auto','Automations',?1,'[]',?2,?2)", rusqlite::params![project.to_str().unwrap(), at]).unwrap();
    let socket = |scopes: &[&str]| -> Socket {
        let mut issue = Command::new(env!("CARGO_BIN_EXE_appz-code"));
        issue
            .args(["auth", "session", "issue", "--token-only", "--base-dir"])
            .arg(&base);
        for scope in scopes {
            issue.args(["--scope", scope]);
        }
        let issued = issue
            .env("PATH", "")
            .env("HOME", &base)
            .env("USERPROFILE", &base)
            .output()
            .unwrap();
        assert!(
            issued.status.success(),
            "{}",
            String::from_utf8_lossy(&issued.stderr)
        );
        let token = std::str::from_utf8(&issued.stdout)
            .unwrap()
            .trim()
            .to_owned();
        let (status, _, ticket) = auth_request(
            port,
            "/api/auth/websocket-ticket/rpc",
            "POST",
            &format!("Authorization: Bearer {token}\r\n"),
            "",
        );
        assert_eq!(status, 200, "{ticket}");
        let url = format!(
            "ws://127.0.0.1:{port}/ws?orchestrationProtocol=2&wsTicket={}",
            ticket["ticket"].as_str().unwrap()
        );
        let (ws, _) = connect(url).unwrap();
        if let tungstenite::stream::MaybeTlsStream::Plain(stream) = ws.get_ref() {
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
        }
        ws
    };
    let mut operator = socket(&["orchestration:read", "orchestration:operate"]);
    let task = |changes: Value| {
        let mut payload = serde_json::json!({
            "commandId": "e2e-create", "title": "Daily digest", "prompt": "Summarize the day", "enabled": true,
            "schedule": {"type": "interval", "everyMs": 300000}, "projectId": "project-auto",
            "workspaceStrategy": {"type": "root"}, "modelSelection": {"instanceId": "codex", "model": "gpt-test"},
            "runtimeMode": "full-access", "interactionMode": "default",
        });
        for (key, value) in changes.as_object().unwrap() {
            payload[key] = value.clone();
        }
        payload
    };

    // Create: the reply and the list both carry the task, with its first run five minutes out.
    let created = rpc(
        &mut operator,
        "create",
        "scheduledTasks.upsert",
        task(serde_json::json!({})),
    );
    assert_eq!(created["exit"]["_tag"], "Success", "{created}");
    let created = &created["exit"]["value"]["task"];
    let id = created["id"].as_str().unwrap().to_owned();
    assert_eq!(id, "scheduled-task:e2e-create");
    assert_eq!(
        (created["enabled"].as_bool(), created["runCount"].as_i64()),
        (Some(true), Some(0))
    );
    let first_run =
        chrono::DateTime::parse_from_rfc3339(created["nextRunAt"].as_str().unwrap()).unwrap();
    let wait = (first_run.to_utc() - chrono::Utc::now()).num_seconds();
    assert!(
        (290..=300).contains(&wait),
        "first run is {wait}s away: {created}"
    );
    let tasks = listed_automations(&mut operator, "list-1");
    assert_eq!(
        (
            tasks.len(),
            tasks[0]["id"].as_str(),
            tasks[0]["title"].as_str()
        ),
        (1, Some(id.as_str()), Some("Daily digest"))
    );
    assert!(tasks[0]["webhook"].is_null(), "{tasks:?}");

    // Edit: a new title keeps the pending run; a new schedule restarts the clock.
    let renamed = rpc(
        &mut operator,
        "rename",
        "scheduledTasks.upsert",
        task(serde_json::json!({"id": id, "title": "Renamed"})),
    );
    assert_eq!(
        renamed["exit"]["value"]["task"]["title"], "Renamed",
        "{renamed}"
    );
    assert_eq!(
        renamed["exit"]["value"]["task"]["nextRunAt"], created["nextRunAt"],
        "{renamed}"
    );
    let hourly = rpc(
        &mut operator,
        "hourly",
        "scheduledTasks.upsert",
        task(serde_json::json!({"id": id, "schedule": {"type": "interval", "everyMs": 3600000}})),
    );
    assert_ne!(
        hourly["exit"]["value"]["task"]["nextRunAt"], created["nextRunAt"],
        "{hourly}"
    );

    // Errors reach the client as Node's ScheduledTaskError; what the contract refuses is a defect.
    let past = rpc(
        &mut operator,
        "past",
        "scheduledTasks.upsert",
        task(
            serde_json::json!({"commandId": "e2e-past", "schedule": {"type": "once", "runAt": "2020-01-01T00:00:00Z"}}),
        ),
    );
    assert_eq!(
        past["exit"]["cause"][0]["error"],
        serde_json::json!({
            "_tag": "ScheduledTaskError", "message": "The run time has passed. Pick a time in the future.", "taskId": "scheduled-task:e2e-past",
        }),
        "{past}"
    );
    let missing = rpc(
        &mut operator,
        "missing",
        "scheduledTasks.setEnabled",
        serde_json::json!({"id": "scheduled-task:none", "enabled": true}),
    );
    assert_eq!(
        missing["exit"]["cause"][0]["error"]["message"], "Schedule task not found.",
        "{missing}"
    );
    // A worktree on a folder that is not a Git repository is saved, and shown, as running in the folder.
    let worktree = rpc(
        &mut operator,
        "worktree",
        "scheduledTasks.upsert",
        task(serde_json::json!({
            "commandId": "e2e-worktree", "enabled": false,
            "workspaceStrategy": {"type": "worktree", "baseRef": "main"},
        })),
    );
    assert_eq!(
        worktree["exit"]["value"]["task"]["workspaceStrategy"],
        serde_json::json!({"type": "root"}),
        "{worktree}"
    );
    let fresh = rpc(
        &mut operator,
        "fresh",
        "scheduledTasks.upsert",
        task(serde_json::json!({"commandId": "e2e-fresh", "threadMode": "fresh_session"})),
    );
    assert_eq!(fresh["exit"]["_tag"], "Success", "{fresh}");
    let fresh = &fresh["exit"]["value"]["task"];
    assert_eq!(fresh["threadMode"], "fresh_session", "{fresh}");
    let tasks = listed_automations(&mut operator, "list-fresh");
    let listed = tasks.iter().find(|task| task["id"] == fresh["id"]).unwrap();
    assert_eq!(listed["threadMode"], "fresh_session", "{listed}");
    let removed = rpc(
        &mut operator,
        "unfresh",
        "scheduledTasks.delete",
        serde_json::json!({"id": fresh["id"]}),
    );
    assert_eq!(removed["exit"]["_tag"], "Success", "{removed}");
    let removed = rpc(
        &mut operator,
        "unworktree",
        "scheduledTasks.delete",
        serde_json::json!({"id": "scheduled-task:e2e-worktree"}),
    );
    assert_eq!(removed["exit"]["_tag"], "Success", "{removed}");
    let invalid = rpc(
        &mut operator,
        "invalid",
        "scheduledTasks.upsert",
        task(serde_json::json!({"schedule": {"type": "interval", "everyMs": 1000}})),
    );
    assert_eq!(invalid["exit"]["cause"][0]["_tag"], "Die", "{invalid}");
    assert_eq!(listed_automations(&mut operator, "list-2").len(), 1);

    // Pause: the stream shows it off with no next run.
    let paused = rpc(
        &mut operator,
        "pause",
        "scheduledTasks.setEnabled",
        serde_json::json!({"id": id, "enabled": false}),
    );
    assert_eq!(
        paused["exit"]["value"]["task"]["enabled"], false,
        "{paused}"
    );
    let tasks = listed_automations(&mut operator, "list-3");
    assert_eq!(
        (
            tasks[0]["enabled"].as_bool(),
            tasks[0]["nextRunAt"].is_null()
        ),
        (Some(false), true),
        "{tasks:?}"
    );

    // Run now: a paused task runs on request, and the run is recorded.
    let ran = rpc(
        &mut operator,
        "run",
        "scheduledTasks.runNow",
        serde_json::json!({"id": id}),
    );
    assert_eq!(ran["exit"]["_tag"], "Success", "{ran}");
    let ran = &ran["exit"]["value"]["task"];
    assert_eq!(ran["runCount"], 1, "{ran}");
    assert!(
        ["succeeded", "failed"].contains(&ran["lastRunStatus"].as_str().unwrap()),
        "{ran}"
    );
    assert!(
        ran["lastRunAt"].is_string() && ran["nextRunAt"].is_null(),
        "{ran}"
    );
    assert_eq!(
        listed_automations(&mut operator, "list-4")[0]["runCount"],
        1
    );

    // A session that can read but not operate is refused each call, and nothing changes.
    let mut reader = socket(&["orchestration:read"]);
    for (tag, payload) in [
        (
            "scheduledTasks.upsert",
            task(serde_json::json!({"commandId": "e2e-denied"})),
        ),
        (
            "scheduledTasks.setEnabled",
            serde_json::json!({"id": id, "enabled": true}),
        ),
        ("scheduledTasks.runNow", serde_json::json!({"id": id})),
        ("scheduledTasks.delete", serde_json::json!({"id": id})),
    ] {
        let denied = rpc(&mut reader, "denied", tag, payload);
        let error = &denied["exit"]["cause"][0]["error"];
        assert_eq!(
            error["_tag"], "EnvironmentAuthorizationError",
            "{tag}: {denied}"
        );
        assert_eq!(
            (
                error["requiredScope"].as_str(),
                error["requiredPermission"].as_str()
            ),
            (Some("orchestration:operate"), Some("orchestration:operate")),
            "{tag}"
        );
    }
    let (count, enabled, runs): (i64, bool, i64) = db
        .query_row(
            "SELECT count(*),max(enabled),max(run_count) FROM scheduled_tasks",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!((count, enabled, runs), (1, false, 1));
    let seen = listed_automations(&mut reader, "reader-list");
    assert_eq!(seen.len(), 1, "a reader still sees the list");

    // Delete: the task, and the list, are empty again; deleting twice is not an error.
    let deleted = rpc(
        &mut operator,
        "delete",
        "scheduledTasks.delete",
        serde_json::json!({"id": id}),
    );
    assert_eq!(
        deleted["exit"]["value"],
        serde_json::json!({"id": id}),
        "{deleted}"
    );
    assert_eq!(
        rpc(
            &mut operator,
            "delete-again",
            "scheduledTasks.delete",
            serde_json::json!({"id": id})
        )["exit"]["_tag"],
        "Success"
    );
    assert!(listed_automations(&mut operator, "list-5").is_empty());
}

/// A request to the server with its status, headers and JSON body; the body is sent as given.
fn hook_request(
    port: u16,
    method: &str,
    path: &str,
    host: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, std::collections::BTreeMap<String, String>, Value) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if !body.is_empty() {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).unwrap();
    stream.write_all(body).unwrap();
    let mut bytes = vec![];
    let _ = stream.read_to_end(&mut bytes);
    let sep = bytes
        .windows(4)
        .position(|s| s == b"\r\n\r\n")
        .unwrap_or_else(|| panic!("no response to {method} {path}"));
    let text = std::str::from_utf8(&bytes[..sep]).unwrap();
    let mut lines = text.lines();
    let status = lines
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers = lines
        .filter_map(|line| line.split_once(": "))
        .map(|(name, value)| (name.to_lowercase(), value.to_owned()))
        .collect();
    (
        status,
        headers,
        serde_json::from_slice(&bytes[sep + 4..]).unwrap_or(Value::Null),
    )
}

/// Calling an automation's hook URL runs it, as Node's webhook route does: the request is checked
/// against the token and the signature, the run is a thread with the templated prompt, the delivery
/// is logged, a rotated token retires the old URL, and only a session that can operate reads the
/// log or rotates.
#[test]
fn runs_automations_when_their_hook_url_is_called() {
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    use tungstenite::connect;
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("home");
    let project = temp.path().join("project");
    fs::create_dir_all(&project).unwrap();
    let reservation = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = reservation.local_addr().unwrap().port();
    drop(reservation);
    let _server = Server(
        Command::new(env!("CARGO_BIN_EXE_appz-code"))
            .args(["serve", "--port", &port.to_string(), "--base-dir"])
            .arg(&base)
            .args(["--host", "127.0.0.1", "--no-browser"])
            .env("PATH", "")
            .env("T3CODE_HOME", &base)
            .env("HOME", &base)
            .env("USERPROFILE", &base)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let state = base.join("userdata");
    let end = Instant::now() + Duration::from_secs(30);
    while !state.join("server-runtime.json").exists() {
        assert!(Instant::now() < end, "server failed to publish readiness");
        thread::sleep(Duration::from_millis(30));
    }
    let db = rusqlite::Connection::open(state.join("statev2.sqlite")).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let at = "2026-12-01T00:00:00.000Z";
    db.execute("INSERT INTO projection_projects (project_id,title,workspace_root,scripts_json,created_at,updated_at) VALUES ('project-auto','Automations',?1,'[]',?2,?2)", rusqlite::params![project.to_str().unwrap(), at]).unwrap();
    let socket = |scopes: &[&str]| -> Socket {
        let mut issue = Command::new(env!("CARGO_BIN_EXE_appz-code"));
        issue
            .args(["auth", "session", "issue", "--token-only", "--base-dir"])
            .arg(&base);
        for scope in scopes {
            issue.args(["--scope", scope]);
        }
        let issued = issue
            .env("PATH", "")
            .env("HOME", &base)
            .env("USERPROFILE", &base)
            .output()
            .unwrap();
        assert!(
            issued.status.success(),
            "{}",
            String::from_utf8_lossy(&issued.stderr)
        );
        let token = std::str::from_utf8(&issued.stdout)
            .unwrap()
            .trim()
            .to_owned();
        let (status, _, ticket) = auth_request(
            port,
            "/api/auth/websocket-ticket/rpc",
            "POST",
            &format!("Authorization: Bearer {token}\r\n"),
            "",
        );
        assert_eq!(status, 200, "{ticket}");
        let url = format!(
            "ws://127.0.0.1:{port}/ws?orchestrationProtocol=2&wsTicket={}",
            ticket["ticket"].as_str().unwrap()
        );
        let (ws, _) = connect(url).unwrap();
        if let tungstenite::stream::MaybeTlsStream::Plain(stream) = ws.get_ref() {
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
        }
        ws
    };
    let mut operator = socket(&["orchestration:read", "orchestration:operate"]);
    let upsert = |command_id: &str, title: &str, prompt: &str, enabled: bool, schedule: Value| {
        serde_json::json!({
            "commandId": command_id, "title": title, "prompt": prompt, "enabled": enabled, "schedule": schedule,
            "projectId": "project-auto", "workspaceStrategy": {"type": "root"}, "modelSelection": {"instanceId": "codex", "model": "gpt-test"},
            "runtimeMode": "full-access", "interactionMode": "default",
        })
    };
    let signed_schedule = serde_json::json!({"type": "webhook", "signature": {"header": "X-Hub-Signature-256", "encoding": "hex", "prefix": "sha256=", "secret": "s3cret"}});
    let created = rpc(
        &mut operator,
        "create",
        "scheduledTasks.upsert",
        upsert(
            "hook",
            "Review PRs",
            "Review this PR: {{body.pull_request.url}}",
            true,
            signed_schedule,
        ),
    );
    assert_eq!(created["exit"]["_tag"], "Success", "{created}");
    let id = created["exit"]["value"]["task"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(id, "scheduled-task:hook");
    let path = created["exit"]["value"]["task"]["webhook"]["path"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        path.starts_with("/api/hooks/scheduled-task%3Ahook/"),
        "{path}"
    );

    let body = br#"{"pull_request":{"url":"https://github.com/org/repo/pull/45"}}"#;
    let sign = |secret: &str, body: &[u8]| {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body);
        let tag: String = mac
            .finalize()
            .into_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        format!("sha256={tag}")
    };
    // Senders call from anywhere: the host is not this server's, and nothing is a session.
    let call = |path: &str, signature: Option<&str>, body: &[u8]| {
        let mut headers = vec![
            ("Content-Type", "application/json"),
            ("X-GitHub-Event", "pull_request"),
        ];
        if let Some(signature) = signature {
            headers.push(("X-Hub-Signature-256", signature));
        }
        hook_request(port, "POST", path, "hooks.example.test", &headers, body)
    };
    let wrong = format!("{}/wrong-token", path.rsplit_once('/').unwrap().0);
    let (status, headers, reply) = call(&wrong, Some(&sign("s3cret", body)), body);
    assert_eq!(
        (
            status,
            headers["x-t3-hook-outcome"].as_str(),
            &reply["error"]
        ),
        (404, "not_found", &Value::from("hook_not_found")),
        "{reply}"
    );
    let (status, headers, reply) = call(&path, None, body);
    assert_eq!(
        (
            status,
            headers["x-t3-hook-outcome"].as_str(),
            &reply["error"]
        ),
        (401, "rejected_signature", &Value::from("invalid_signature")),
        "{reply}"
    );
    let (status, _, reply) = call(&path, Some(&sign("not-the-secret", body)), body);
    assert_eq!(
        (status, &reply["error"]),
        (401, &Value::from("invalid_signature")),
        "{reply}"
    );
    let (status, headers, reply) = hook_request(
        port,
        "POST",
        &path,
        "hooks.example.test",
        &[("Content-Length", "1048577")],
        b"",
    );
    assert_eq!(
        (
            status,
            headers["x-t3-hook-outcome"].as_str(),
            &reply["error"]
        ),
        (413, "body_too_large", &Value::from("body_too_large")),
        "{reply}"
    );
    let (status, headers, _) = hook_request(port, "HEAD", &path, "hooks.example.test", &[], b"");
    assert_eq!(
        (status, headers["allow"].as_str()),
        (405, "GET, POST, PUT, PATCH")
    );
    let (status, ..) = hook_request(
        port,
        "POST",
        "/api/hooks/scheduled-task%3Ahook",
        "hooks.example.test",
        &[],
        b"{}",
    );
    assert_eq!(status, 404);

    // A valid delivery runs the task: a thread with the prompt the request filled in.
    let (status, headers, reply) = call(&path, Some(&sign("s3cret", body)), body);
    assert_eq!(
        (status, headers["x-t3-hook-outcome"].as_str()),
        (202, "accepted"),
        "{reply}"
    );
    let delivery = reply["deliveryId"].as_str().unwrap().to_owned();
    assert!(delivery.starts_with("delivery:"), "{delivery}");
    let task = || {
        db.query_row("SELECT run_count,last_run_status,last_run_webhook_delivery_id,next_run_at FROM scheduled_tasks WHERE task_id='scheduled-task:hook'", [], |row| {
            Ok(serde_json::json!({"runCount": row.get::<_, i64>(0)?, "status": row.get::<_, String>(1)?, "delivery": row.get::<_, Option<String>>(2)?, "next": row.get::<_, Option<String>>(3)?}))
        })
        .unwrap()
    };
    let end = Instant::now() + Duration::from_secs(30);
    while task()["runCount"] == 0 {
        assert!(Instant::now() < end, "the delivery did not run: {}", task());
        thread::sleep(Duration::from_millis(100));
    }
    let ran = task();
    assert_eq!(
        (
            ran["runCount"].as_i64(),
            ran["delivery"].as_str(),
            ran["next"].is_null()
        ),
        (Some(1), Some(delivery.as_str()), true),
        "{ran}"
    );
    let (title, message): (String, String) = db
        .query_row(
            "SELECT t.title, m.payload_json FROM orchestration_v2_projection_threads t
             JOIN orchestration_v2_projection_messages m ON m.thread_id=t.thread_id WHERE m.payload_json LIKE '%scheduled-task:hook%'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let message: Value = serde_json::from_str(&message).unwrap();
    let text = message["text"].as_str().unwrap();
    assert_eq!(title, "Review PRs");
    assert!(
        text.starts_with("Review this PR: <webhook-data-")
            && text.contains(">https://github.com/org/repo/pull/45</webhook-data-"),
        "{text}"
    );
    assert_eq!(message["scheduledTaskId"], "scheduled-task:hook");

    // The log shows what happened to each request, with the body and the prompt.
    let listed = rpc(
        &mut operator,
        "log",
        "scheduledTasks.listWebhookDeliveries",
        serde_json::json!({"id": id, "acceptAnyOutcome": true}),
    );
    assert_eq!(listed["exit"]["_tag"], "Success", "{listed}");
    let deliveries = listed["exit"]["value"]["deliveries"].as_array().unwrap();
    let mut outcomes: Vec<_> = deliveries
        .iter()
        .map(|d| {
            (
                d["outcome"].as_str().unwrap(),
                d["signatureVerified"].as_bool().unwrap(),
            )
        })
        .collect();
    outcomes.sort();
    assert_eq!(
        outcomes,
        [
            ("accepted", true),
            ("rejected_signature", false),
            ("rejected_signature", false)
        ],
        "{listed}"
    );
    let accepted = deliveries
        .iter()
        .find(|d| d["outcome"] == "accepted")
        .unwrap();
    assert_eq!(
        (
            accepted["id"].as_str(),
            accepted["method"].as_str(),
            accepted["contentType"].as_str()
        ),
        (
            Some(delivery.as_str()),
            Some("POST"),
            Some("application/json")
        )
    );
    let read = rpc(
        &mut operator,
        "read",
        "scheduledTasks.getWebhookDelivery",
        serde_json::json!({"id": id, "deliveryId": delivery}),
    );
    let read = &read["exit"]["value"]["delivery"];
    assert_eq!(read["body"].as_str().unwrap().as_bytes(), body, "{read}");
    assert_eq!(read["renderedPrompt"], text);
    assert_eq!(
        read["headers"]["x-hub-signature-256"], "[redacted]",
        "{read}"
    );
    assert_eq!(read["headers"]["x-github-event"], "pull_request");
    let unknown = rpc(
        &mut operator,
        "unknown",
        "scheduledTasks.getWebhookDelivery",
        serde_json::json!({"id": id, "deliveryId": "delivery:none"}),
    );
    assert_eq!(
        unknown["exit"]["cause"][0]["error"],
        serde_json::json!({"_tag": "ScheduledTaskError", "message": "Webhook delivery not found.", "taskId": id}),
        "{unknown}"
    );

    // A rotation retires the old URL.
    let rotated = rpc(
        &mut operator,
        "rotate",
        "scheduledTasks.rotateWebhookToken",
        serde_json::json!({"id": id}),
    );
    assert_eq!(rotated["exit"]["_tag"], "Success", "{rotated}");
    let fresh = rotated["exit"]["value"]["task"]["webhook"]["path"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(fresh, path);
    let (status, ..) = call(&path, Some(&sign("s3cret", body)), body);
    assert_eq!(status, 404, "the old URL still works");
    let (status, ..) = call(&fresh, Some(&sign("s3cret", body)), body);
    assert_eq!(status, 202);
    let end = Instant::now() + Duration::from_secs(30);
    while task()["runCount"] != 2 {
        assert!(
            Instant::now() < end,
            "the delivery to the new URL did not run: {}",
            task()
        );
        thread::sleep(Duration::from_millis(100));
    }
    let timer = rpc(
        &mut operator,
        "timer",
        "scheduledTasks.upsert",
        upsert(
            "timer",
            "Timer",
            "Tick",
            false,
            serde_json::json!({"type": "interval", "everyMs": 300000}),
        ),
    );
    assert_eq!(timer["exit"]["_tag"], "Success", "{timer}");
    let refused = rpc(
        &mut operator,
        "refused",
        "scheduledTasks.rotateWebhookToken",
        serde_json::json!({"id": "scheduled-task:timer"}),
    );
    assert_eq!(
        refused["exit"]["cause"][0]["error"]["message"], "Only webhook tasks have a URL token.",
        "{refused}"
    );

    // A request that names no hook with this token is answered without waiting for its body.
    let (status, headers, _) = hook_request(
        port,
        "POST",
        &wrong,
        "hooks.example.test",
        &[("Content-Length", "100")],
        b"",
    );
    assert_eq!(
        (status, headers["x-t3-hook-outcome"].as_str()),
        (404, "not_found")
    );

    // Requests that fall in one window run once, when the window closes, without holding up the
    // scheduler.
    let windowed = rpc(
        &mut operator,
        "windowed",
        "scheduledTasks.upsert",
        upsert(
            "windowed",
            "Windowed",
            "Look at {{body.pull_request.url}}",
            true,
            serde_json::json!({
                "type": "webhook", "dedupe": {"coalesceKey": "{{body.pull_request.url}}", "coalesceWindowSeconds": 10},
            }),
        ),
    );
    assert_eq!(windowed["exit"]["_tag"], "Success", "{windowed}");
    let window_path = windowed["exit"]["value"]["task"]["webhook"]["path"]
        .as_str()
        .unwrap()
        .to_owned();
    let (status, headers, _) = call(&window_path, None, body);
    assert_eq!(
        (status, headers["x-t3-hook-outcome"].as_str()),
        (202, "accepted")
    );
    let (status, headers, _) = call(&window_path, None, body);
    assert_eq!(
        (status, headers["x-t3-hook-outcome"].as_str()),
        (202, "coalesced")
    );
    let window_runs = || {
        db.query_row(
            "SELECT run_count FROM scheduled_tasks WHERE task_id='scheduled-task:windowed'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
    };
    assert_eq!(window_runs(), 0, "the window is still open");
    let end = Instant::now() + Duration::from_secs(45);
    while window_runs() == 0 {
        assert!(Instant::now() < end, "the window did not run");
        thread::sleep(Duration::from_millis(200));
    }
    thread::sleep(Duration::from_secs(2));
    assert_eq!(window_runs(), 1, "the window ran once");

    // A session that can read but not operate sees neither the log nor a new token.
    let mut reader = socket(&["orchestration:read"]);
    for (tag, payload) in [
        (
            "scheduledTasks.rotateWebhookToken",
            serde_json::json!({"id": id}),
        ),
        (
            "scheduledTasks.listWebhookDeliveries",
            serde_json::json!({"id": id}),
        ),
        (
            "scheduledTasks.getWebhookDelivery",
            serde_json::json!({"id": id, "deliveryId": delivery}),
        ),
    ] {
        let denied = rpc(&mut reader, "denied", tag, payload);
        let error = &denied["exit"]["cause"][0]["error"];
        assert_eq!(
            error["_tag"], "EnvironmentAuthorizationError",
            "{tag}: {denied}"
        );
        assert_eq!(
            (
                error["requiredScope"].as_str(),
                error["requiredPermission"].as_str()
            ),
            (Some("orchestration:operate"), Some("orchestration:operate")),
            "{tag}"
        );
    }
    // Nothing the reader asked for changed the token: the URL it would have rotated still works.
    let (status, ..) = call(&fresh, Some(&sign("s3cret", body)), body);
    assert_eq!(status, 202);
}

/// Settings' Reclaim stops a service-managed server, and the next start repairs the database.
#[test]
fn reclaims_database_space_across_a_restart() {
    use tungstenite::connect;
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("home");
    let state = base.join("userdata");
    let reservation = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = reservation.local_addr().unwrap().port();
    drop(reservation);
    let serve = || {
        let _ = fs::remove_file(state.join("server-runtime.json"));
        let server = Server(
            Command::new(env!("CARGO_BIN_EXE_appz-code"))
                .args(["serve", "--port", &port.to_string(), "--base-dir"])
                .arg(&base)
                .args(["--host", "127.0.0.1", "--no-browser"])
                .env("PATH", "")
                .env("T3CODE_HOME", &base)
                .env("HOME", &base)
                .env("USERPROFILE", &base)
                .env("T3CODE_NATIVE_SERVICE_LAUNCHER", "1")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let end = Instant::now() + Duration::from_secs(60);
        while !state.join("server-runtime.json").exists() {
            assert!(Instant::now() < end, "server failed to publish readiness");
            thread::sleep(Duration::from_millis(30));
        }
        server
    };
    let socket = || -> Socket {
        let issued = Command::new(env!("CARGO_BIN_EXE_appz-code"))
            .args(["auth", "session", "issue", "--token-only", "--base-dir"])
            .arg(&base)
            .args([
                "--scope",
                "orchestration:read",
                "--scope",
                "environment:maintain",
            ])
            .env("PATH", "")
            .env("HOME", &base)
            .env("USERPROFILE", &base)
            .output()
            .unwrap();
        assert!(
            issued.status.success(),
            "{}",
            String::from_utf8_lossy(&issued.stderr)
        );
        let token = std::str::from_utf8(&issued.stdout)
            .unwrap()
            .trim()
            .to_owned();
        let (status, _, ticket) = auth_request(
            port,
            "/api/auth/websocket-ticket/rpc",
            "POST",
            &format!("Authorization: Bearer {token}\r\n"),
            "",
        );
        assert_eq!(status, 200, "{ticket}");
        let url = format!(
            "ws://127.0.0.1:{port}/ws?orchestrationProtocol=2&wsTicket={}",
            ticket["ticket"].as_str().unwrap()
        );
        let (ws, _) = connect(url).unwrap();
        if let tungstenite::stream::MaybeTlsStream::Plain(stream) = ws.get_ref() {
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
        }
        ws
    };
    let storage = |ws: &mut Socket| {
        rpc(
            ws,
            "storage",
            "server.getDatabaseStorage",
            serde_json::json!({}),
        )["values"][0]
            .clone()
    };

    // A database from before incremental auto_vacuum.
    drop(serve());
    let db = rusqlite::Connection::open(state.join("statev2.sqlite")).unwrap();
    db.execute_batch(
        "PRAGMA journal_mode=DELETE; PRAGMA auto_vacuum=NONE; VACUUM; PRAGMA journal_mode=WAL",
    )
    .unwrap();
    drop(db);

    let mut server = serve();
    let mut ws = socket();
    let before = storage(&mut ws);
    assert_eq!(
        (
            before["incrementalVacuumEnabled"].as_bool(),
            before["canReclaim"].as_bool()
        ),
        (Some(false), Some(true)),
        "{before}"
    );
    let reply = rpc(
        &mut ws,
        "reclaim",
        "server.reclaimDatabaseSpace",
        serde_json::json!({}),
    );
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let end = Instant::now() + Duration::from_secs(20);
    while server.0.try_wait().unwrap().is_none() {
        assert!(
            Instant::now() < end,
            "the server did not stop for the repair"
        );
        thread::sleep(Duration::from_millis(50));
    }

    let _server = serve();
    let after = storage(&mut socket());
    assert_eq!(after["incrementalVacuumEnabled"], true, "{after}");
    assert!(after["reclaimFailure"].is_null(), "{after}");
    assert!(!state.join("reclaim-requested").exists());
}
