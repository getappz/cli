use serde_json::{Value, json};
use std::{
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use tungstenite::{Message, connect};

struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn http_get(port: u16, path: &str) -> Option<u16> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    )
    .ok()?;
    let mut buf = [0u8; 256];
    let n = stream.read(&mut buf).ok()?;
    let head = std::str::from_utf8(&buf[..n]).ok()?;
    head.split_ascii_whitespace().nth(1)?.parse().ok()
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
        .set_read_timeout(Some(Duration::from_secs(4)))
        .unwrap();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{headers}\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap();
    (
        head.split_ascii_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap(),
        head.to_string(),
        serde_json::from_str(body).unwrap_or(Value::Null),
    )
}

fn wait_ready(port: u16) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if http_get(port, "/.well-known/t3/environment") == Some(200) {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
    panic!("server did not become ready on port {port}");
}

fn rpc_call(
    ws: &mut tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>,
    id: &str,
    tag: &str,
    payload: Value,
) -> Value {
    let req = json!({
        "_tag": "Request",
        "id": id,
        "tag": tag,
        "payload": payload,
        "traceId": "00000000000000000000000000000000",
        "spanId": "0000000000000000",
        "sampled": false,
        "headers": [],
    });
    ws.send(Message::Text(req.to_string().into())).unwrap();
    loop {
        let Message::Text(text) = ws.read().unwrap() else {
            continue;
        };
        let frame: Value = serde_json::from_str(&text).unwrap();
        if frame["requestId"] == id && frame["_tag"] == "Exit" {
            assert_eq!(
                frame["exit"]["_tag"], "Success",
                "rpc {tag} failed: {frame}"
            );
            return frame["exit"]["value"].clone();
        }
    }
}

fn setup_trace_logs(base: &Path) {
    let logs = base.join("logs");
    fs::create_dir_all(&logs).unwrap();
    let span1 = json!({
        "name": "rpc.health",
        "traceId": "trace-1",
        "spanId": "span-1",
        "startTimeUnixNano": "1700000000000000000",
        "endTimeUnixNano": "1700000000050000000",
        "durationMs": 50.0,
        "exit": { "_tag": "Success" },
        "events": [{
            "name": "Slow check",
            "timeUnixNano": "1700000000025000000",
            "attributes": { "effect.logLevel": "Warning" }
        }]
    });
    let span2 = json!({
        "name": "rpc.broken",
        "traceId": "trace-2",
        "spanId": "span-2",
        "startTimeUnixNano": "1700000001000000000",
        "endTimeUnixNano": "1700000002200000000",
        "durationMs": 1200.0,
        "exit": { "_tag": "Failure", "cause": "boom" },
        "events": []
    });
    fs::write(logs.join("server.trace.ndjson.1"), format!("{span1}\n")).unwrap();
    fs::write(logs.join("server.trace.ndjson"), format!("{span2}\n")).unwrap();
}

