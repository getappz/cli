use std::net::{Ipv4Addr, TcpListener};
use std::process::Command;

fn helper(action: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_appz-code"));
    command.args(["__ssh-helper", action]).env("PATH", "");
    command
}

#[test]
fn home_owned_checks_serving_and_server_locks_without_fallback() {
    let home = tempfile::tempdir().unwrap();
    let runtime = home.path().join("runtime");
    let userdata = home.path().join("userdata");
    std::fs::create_dir(&runtime).unwrap();
    let fallback = home.path().join("fallback");
    let check = |expected| {
        let result = helper("home-owned")
            .arg(home.path())
            .env("RUST_ANYTHING_FALLBACK_LOG", &fallback)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(expected), "{result:?}");
        assert!(
            result.stdout.is_empty() && result.stderr.is_empty(),
            "{result:?}"
        );
        assert!(std::fs::read(&fallback).unwrap().is_empty());
    };
    std::fs::write(&fallback, "").unwrap();
    check(1);
    let serving_path = runtime.join("service-serving.lock");
    assert!(!serving_path.exists());

    let idle = rusqlite::Connection::open(runtime.join("service-launcher.lock")).unwrap();
    idle.execute_batch("BEGIN EXCLUSIVE").unwrap();
    check(1);
    let serving = rusqlite::Connection::open(&serving_path).unwrap();
    serving.execute_batch("BEGIN EXCLUSIVE").unwrap();
    check(0);
    drop(serving);

    std::fs::create_dir(&userdata).unwrap();
    let server_path = userdata.join("server-owner.sqlite");
    check(1);
    assert!(server_path.is_file());
    let server = rusqlite::Connection::open(server_path).unwrap();
    server.execute_batch("BEGIN EXCLUSIVE").unwrap();
    check(0);
    drop(server);
    check(1);
}

#[test]
fn home_owned_checks_legacy_pid_identity() {
    let home = tempfile::tempdir().unwrap();
    let userdata = home.path().join("userdata");
    std::fs::create_dir(&userdata).unwrap();
    let runtime = userdata.join("server-runtime.json");
    let pid = std::process::id();
    for (record, expected) in [
        (serde_json::json!({"pid": pid}), 0),
        (
            serde_json::json!({"pid": pid, "startedAt": "2099-01-01T00:00:00Z"}),
            0,
        ),
        (
            serde_json::json!({"pid": pid, "startedAt": "2000-01-01T00:00:00Z"}),
            1,
        ),
        (serde_json::json!({"pid": pid, "ownerId": null}), 1),
        (serde_json::json!({"pid": pid.to_string()}), 1),
        (serde_json::json!({"pid": 2147483647}), 1),
    ] {
        std::fs::write(&runtime, record.to_string()).unwrap();
        let result = Command::new(env!("CARGO_BIN_EXE_appz-code"))
            .args(["__ssh-helper", "home-owned"])
            .arg(home.path())
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(expected), "{record}: {result:?}");
        assert!(
            result.stdout.is_empty() && result.stderr.is_empty(),
            "{result:?}"
        );
    }
}

#[test]
fn port_selection_runs_inside_t3_without_node() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    let state = std::env::temp_dir().join(format!("t3-port-{}-{port}", std::process::id()));
    std::fs::create_dir(&state).unwrap();
    let file = state.join("port");
    std::fs::write(&file, format!("{port}\n")).unwrap();
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_appz-code"))
            .args(["__ssh-helper", "pick-port"])
            .arg(&file)
            .args(["3773", "1"])
            .env("PATH", "")
            .env("RUST_ANYTHING_FALLBACK_LOG", state.join("fallback"))
            .output()
            .unwrap()
    };
    let busy = run();
    drop(listener);
    let free = run();
    let fallbacks = std::fs::read(state.join("fallback")).unwrap();
    std::fs::remove_dir_all(state).unwrap();
    assert_eq!(busy.status.code(), Some(1));
    assert!(busy.stdout.is_empty());
    assert!(free.status.success());
    assert_eq!(free.stdout, port.as_bytes());
    assert!(fallbacks.is_empty());
}

