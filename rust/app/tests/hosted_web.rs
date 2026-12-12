//! A web app served from another origin (a hosted build) calling a loopback server.

use serde_json::{Value, json};
use std::{
    io::Read,
    net::TcpListener,
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use tempfile::{TempDir, tempdir};
use tungstenite::{Message, client::IntoClientRequest};

const HOSTED: &str = "https://app.example.test";

struct Server {
    child: Child,
    home: TempDir,
    origin: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn command(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_appz-code"));
    command
        .env("PATH", "")
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("T3CODE_HOME", home)
        .env_remove("VITE_DEV_SERVER_URL");
    command
}

fn free_port() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port().to_string()
}

fn serve() -> Server {
    let home = tempdir().unwrap();
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let child = command(home.path())
        .args(["serve", "--host", "127.0.0.1", "--port", &port.to_string()])
        .args(["--no-browser", "--base-dir"])
        .arg(home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let mut server = Server {
        child,
        home,
        origin: format!("http://127.0.0.1:{port}"),
    };
    let runtime = server.home.path().join("userdata/server-runtime.json");
    let end = Instant::now() + Duration::from_secs(20);
    while !runtime.is_file() {
        assert!(Instant::now() < end && server.child.try_wait().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(30));
    }
    server
}

fn json(response: ureq::Response) -> Value {
    let mut raw = String::new();
    response.into_reader().read_to_string(&mut raw).unwrap();
    serde_json::from_str(&raw).unwrap()
}

fn allow_origin(response: &ureq::Response) -> Option<&str> {
    response.header("Access-Control-Allow-Origin")
}

#[test]
fn answers_any_origin_without_a_dev_url() {
    let server = serve();
    let url = |path: &str| format!("{}{path}", server.origin);

    let preflight = ureq::request("OPTIONS", &url("/oauth/token"))
        .set("Origin", HOSTED)
        .set("Access-Control-Request-Method", "POST")
        .call()
        .unwrap();
    assert_eq!(preflight.status(), 204);
    assert_eq!(allow_origin(&preflight), Some("*"));
    assert_eq!(
        preflight.header("Access-Control-Allow-Methods"),
        Some("GET, POST, OPTIONS")
    );
    assert_eq!(
        preflight.header("Access-Control-Allow-Headers"),
        Some("authorization,b3,traceparent,content-type,dpop,x-t3-orchestration-protocol")
    );
    assert_eq!(preflight.header("Access-Control-Max-Age"), Some("600"));
    assert_eq!(preflight.header("Access-Control-Allow-Credentials"), None);

    let descriptor = ureq::get(&url("/.well-known/t3/environment"))
        .set("Origin", HOSTED)
        .call()
        .unwrap();
    assert_eq!(allow_origin(&descriptor), Some("*"));
    assert_eq!(descriptor.header("Access-Control-Allow-Credentials"), None);

    // The page must be able to read a refusal too.
    let refused = ureq::post(&url("/oauth/token"))
        .set("Origin", HOSTED)
        .send_form(&[("grant_type", "none")]);
    let Err(ureq::Error::Status(_, refused)) = refused else {
        panic!("an unusable exchange must be refused");
    };
    assert_eq!(allow_origin(&refused), Some("*"));

    // MCP refuses browser origins, so the browser policy stays off its path.
    let mcp = ureq::request("OPTIONS", &url("/mcp"))
        .set("Origin", HOSTED)
        .call();
    let mcp = match mcp {
        Ok(response) | Err(ureq::Error::Status(_, response)) => response,
        Err(error) => panic!("{error}"),
    };
    assert_eq!(allow_origin(&mcp), None);
}

#[test]
fn a_hosted_web_app_pairs_and_opens_the_socket() {
    let server = serve();
    let url = |path: &str| format!("{}{path}", server.origin);
    let created = command(server.home.path())
        .args(["auth", "pairing", "create", "--json"])
        .output()
        .unwrap();
    assert!(created.status.success());
    let pairing: Value = serde_json::from_slice(&created.stdout).unwrap();
    let code = pairing["credential"].as_str().unwrap();
    let exchange = |scope: Option<&str>| {
        let mut form = vec![
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:token-exchange",
            ),
            ("subject_token", code),
            (
                "subject_token_type",
                "urn:t3:params:oauth:token-type:environment-bootstrap",
            ),
            (
                "requested_token_type",
                "urn:ietf:params:oauth:token-type:access_token",
            ),
        ];
        form.extend(scope.map(|scope| ("scope", scope)));
        ureq::post(&url("/oauth/token"))
            .set("Origin", HOSTED)
            .send_form(&form)
    };

    // A scope the link does not grant is refused without spending the code.
    let refused = exchange(Some("nothing:granted"));
    assert!(matches!(refused, Err(ureq::Error::Status(400, _))));
    let token = json(exchange(None).unwrap());
    assert_eq!(token["token_type"], "Bearer");
    assert!(matches!(exchange(None), Err(ureq::Error::Status(401, _))));
    let access = token["access_token"].as_str().unwrap();
    let bearer = format!("Bearer {access}");

    let session = ureq::get(&url("/api/auth/session"))
        .set("Origin", HOSTED)
        .set("Authorization", &bearer)
        .call()
        .unwrap();
    assert_eq!(allow_origin(&session), Some("*"));
    assert_eq!(json(session)["authenticated"], true);

    // A cookie is sent without the page asking, so it still counts only from this origin.
    let anonymous = json(ureq::get(&url("/api/auth/session")).call().unwrap());
    let cookie_name = anonymous["auth"]["sessionCookieName"].as_str().unwrap();
    let by_cookie = ureq::get(&url("/api/auth/session"))
        .set("Origin", HOSTED)
        .set("Cookie", &format!("{cookie_name}={access}"))
        .call()
        .unwrap();
    assert_eq!(json(by_cookie)["authenticated"], false);

    let ticket = ureq::post(&url("/api/auth/websocket-ticket"))
        .set("Origin", HOSTED)
        .set("Authorization", &bearer)
        .call()
        .unwrap();
    assert_eq!(allow_origin(&ticket), Some("*"));
    let ticket = json(ticket);

    let mut socket = format!(
        "{}/ws?orchestrationProtocol=2&wsTicket={}",
        server.origin.replacen("http", "ws", 1),
        ticket["ticket"].as_str().unwrap()
    )
    .into_client_request()
    .unwrap();
    socket
        .headers_mut()
        .insert("Origin", HOSTED.parse().unwrap());
    let (mut socket, _) = tungstenite::connect(socket).unwrap();
    let mut rpc = |tag: &str, payload: Value| {
        let request = json!({"_tag":"Request","id":tag,"tag":tag,"payload":payload,"headers":[]});
        socket
            .send(Message::Text(request.to_string().into()))
            .unwrap();
        loop {
            let Message::Text(text) = socket.read().unwrap() else {
                continue;
            };
            let frame: Value = serde_json::from_str(&text).unwrap();
            if frame["_tag"] == "Exit" && frame["requestId"] == tag {
                break frame["exit"]["value"].clone();
            }
        }
    };

    // Signed links carry their own credential.
    let upload = rpc(
        "attachments.createUploadUrl",
        json!({"type":"file","name":"note.txt","mimeType":"text/plain","sizeBytes":5}),
    );
    let uploaded = ureq::post(&url(upload["relativeUrl"].as_str().unwrap()))
        .set("Origin", HOSTED)
        .set("Content-Type", "text/plain")
        .send_string("hello")
        .unwrap();
    assert_eq!(uploaded.status(), 204);
    assert_eq!(allow_origin(&uploaded), Some("*"));
    let view = rpc(
        "assets.createUrl",
        json!({"resource":{"_tag":"attachment","attachmentId":upload["attachmentId"]}}),
    );
    let viewed = ureq::get(&url(view["relativeUrl"].as_str().unwrap()))
        .set("Origin", HOSTED)
        .call()
        .unwrap();
    assert_eq!(viewed.into_string().unwrap(), "hello");

    // The JSON routes take a bearer token only. An empty change is read and refused.
    let change = ureq::post(&url("/api/projects/mutate"))
        .set("Origin", HOSTED)
        .set("Authorization", &bearer)
        .set("Content-Type", "application/json")
        .send_string("{}");
    assert!(
        matches!(change, Err(ureq::Error::Status(400, _))),
        "{change:?}"
    );
}

/// Stands in for cloudflared: reports a version, records its arguments and announces a tunnel.
fn fake_cloudflared(dir: &Path) -> std::path::PathBuf {
    let (name, script) = if cfg!(windows) {
        (
            "cloudflared.cmd",
            "@echo off\r\n\
             if \"%1\"==\"version\" (echo cloudflared version 2026.10.4& exit /b 0)\r\n\
             echo %* > \"%~dp0args.txt\"\r\n\
             echo INF https://api.trycloudflare.com/tunnel 1>&2\r\n\
             echo INF https://fake-share-test.trycloudflare.com 1>&2\r\n\
             echo INF Registered tunnel connection 1>&2\r\n\
             %SystemRoot%\\System32\\ping.exe -n 20 127.0.0.1 >nul\r\n",
        )
    } else {
        (
            "cloudflared",
            "#!/bin/sh\n\
             [ \"$1\" = version ] && { echo cloudflared version 2026.10.4; exit 0; }\n\
             echo \"$@\" > \"$(/usr/bin/dirname \"$0\")/args.txt\"\n\
             echo INF https://api.trycloudflare.com/tunnel >&2\n\
             echo INF https://fake-share-test.trycloudflare.com >&2\n\
             echo INF Registered tunnel connection >&2\n\
             exec /bin/sleep 20\n",
        )
    };
    let path = dir.join(name);
    std::fs::write(&path, script).unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    path
}

/// The host and pairing code of a hosted pairing link.
fn shared_link(link: &str) -> (String, String) {
    let link = url::Url::parse(link).unwrap();
    assert!(
        link.as_str().starts_with(&format!("{HOSTED}/pair?")),
        "{link}"
    );
    let host = link
        .query_pairs()
        .find(|(name, _)| name == "host")
        .unwrap()
        .1;
    let code = link.fragment().unwrap().strip_prefix("token=").unwrap();
    (host.into_owned(), code.to_owned())
}

#[test]
fn share_opens_a_tunnel_and_prints_a_hosted_pairing_link() {
    use std::io::{BufRead, BufReader};
    let bin = tempdir().unwrap();
    let home = tempdir().unwrap();
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut child = command(home.path())
        .env("T3CODE_CLOUDFLARED_PATH", fake_cloudflared(bin.path()))
        .env("T3CODE_HOSTED_APP_URL", HOSTED)
        .args(["serve", "--share", "--port", &port.to_string()])
        .args(["--no-browser", "--base-dir"])
        .arg(home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let server = Server {
        child,
        home,
        origin: format!("http://127.0.0.1:{port}"),
    };
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let _ = send.send(line);
        }
    });
    let link = loop {
        let line = receive
            .recv_timeout(Duration::from_secs(30))
            .expect("no pairing link printed");
        if let Some(link) = line.strip_prefix("Pairing link: ") {
            break link.to_owned();
        }
    };
    let (host, code) = shared_link(&link);
    assert_eq!(host, "https://fake-share-test.trycloudflare.com");
    let args = std::fs::read_to_string(bin.path().join("args.txt")).unwrap();
    assert!(
        args.contains(&format!("--url http://127.0.0.1:{port}")),
        "{args}"
    );
    let token = ureq::post(&format!("{}/oauth/token", server.origin))
        .send_form(&[
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:token-exchange",
            ),
            ("subject_token", &code),
            (
                "subject_token_type",
                "urn:t3:params:oauth:token-type:environment-bootstrap",
            ),
            (
                "requested_token_type",
                "urn:ietf:params:oauth:token-type:access_token",
            ),
        ])
        .unwrap();
    assert_eq!(json(token)["token_type"], "Bearer");

    // A second device gets its own link through the tunnel, not through this computer.
    let paired = command(server.home.path())
        .env("T3CODE_HOSTED_APP_URL", HOSTED)
        .args(["pair", "--base-dir"])
        .arg(server.home.path())
        .output()
        .unwrap();
    let paired = String::from_utf8(paired.stdout).unwrap();
    let again = paired
        .lines()
        .find_map(|line| line.strip_prefix("Pairing URL: "))
        .expect(&paired);
    assert_eq!(shared_link(again).0, host);
}