#[test]
fn diagnostics_rpcs_return_structured_data_over_websocket() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().join("home");
    setup_trace_logs(&base.join("userdata"));

    let client = temp.path().join("client");
    fs::create_dir_all(&client).unwrap();
    fs::write(client.join("index.html"), "<html>ok</html>").unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    let exe = env!("CARGO_BIN_EXE_appz-code");
    let _server = Server(
        Command::new(exe)
            .args(["serve", "--port", &port.to_string(), "--base-dir"])
            .arg(&base)
            .args(["--host", "127.0.0.1", "--no-browser"])
            .env("T3CODE_DESKTOP_CLIENT_DIR", &client)
            // The server appends its own spans to the seeded trace file. Keep them buffered so
            // a slow runner cannot flush them before the counts below are read.
            .env("T3CODE_TRACE_BATCH_WINDOW_MS", "600000")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait_ready(port);

    let pair = Command::new(exe)
        .args([
            "pair",
            "--scope",
            "orchestration:read",
            "--scope",
            "diagnostics:read",
            "--scope",
            "environment:maintain",
            "--base-dir",
        ])
        .arg(&base)
        .output()
        .unwrap();
    assert!(pair.status.success());
    let stdout = String::from_utf8(pair.stdout).unwrap();
    let code = stdout
        .lines()
        .find_map(|l| l.strip_prefix("Token: "))
        .unwrap();

    let (status, headers, _) = auth_request(
        port,
        "/api/auth/browser-session",
        "POST",
        "",
        &json!({ "credential": code }).to_string(),
    );
    assert_eq!(status, 200);
    let cookie = headers
        .lines()
        .find_map(|s| s.strip_prefix("set-cookie: "))
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let cookie_hdr = format!("Cookie: {cookie}\r\n");

    let (t_status, _, ticket_body) = auth_request(
        port,
        "/api/auth/websocket-ticket/rpc",
        "POST",
        &cookie_hdr,
        "",
    );
    assert_eq!(t_status, 200);
    let ticket = ticket_body["ticket"].as_str().unwrap();

    let (mut ws, _) = connect(format!(
        "ws://127.0.0.1:{port}/ws?orchestrationProtocol=2&wsTicket={ticket}"
    ))
    .unwrap();

    // 1. server.getTraceDiagnostics
    let traces = rpc_call(&mut ws, "req-1", "server.getTraceDiagnostics", json!({}));
    assert_eq!(traces["recordCount"], 2);
    assert_eq!(traces["failureCount"], 1);
    assert_eq!(traces["slowSpanCount"], 1);
    assert_eq!(traces["error"]["_tag"], "None");
    assert_eq!(traces["commonFailures"][0]["cause"], "boom");
    assert_eq!(traces["latestWarningAndErrorLogs"][0]["level"], "Warning");

    // 2. server.getProcessDiagnostics
    let procs = rpc_call(&mut ws, "req-2", "server.getProcessDiagnostics", json!({}));
    let server_pid = procs["serverPid"].as_u64().unwrap();
    assert!(server_pid > 0);
    assert_eq!(procs["error"]["_tag"], "None");

    // 3. server.signalProcess refuses to signal the server itself
    let sig = rpc_call(
        &mut ws,
        "req-3",
        "server.signalProcess",
        json!({ "pid": server_pid, "startTimeMs": 0, "signal": "SIGINT" }),
    );
    assert_eq!(sig["signaled"], false);
    assert_eq!(sig["message"]["_tag"], "Some");

    // 4. server.getHostResources
    let host = rpc_call(&mut ws, "req-4", "server.getHostResources", json!({}));
    assert!(host["cpuCount"].as_u64().unwrap() >= 1);
    assert!(host["totalMemoryBytes"].as_u64().unwrap() > 0);

    // 5. server.getProcessResourceHistory
    let proc_hist = rpc_call(
        &mut ws,
        "req-5",
        "server.getProcessResourceHistory",
        json!({ "windowMs": 60_000, "bucketMs": 15_000 }),
    );
    assert!(proc_hist["retainedSampleCount"].as_u64().unwrap() >= 1);
    assert!(!proc_hist["buckets"].as_array().unwrap().is_empty());

    // 6. server.getResourceTelemetryHistory
    let tel_hist = rpc_call(
        &mut ws,
        "req-6",
        "server.getResourceTelemetryHistory",
        json!({ "windowMs": 60_000, "bucketMs": 15_000 }),
    );
    assert!(tel_hist["retainedSampleCount"].as_u64().unwrap() >= 1);
    assert!(!tel_hist["topProcesses"].as_array().unwrap().is_empty());

    // 7. server.retryResourceTelemetry
    let retry = rpc_call(&mut ws, "req-7", "server.retryResourceTelemetry", json!({}));
    assert_eq!(retry["accepted"], true);
    assert_eq!(retry["snapshot"]["health"]["native"]["status"], "healthy");

    // 8. subscribeResourceTelemetry stream
    let sub = json!({
        "_tag": "Request",
        "id": "sub-1",
        "tag": "subscribeResourceTelemetry",
        "payload": {},
        "traceId": "00000000000000000000000000000000",
        "spanId": "0000000000000000",
        "sampled": false,
        "headers": [],
    });
    ws.send(Message::Text(sub.to_string().into())).unwrap();
    let snap = loop {
        let Message::Text(text) = ws.read().unwrap() else {
            continue;
        };
        let frame: Value = serde_json::from_str(&text).unwrap();
        if frame["requestId"] == "sub-1" && frame["_tag"] == "Chunk" {
            break frame["values"][0].clone();
        }
    };
    assert_eq!(snap["health"]["native"]["status"], "healthy");
    assert!(!snap["processes"].as_array().unwrap().is_empty());
    ws.send(Message::Text(
        json!({ "_tag": "Interrupt", "requestId": "sub-1" })
            .to_string()
            .into(),
    ))
    .unwrap();
}
