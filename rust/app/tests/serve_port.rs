use std::process::Command;

#[test]
fn automatic_selection_excludes_the_windows_snapshot() {
    use std::io::Write;
    use std::process::Stdio;
    let probe = |windows: &str| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_appz-code"))
            .args(["__serve-port", "", "", "", "web", "3773", "127.0.0.1"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(windows.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    };
    let other: u16 = probe("3773").parse().unwrap();
    assert!(other > 0 && other != 3773);
    let all = (1..=u16::MAX)
        .map(|port| port.to_string())
        .collect::<Vec<_>>()
        .join(" ");
    assert_eq!(probe(&all), "windows-busy");
}

#[test]
fn startup_sources_and_automatic_selection() {
    use std::net::{Ipv4Addr, TcpListener};
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let occupied = listener.local_addr().unwrap().port().to_string();
    let select = |args: [&str; 6]| {
        Command::new(env!("CARGO_BIN_EXE_appz-code"))
            .arg("__serve-port")
            .args(args)
            .env("PATH", "")
            .output()
            .unwrap()
    };
    for (args, expected) in [
        (["123", "456", "789", "web", "3773", ""], "123"),
        (["", "456", "789", "desktop", "3773", ""], "456"),
        (["", "", "789", "web", "3773", ""], "789"),
        (["", "", "", "desktop", &occupied, ""], occupied.as_str()),
        (["", "", "", "web", "3773", ""], "auto"),
    ] {
        let result = select(args);
        assert!(result.status.success());
        assert_eq!(result.stdout, expected.as_bytes());
    }
    for host in ["127.0.0.1", "0.0.0.0"] {
        let automatic = select(["", "", "", "web", &occupied, host]);
        assert!(automatic.status.success());
        let port = String::from_utf8(automatic.stdout).unwrap();
        assert_ne!(port, occupied);
        assert!(port.parse::<u16>().unwrap() > 0);
    }
    for invalid in ["0", "invalid", "65536"] {
        assert!(
            !select(["123", invalid, "", "web", "3773", ""])
                .status
                .success()
        );
    }
}

#[test]
fn invalid_serve_flags_exit_before_startup_without_node() {
    let finite = "Expected a string representing a finite number";
    let range = "Expected: Schema validation failed: Expected a value between 1 and 65535";
    for (args, message) in [
        (
            vec!["--port", "invalid"],
            include_str!("../../app-cases/serve-invalid-port.stderr")
                .trim()
                .strip_prefix("ERROR\n  ")
                .unwrap()
                .to_owned(),
        ),
        (
            vec!["--port=1."],
            format!("Invalid value for flag --port: \"1.\". {finite}"),
        ),
        (
            vec!["--port", "-1"],
            format!("Invalid value for flag --port: \"-1\". {range}"),
        ),
        (
            vec!["--port=1e5"],
            format!("Invalid value for flag --port: \"100000\". {range}"),
        ),
        (
            vec!["--port=1.5"],
            "Invalid value for flag --port: \"1.5\". Expected an integer".to_owned(),
        ),
        (
            vec!["--port"],
            "Missing value for flag --port. Expected: integer".to_owned(),
        ),
        (
            vec!["--port="],
            format!("Missing value for flag --port. {finite}"),
        ),
        (
            vec!["--mode", "definitely-invalid"],
            "Invalid value for flag --mode: \"definitely-invalid\". Expected: \"web\" | \"desktop\"".to_owned(),
        ),
        (
            vec!["--mode=definitely-invalid"],
            "Invalid value for flag --mode: \"definitely-invalid\". Expected: \"web\" | \"desktop\"".to_owned(),
        ),
    ] {
        for color in [false, true] {
            let output = Command::new(env!("CARGO_BIN_EXE_appz-code"))
                .arg("serve")
                .args(&args)
                .env("PATH", "")
                .env("TERM", "xterm")
                .env("FORCE_COLOR", "1")
                .env("NO_COLOR", if color { "" } else { "1" })
                .output()
                .unwrap();
            let (help, error) = if color {
                (
                    include_bytes!("../../app-cases/serve-help.ansi").as_slice(),
                    format!("\n\x1b[1m\x1b[31mERROR\x1b[0m\n  {message}\x1b[0m\n"),
                )
            } else {
                (
                    include_bytes!("../../app-cases/serve-invalid-port.stdout").as_slice(),
                    format!("\nERROR\n  {message}\n"),
                )
            };
            assert_eq!(output.status.code(), Some(1), "{args:?}");
            assert_eq!(output.stderr, error.as_bytes(), "{args:?}");
            assert_eq!(output.stdout, help, "{args:?}");
        }
    }
}

#[test]
fn serve_accepts_node_cli_port_and_path_syntax() {
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::process::Stdio;

    let temp = tempfile::tempdir().unwrap();
    let reserved = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = reserved.local_addr().unwrap().port();
    drop(reserved);
    let mut child = Command::new(env!("CARGO_BIN_EXE_appz-code"))
        .args(["serve", "--host", "LOCALHOST.", "--port"])
        .arg(format!("{port}.0"))
        .args([
            "--base-dir",
            "  ~/isolated  ",
            "--dev-url",
            "http://127.0.0.1:1/dev?old=1#old",
            "--no-browser",
            "false",
            "--",
            "./workspace  ",
        ])
        .current_dir(temp.path())
        .env("PATH", "")
        .env("HOME", temp.path())
        .env("USERPROFILE", temp.path())
        .env("VITE_DEV_SERVER_URL", "http://127.0.0.1:2/")
        .env(
            "T3CODE_DEV_ALLOWED_ORIGINS",
            " https://configured.example, ,",
        )
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut ready)
        .unwrap();
    if ready.is_empty() {
        let output = child.wait_with_output().unwrap();
        panic!(
            "serve exited before readiness: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let origin = format!("http://127.0.0.1:{port}");
    let client = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(std::time::Duration::from_secs(4))
        .build();
    let redirect = client
        .get(&format!("{origin}/settings?tab=providers"))
        .call();
    let options = client
        .request("OPTIONS", &format!("{origin}/api/auth/session"))
        .set("Origin", "https://configured.example")
        .call();
    let excluded = client
        .get(&format!("{origin}/.well-known/unregistered"))
        .call();
    let mcp = client
        .request("OPTIONS", &format!("{origin}/mcp"))
        .set("Origin", "https://configured.example")
        .call();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(ready.contains(&origin), "{ready}");
    assert!(
        temp.path()
            .join("isolated/userdata/server-runtime.json")
            .is_file()
    );
    assert!(temp.path().join("workspace").is_dir());
    let redirect = redirect.unwrap();
    assert_eq!(redirect.status(), 302);
    assert_eq!(
        redirect.header("Location"),
        Some("http://127.0.0.1:1/settings?tab=providers")
    );
    let options = options.unwrap();
    assert_eq!(options.status(), 204);
    assert_eq!(
        options.header("Access-Control-Allow-Origin"),
        Some("https://configured.example")
    );
    assert_eq!(
        options.header("Access-Control-Allow-Credentials"),
        Some("true")
    );
    assert!(matches!(excluded, Err(ureq::Error::Status(404, _))));
    assert!(matches!(mcp, Err(ureq::Error::Status(403, _))));
}

#[test]
fn serve_announces_ipv6_loopback_for_an_ipv6_wildcard() {
    use std::{
        io::{BufRead, BufReader},
        net::{Ipv6Addr, TcpListener},
        process::Stdio,
    };

    let Ok(reserved) = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)) else {
        return;
    };
    let port = reserved.local_addr().unwrap().port();
    drop(reserved);
    let temp = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_appz-code"))
        .args([
            "serve",
            "--no-browser",
            "--port",
            &port.to_string(),
            "--base-dir",
        ])
        .arg(temp.path())
        .env("T3CODE_HOST", "[::]")
        .env_remove("VITE_DEV_SERVER_URL")
        .env("PATH", "")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut ready = String::new();
    let read = BufReader::new(child.stdout.take().unwrap()).read_line(&mut ready);
    let runtime = std::fs::read(temp.path().join("userdata/server-runtime.json"));
    let origin = format!("http://[::1]:{port}");
    let reachable = ureq::AgentBuilder::new()
        .try_proxy_from_env(false)
        .timeout(std::time::Duration::from_secs(4))
        .build()
        .get(&format!("{origin}/.well-known/t3/environment"))
        .call();
    let _ = child.kill();
    child.wait().unwrap();
    assert!(read.unwrap() > 0);
    assert!(ready.contains(&origin), "{ready}");
    let runtime: serde_json::Value = serde_json::from_slice(&runtime.unwrap()).unwrap();
    assert_eq!(runtime["origin"], origin);
    assert!(reachable.is_ok(), "{reachable:?}");
}