#[test]
fn reads_live_loopback_runtime_and_keeps_current_or_newer_server() {
    let state = tempfile::tempdir().unwrap();
    let runtime = state.path().join("server-runtime.json");
    let pid = std::process::id();
    let write = |origin: &str, version: &str| {
        std::fs::write(
            &runtime,
            serde_json::json!({
                "origin": origin, "serverVersion": version, "pid": pid, "port": 3773,
            })
            .to_string(),
        )
        .unwrap();
    };
    write("http://localhost:3773", env!("CARGO_PKG_VERSION"));
    let found = helper("runtime-port").arg(&runtime).output().unwrap();
    assert!(found.status.success(), "{:?}", found);
    assert_eq!(found.stdout, format!("{pid} 3773").as_bytes());
    let keep = |pid: u32| {
        helper("keep-server")
            .arg(&runtime)
            .arg(pid.to_string())
            .output()
            .unwrap()
    };
    assert!(keep(pid).status.success());
    assert_eq!(keep(pid + 1).status.code(), Some(1));
    write("https://localhost:3773", "999.0.0-rc.1");
    assert!(keep(pid).status.success());
    assert_eq!(
        helper("runtime-port")
            .arg(&runtime)
            .output()
            .unwrap()
            .status
            .code(),
        Some(1)
    );
    write(
        "http://localhost:3773",
        &format!("{}-beta.1", env!("CARGO_PKG_VERSION")),
    );
    assert_eq!(keep(pid).status.code(), Some(1));
    write("http://localhost:3773", "999.0.0+build.42");
    assert!(keep(pid).status.success());
    write("http://localhost:3773", "999.0.0-01");
    assert_eq!(keep(pid).status.code(), Some(1));
}

#[test]
fn wait_ready_distinguishes_readiness_from_refusal() {
    use std::io::{BufRead, BufReader, Write};

    let run = |port: u16| {
        helper("wait-ready")
            .args([&port.to_string(), "500", "250"])
            .output()
            .unwrap()
    };
    for (status, expected) in [(200, 0), (503, 1)] {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let reply = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = BufReader::new(&stream);
            loop {
                let mut line = String::new();
                if request.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
            }
            write!(
                stream,
                "HTTP/1.1 {status} test\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
        });
        let result = run(port);
        assert_eq!(result.status.code(), Some(expected), "{result:?}");
        assert!(result.stderr.is_empty());
        reply.join().unwrap();
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    assert_eq!(run(port).status.code(), Some(2));
}

#[test]
fn wait_ready_retries_a_success_response_with_an_interrupted_body() {
    use std::io::{BufRead, BufReader, Write};
    use std::time::{Duration, Instant};

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let responder = std::thread::spawn(move || {
        for body in ["7\r\npartial\r\n", "0\r\n\r\n"] {
            let deadline = Instant::now() + Duration::from_secs(4);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline, "readiness probe did not connect");
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("{error}"),
                }
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            for line in BufReader::new(&stream).lines() {
                if line.unwrap().is_empty() {
                    break;
                }
            }
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{body}"
            )
            .unwrap();
        }
    });
    let result = helper("wait-ready")
        .args([&port.to_string(), "2000", "500"])
        .output()
        .unwrap();
    responder.join().unwrap();
    assert!(result.status.success(), "{result:?}");
}

#[test]
fn caps_update_wait_and_ignores_invalid_markers() {
    use std::time::{SystemTime, UNIX_EPOCH};

    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("update-marker");
    let run = || helper("update-remaining").arg(&marker).output().unwrap();
    let missing = run();
    assert!(missing.status.success(), "{missing:?}");
    assert!(missing.stdout.is_empty());
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis();
    for (start, end, expected) in [
        (now - 1000, now + 120000, "60000"),
        (now + 120000, now + 130000, ""),
        (now - 1000, now - 500, ""),
    ] {
        let contents = serde_json::json!({"startedAt":start,"expiresAt":end}).to_string();
        std::fs::write(&marker, &contents).unwrap();
        let result = run();
        assert!(result.status.success());
        assert_eq!(result.stdout, expected.as_bytes());
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), contents);
    }
}