#[test]
fn share_refuses_a_server_that_cannot_pair() {
    let home = tempdir().unwrap();
    let mut server = command(home.path())
        .args([
            "serve",
            "--share",
            "--host",
            "0.0.0.0",
            "--port",
            &free_port(),
        ])
        .args(["--no-browser", "--base-dir"])
        .arg(home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let end = Instant::now() + Duration::from_secs(20);
    while server.try_wait().unwrap().is_none() {
        if Instant::now() >= end {
            let _ = server.kill();
            panic!("the server started although it cannot be shared safely");
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    let mut error = String::new();
    server
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut error)
        .unwrap();
    assert!(error.contains("loopback"), "{error}");
}

/// A second `serve --share` on the same home, with its printed lines.
fn share_again(home: &Path, cloudflared: &Path) -> (Child, std::sync::mpsc::Receiver<String>) {
    use std::io::{BufRead, BufReader};
    let mut child = command(home)
        .env("T3CODE_CLOUDFLARED_PATH", cloudflared)
        .env("T3CODE_HOSTED_APP_URL", HOSTED)
        .args(["serve", "--share", "--base-dir"])
        .arg(home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let _ = send.send(line);
        }
    });
    (child, receive)
}

fn printed_link(lines: &std::sync::mpsc::Receiver<String>) -> (String, String) {
    loop {
        let line = lines
            .recv_timeout(Duration::from_secs(30))
            .expect("no pairing link printed");
        if let Some(link) = line.strip_prefix("Pairing link: ") {
            return shared_link(link);
        }
    }
}

fn exits(child: &mut Child) -> bool {
    let end = Instant::now() + Duration::from_secs(30);
    while Instant::now() < end {
        if child.try_wait().unwrap().is_some() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    false
}

#[test]
fn share_uses_a_server_that_is_already_running() {
    let bin = tempdir().unwrap();
    let cloudflared = fake_cloudflared(bin.path());
    let mut server = serve();

    let (mut sharing, lines) = share_again(server.home.path(), &cloudflared);
    let (host, _) = printed_link(&lines);
    let args = std::fs::read_to_string(bin.path().join("args.txt")).unwrap();
    assert!(args.contains(&format!("--url {}", server.origin)), "{args}");

    // Asking again opens no second tunnel, only another link to this one.
    std::fs::remove_file(bin.path().join("args.txt")).unwrap();
    let (mut repeated, lines) = share_again(server.home.path(), &cloudflared);
    assert_eq!(printed_link(&lines).0, host);
    assert!(exits(&mut repeated));
    assert!(!bin.path().join("args.txt").exists());

    // The tunnel closes with the server it leads to.
    server.child.kill().unwrap();
    server.child.wait().unwrap();
    assert!(exits(&mut sharing), "the tunnel outlived its server");
}
