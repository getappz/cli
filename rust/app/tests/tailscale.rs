//! Behaviour that runs `tailscale`. Every command here sees a `PATH` holding only the stand-in from
//! `fixtures/tailscale.rs`, so no test can reach a real tailnet.
#[path = "fixtures/compiler.rs"]
mod compiler;

use serde_json::{Value, json};
use std::{
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};
use tempfile::TempDir;

const WAIT: Duration = Duration::from_secs(60);

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct Machine {
    root: TempDir,
}

impl Machine {
    /// A machine called `name` on a running tailnet with HTTPS enabled.
    fn new(name: &str) -> Self {
        let machine = Self {
            root: tempfile::tempdir().unwrap(),
        };
        fs::create_dir_all(machine.bin()).unwrap();
        fs::create_dir_all(machine.home()).unwrap();
        compiler::copy_fixture(
            "tailscale",
            &machine
                .bin()
                .join(format!("tailscale{}", std::env::consts::EXE_SUFFIX)),
        );
        machine.status(name, json!({"https": null}));
        machine
    }
    fn bin(&self) -> PathBuf {
        self.root.path().join("bin")
    }
    fn home(&self) -> PathBuf {
        self.root.path().join("home")
    }
    fn write(&self, file: &str, text: &str) {
        fs::write(self.bin().join(file), text).unwrap();
    }
    fn status(&self, name: &str, capabilities: Value) {
        let status = json!({"BackendState": "Running", "Self": {
            "DNSName": if name.is_empty() { String::new() } else { format!("{name}.") },
            "TailscaleIPs": ["100.64.0.7"], "CapMap": capabilities}});
        self.write("status.json", &status.to_string());
    }
    fn calls(&self) -> Vec<String> {
        fs::read_to_string(self.bin().join("calls.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }
    /// The commands that would change the Serve config.
    fn changes(&self) -> Vec<String> {
        self.calls()
            .into_iter()
            .filter(|call| call.starts_with("serve ") && !call.starts_with("serve status"))
            .collect()
    }
    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_appz-code"));
        command
            .env("PATH", self.bin())
            // Where a login shell could add the real CLI's folder to PATH, there is none to run.
            .env("SHELL", self.root.path().join("no-shell"))
            .env("HOME", self.home())
            .env("USERPROFILE", self.home())
            .env_remove("T3CODE_HOME")
            .env_remove("T3CODE_TAILSCALE_SERVE")
            .env_remove("T3CODE_TAILSCALE_SERVE_PORT")
            .env_remove("T3CODE_DEV_MANAGED_POLICY_PATH")
            .env_remove("VITE_DEV_SERVER_URL")
            .env_remove("T3CODE_PORT")
            .env_remove("T3CODE_HOST");
        command
    }
    fn run(&self, command: &mut Command, args: &[&str]) -> Output {
        command
            .args(args)
            .arg("--base-dir")
            .arg(self.home())
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }
    fn pair(&self, args: &[&str]) -> Output {
        self.run(&mut self.command(), &[&["pair"], args].concat())
    }
    /// Forbids remote clients on this machine, returning the variable that says so.
    fn forbid_remote(&self) -> PathBuf {
        let policy = self.root.path().join("policy.json");
        fs::write(
            &policy,
            r#"{"schemaVersion":1,"organization":"Acme","limits":{"clients":["desktop"]}}"#,
        )
        .unwrap();
        policy
    }
    fn server(&self, port: u16, configure: impl FnOnce(&mut Command)) -> Server<'_> {
        let log = |name: &str| fs::File::create(self.root.path().join(name)).unwrap();
        let mut command = self.command();
        command
            .args(["serve", "--host", "127.0.0.1", "--no-browser", "--port"])
            .arg(port.to_string())
            .arg("--base-dir")
            .arg(self.home())
            // Closing stdin then stops the server as the desktop app does, on every platform.
            .env("T3CODE_TAURI_OWNER_PIPE", "1")
            .stdin(Stdio::piped())
            .stdout(log("out.log"))
            .stderr(log("err.log"));
        configure(&mut command);
        Server {
            machine: self,
            child: command.spawn().unwrap(),
            port,
        }
    }
    fn output(&self) -> String {
        ["out.log", "err.log"]
            .map(|name| fs::read_to_string(self.root.path().join(name)).unwrap_or_default())
            .concat()
    }
    fn wait_for(&self, what: &str, done: impl Fn() -> bool) {
        let end = Instant::now() + WAIT;
        while !done() {
            assert!(
                Instant::now() < end,
                "no {what}; tailscale ran {:?}; server said:\n{}",
                self.calls(),
                self.output()
            );
            thread::sleep(Duration::from_millis(30));
        }
    }
}

struct Server<'a> {
    machine: &'a Machine,
    child: Child,
    port: u16,
}

impl Server<'_> {
    fn ready(mut self) -> Self {
        let end = Instant::now() + WAIT;
        while TcpStream::connect(("127.0.0.1", self.port)).is_err()
            || !self.machine.output().contains("listening at")
        {
            assert!(
                self.child.try_wait().unwrap().is_none() && Instant::now() < end,
                "server did not start:\n{}",
                self.machine.output()
            );
            thread::sleep(Duration::from_millis(30));
        }
        self
    }
    /// Stops the server gracefully and returns how it exited.
    fn stop(mut self) -> std::process::ExitStatus {
        drop(self.child.stdin.take());
        self.exit()
    }
    fn exit(&mut self) -> std::process::ExitStatus {
        let end = Instant::now() + WAIT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(
                Instant::now() < end,
                "server did not exit:\n{}",
                self.machine.output()
            );
            thread::sleep(Duration::from_millis(30));
        }
    }
}

impl Drop for Server<'_> {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn request(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> (u16, String, Value) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    let host = format!("127.0.0.1:{port}");
    let mut head = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n");
    if !headers.iter().any(|(name, _)| *name == "Host") {
        head += &format!("Host: {host}\r\n");
    }
    for (name, value) in headers {
        head += &format!("{name}: {value}\r\n");
    }
    write!(stream, "{head}Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap();
    (
        head.split_ascii_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap(),
        head.to_owned(),
        serde_json::from_str(body).unwrap_or(Value::Null),
    )
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn line(output: &Output, prefix: &str) -> String {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.strip_prefix(prefix))
        .unwrap_or_else(|| panic!("no {prefix:?} in {output:?}"))
        .to_owned()
}

fn root_route(host: &str, proxy: &str) -> String {
    json!({"Web": {host: {"Handlers": {"/": {"Proxy": proxy}}}}}).to_string()
}

#[test]
fn serve_publishes_the_route_and_withdraws_it_on_stop() {
    let machine = Machine::new("box.tail.invalid");
    let port = free_port();
    let server = machine
        .server(port, |command| {
            // The flag wins over the environment, which turns it on.
            command
                .args(["--tailscale-serve-port", "8443"])
                .env("T3CODE_TAILSCALE_SERVE", "true")
                .env("T3CODE_TAILSCALE_SERVE_PORT", "9443");
        })
        .ready();
    let on = format!("serve --bg --https=8443 http://127.0.0.1:{port}");
    machine.wait_for("serve", || machine.changes() == [on.clone()]);
    machine.wait_for("log", || {
        machine.output().contains("Tailscale Serve configured")
    });
    assert!(server.stop().success(), "{}", machine.output());
    assert_eq!(
        machine.changes(),
        [on, "serve --https=8443 --set-path=/ off".into()]
    );
    assert!(machine.output().contains("Tailscale Serve disabled"));
}

#[test]
fn serve_stays_off_when_the_flag_says_so() {
    let machine = Machine::new("box.tail.invalid");
    let server = machine
        .server(free_port(), |command| {
            command
                .arg("--tailscale-serve=false")
                .env("T3CODE_TAILSCALE_SERVE", "true");
        })
        .ready();
    assert!(server.stop().success());
    assert_eq!(machine.changes(), [""; 0]);
}

#[test]
fn serve_leaves_a_port_another_app_holds_and_replaces_a_dead_one() {
    let machine = Machine::new("box.tail.invalid");
    let other = TcpListener::bind("127.0.0.1:0").unwrap();
    let held = root_route(
        "box.tail.invalid:443",
        &format!("http://127.0.0.1:{}", other.local_addr().unwrap().port()),
    );
    machine.write("serve.json", &held);
    let server = machine
        .server(free_port(), |command| {
            command.arg("--tailscale-serve");
        })
        .ready();
    machine.wait_for("warning", || {
        machine
            .output()
            .contains("Tailscale Serve left off; its port already serves another server or app")
    });
    assert!(server.stop().success());
    assert_eq!(machine.changes(), [""; 0], "{}", machine.output());
    assert_eq!(
        fs::read_to_string(machine.bin().join("serve.json")).unwrap(),
        held
    );
    // The same route once its app is gone, as after an unclean exit.
    drop(other);
    let port = free_port();
    let server = machine
        .server(port, |command| {
            command.arg("--tailscale-serve");
        })
        .ready();
    machine.wait_for("serve", || !machine.changes().is_empty());
    machine.wait_for("log", || {
        machine.output().contains("Tailscale Serve configured")
    });
    assert_eq!(
        machine.changes(),
        [format!("serve --bg --https=443 http://127.0.0.1:{port}")]
    );
    // Someone else takes the root while the server runs.
    machine.write(
        "serve.json",
        &root_route("box.tail.invalid:443", "http://10.0.0.9:80"),
    );
    assert!(server.stop().success());
    assert_eq!(machine.changes().len(), 1, "{:?}", machine.changes());
    assert!(
        machine
            .output()
            .contains("Tailscale Serve left on; its root route is not known to be ours")
    );
}

#[test]
fn pair_publishes_a_running_server_over_tailscale() {
    let machine = Machine::new("box.tail.invalid");
    let port = free_port();
    let _server = machine.server(port, |_| {}).ready();
    let output = machine.pair(&["--tailscale", "--tailscale-serve-port", "8443"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        line(&output, "Pairing URL: ").starts_with("https://box.tail.invalid:8443/pair#token="),
        "{output:?}"
    );
    let said = String::from_utf8_lossy(&output.stdout);
    for note in [
        "Tailscale Serve now maps https://box.tail.invalid:8443/ to this server and persists across restarts. Remove it with `tailscale serve --https=8443 --set-path=/ off`.",
        "The HTTPS endpoint has not answered yet. First use can take a moment while Tailscale provisions certificates.",
    ] {
        assert!(said.contains(note), "{said}");
    }
    assert_eq!(
        machine.changes(),
        [format!("serve --bg --https=8443 http://127.0.0.1:{port}")]
    );
    // Without Tailscale the link stays on this machine, and says so.
    let local = machine.pair(&[]);
    assert!(line(&local, "Pairing URL: ").starts_with(&format!("http://127.0.0.1:{port}/pair#")));
    assert!(String::from_utf8_lossy(&local.stdout).contains(
        "This URL is only reachable from this machine. To reach it from your other devices, run `t3 up`, or re-run with --tailscale."
    ));
}

#[test]
fn pair_says_why_it_cannot_use_tailscale() {
    let machine = Machine::new("box.tail.invalid");
    let port = free_port();
    let _server = machine.server(port, |_| {}).ready();
    let fails = |expected: &str| {
        let output = machine.pair(&["--tailscale"]);
        assert!(!output.status.success(), "{output:?}");
        assert!(stderr(&output).contains(expected), "{}", stderr(&output));
        assert!(!String::from_utf8_lossy(&output.stdout).contains("Token: "));
    };
    fs::remove_file(machine.bin().join("status.json")).unwrap();
    fails("Could not talk to Tailscale. Is tailscaled running? Try `tailscale status`.");
    machine.status("", json!({"https": null}));
    fails("This machine has no MagicDNS name. Run `tailscale up` and enable MagicDNS.");
    machine.status("box.tail.invalid", json!({}));
    fails(
        "Tailscale Serve is not enabled on your tailnet. Enable HTTPS certificates at https://login.tailscale.com/admin/dns, then run this command again.",
    );
    machine.status("box.tail.invalid", json!({"https": null}));
    let other = TcpListener::bind("127.0.0.1:0").unwrap();
    machine.write(
        "serve.json",
        &root_route(
            "box.tail.invalid:443",
            &other.local_addr().unwrap().port().to_string(),
        ),
    );
    fails(
        "HTTPS port 443 on the tailnet already serves something that is not a T3 Code server. Pass --tailscale-serve-port to publish this one on another port.",
    );
    assert_eq!(machine.changes(), [""; 0]);
    fs::remove_file(machine.bin().join("serve.json")).unwrap();
    machine.write("fail-serve", "boom");
    fails(
        "tailscale serve failed for HTTPS port 443. Run `tailscale serve --https=443 --bg <local-url>` by hand to see why.",
    );
    machine.write(
        "fail-serve",
        "this build doesn't support connecting to remote destinations",
    );
    fails(
        "This Tailscale install can only proxy to localhost, and the server listens on 127.0.0.1.",
    );
    machine.write("fail-serve", "Access denied: serve config denied");
    fails(if cfg!(target_os = "linux") {
        "Run `sudo tailscale set --operator=$USER` once"
    } else {
        "tailscale serve failed for HTTPS port 443."
    });
}

#[test]
fn a_policy_without_remote_clients_refuses_tailscale() {
    let machine = Machine::new("box.tail.invalid");
    let policy = machine.forbid_remote();
    let refusal =
        "Acme's policy does not allow remote clients, so Tailscale Serve cannot be turned on.";
    let mut command = machine.command();
    command.env("T3CODE_DEV_MANAGED_POLICY_PATH", &policy);
    let paired = machine.run(&mut command, &["pair", "--tailscale"]);
    assert!(
        !paired.status.success() && stderr(&paired).contains(refusal),
        "{paired:?}"
    );
    let mut server = machine.server(free_port(), |command| {
        command
            .arg("--tailscale-serve")
            .env("T3CODE_DEV_MANAGED_POLICY_PATH", &policy);
    });
    assert_eq!(server.exit().code(), Some(77), "{}", machine.output());
    assert!(machine.output().contains(refusal), "{}", machine.output());
    assert_eq!(machine.calls(), [""; 0]);
}

#[test]
fn a_policy_without_remote_clients_closes_routes_to_this_server() {
    let machine = Machine::new("box.tail.invalid");
    let policy = machine.forbid_remote();
    let port = free_port();
    let local = format!("http://127.0.0.1:{port}");
    let mut routes: Value =
        serde_json::from_str(&root_route("box.tail.invalid:443", &local)).unwrap();
    routes["TCP"]["22"]["TCPForward"] = format!("127.0.0.1:{port}").into();
    machine.write("serve.json", &routes.to_string());
    let managed = |command: &mut Command| {
        command.env("T3CODE_DEV_MANAGED_POLICY_PATH", &policy);
    };
    let server = machine.server(port, managed).ready();
    assert_eq!(
        machine.changes(),
        ["serve --tcp=22 off", "serve --https=443 --set-path=/ off"]
    );
    assert!(
        machine
            .output()
            .contains("Turned off Tailscale Serve the managed policy does not allow")
    );
    assert!(server.stop().success());
    // A route that survives `off` keeps the server from starting.
    machine.write("serve.json", &root_route("box.tail.invalid:443", &local));
    machine.write("off-ignored", "");
    let mut server = machine.server(port, managed);
    assert_eq!(server.exit().code(), Some(77), "{}", machine.output());
    assert!(
        machine.output().contains(
            "Acme's policy does not allow remote clients, so the server does not start while Tailscale Serve forwards port 443 at / here; turn it off with \"tailscale serve --https=443 --set-path=/ off\"."
        ),
        "{}",
        machine.output()
    );
}

/// Replays each case the TypeScript `closeTailscaleServeTo` was recorded on: the same replies,
/// the same commands, and the same refusal or none.
#[test]
fn route_closing_matches_the_original_case_by_case() {
    let fixtures: Value =
        serde_json::from_str(include_str!("fixtures/tailscale_parity.json")).unwrap();
    for case in fixtures["close"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let machine = Machine::new("box.tail.ts.net");
        let holder = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = holder.local_addr().unwrap().port();
        let here = |text: &str| text.replace("3773", &port.to_string());
        let bound = (case["canListen"] == false).then_some(holder);
        for (command, replies) in case["replies"].as_object().unwrap() {
            let command = command.replace(' ', "-");
            let reply = &replies[0];
            let file = if command == "status" {
                "status.json"
            } else {
                "serve.json"
            };
            if reply["missing"] == true {
                let cli = format!("tailscale{}", std::env::consts::EXE_SUFFIX);
                fs::remove_file(machine.bin().join(cli)).unwrap();
            } else if reply["code"].is_number() {
                machine.write(
                    &format!("fail-{command}"),
                    reply["stderr"].as_str().unwrap(),
                );
            } else {
                machine.write(file, &here(reply["stdout"].as_str().unwrap()));
            }
        }
        // The fake applies `off` to what it reports; this one must keep reporting the route.
        if name == "off leaves it" {
            machine.write("off-ignored", "");
        }
        let policy = machine.root.path().join("policy.json");
        let mut document = case["policy"].clone();
        document["schemaVersion"] = 1.into();
        fs::write(&policy, document.to_string()).unwrap();
        let mut server = machine.server(port, |command| {
            command.env("T3CODE_DEV_MANAGED_POLICY_PATH", &policy);
        });
        match case["error"].as_str() {
            Some(error) => {
                assert_eq!(
                    server.exit().code(),
                    Some(77),
                    "{name}: {}",
                    machine.output()
                );
                assert!(
                    machine.output().contains(&here(error)),
                    "{name}: {}",
                    machine.output()
                );
            }
            None => assert!(
                server.ready().stop().success(),
                "{name}: {}",
                machine.output()
            ),
        }
        // A CLI that is not there records nothing.
        let ran = if name == "no cli" {
            json!([])
        } else {
            case["calls"].clone()
        };
        assert_eq!(json!(machine.calls()), ran, "{name}");
        drop(bound);
    }
}

#[test]
fn a_browser_on_the_tailnet_name_can_pair_and_its_address_is_recorded() {
    let machine = Machine::new("box.tail0000.ts.net");
    let port = free_port();
    let _server = machine.server(port, |_| {}).ready();
    let paired = machine.pair(&[]);
    let body = json!({"credential": line(&paired, "Token: ")}).to_string();
    let exchange = |host: &str, origin: &str| {
        request(
            port,
            "POST",
            "/api/auth/browser-session",
            &[
                ("Host", host),
                ("Origin", origin),
                ("Content-Type", "application/json"),
                ("X-Forwarded-For", "203.0.113.5, 100.64.0.9"),
                ("X-Forwarded-Proto", "https"),
            ],
            &body,
        )
    };
    for (host, origin) in [
        ("other.tail0000.ts.net", "https://other.tail0000.ts.net"),
        ("box.tail0000.ts.net", "https://box.tail0000.ts.net:8443"),
        ("box.tail0000.ts.net", "http://box.tail0000.ts.net"),
        ("box.tail0000.ts.net", "https://elsewhere.invalid"),
        ("elsewhere.invalid", "https://elsewhere.invalid"),
    ] {
        assert_ne!(exchange(host, origin).0, 200, "{host} from {origin}");
    }
    let (status, head, state) = exchange(
        "box.tail0000.ts.net:8443",
        "https://box.tail0000.ts.net:8443",
    );
    assert_eq!(status, 200, "{head} {state}");
    // The web app then opens its socket with that cookie and no ticket.
    let cookie = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("set-cookie")
                .then(|| value.split(';').next().unwrap().trim().to_owned())
        })
        .unwrap();
    let upgrade = |host: &str, origin: &str| {
        use tungstenite::client::IntoClientRequest;
        let mut request = format!("ws://127.0.0.1:{port}/ws?orchestrationProtocol=2")
            .into_client_request()
            .unwrap();
        for (name, value) in [("Host", host), ("Origin", origin), ("Cookie", &cookie)] {
            request.headers_mut().insert(name, value.parse().unwrap());
        }
        tungstenite::connect(request).is_ok()
    };
    assert!(upgrade(
        "box.tail0000.ts.net:8443",
        "https://box.tail0000.ts.net:8443"
    ));
    for (host, origin) in [
        ("box.tail0000.ts.net", "https://other.tail0000.ts.net"),
        ("other.tail0000.ts.net", "https://other.tail0000.ts.net"),
        ("box.tail0000.ts.net", "http://box.tail0000.ts.net"),
    ] {
        assert!(!upgrade(host, origin), "{host} from {origin}");
    }
    let listed = machine.run(
        &mut machine.command(),
        &["auth", "session", "list", "--json"],
    );
    let listed = String::from_utf8_lossy(&listed.stdout);
    assert!(listed.contains("100.64.0.9"), "{listed}");
}

#[test]
fn the_desktop_app_is_offered_the_magic_dns_endpoint() {
    let endpoints = |machine: &Machine, port: &str, enabled: &str| {
        let output = machine
            .command()
            .args(["__tailscale-endpoints", "http://127.0.0.1:1/", port, enabled])
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", stderr(&output));
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let machine = Machine::new("box.tail0000.ts.net");
    for (port, enabled, url) in [
        ("443", "false", "https://box.tail0000.ts.net/"),
        // Enabled, but nothing answers there.
        ("8443", "true", "https://box.tail0000.ts.net:8443/"),
    ] {
        let found = endpoints(&machine, port, enabled);
        assert_eq!(found[0]["id"], format!("tailscale-magicdns:{url}"), "{found}");
        assert_eq!(found[0]["httpBaseUrl"], url);
        assert_eq!(found[0]["status"], "unavailable");
    }
    assert!(machine.changes().is_empty(), "{:?}", machine.calls());
    machine.status("", json!({}));
    assert_eq!(endpoints(&machine, "443", "true"), json!([]));
}

#[test]
fn server_config_offers_the_tailscale_open_target() {
    use tungstenite::{Message, connect};
    let machine = Machine::new("box.tail.invalid");
    machine.write("prefs.json", r#"{"RunSSH":true,"WantRunning":true}"#);
    let port = free_port();
    let _server = machine.server(port, |_| {}).ready();
    let body = json!({"credential": line(&machine.pair(&[]), "Token: ")}).to_string();
    let (status, head, _) = request(
        port,
        "POST",
        "/api/auth/browser-session",
        &[("Content-Type", "application/json")],
        &body,
    );
    assert_eq!(status, 200);
    let cookie = head
        .lines()
        .find_map(|line| line.strip_prefix("set-cookie: "))
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let (_, _, ticket) = request(
        port,
        "POST",
        "/api/auth/websocket-ticket/rpc",
        &[("Cookie", &cookie)],
        "",
    );
    let (mut socket, _) = connect(format!(
        "ws://127.0.0.1:{port}/ws?orchestrationProtocol=2&wsTicket={}",
        ticket["ticket"].as_str().unwrap()
    ))
    .unwrap();
    if let tungstenite::stream::MaybeTlsStream::Plain(stream) = socket.get_mut() {
        stream.set_read_timeout(Some(WAIT)).unwrap();
    }
    socket
        .send(Message::Text(
            json!({"_tag":"Request","id":"1","tag":"server.getConfig","payload":{},"headers":[]})
                .to_string()
                .into(),
        ))
        .unwrap();
    let reply: Value = serde_json::from_str(socket.read().unwrap().to_text().unwrap()).unwrap();
    let config = &reply["exit"]["value"];
    let target = &config["remoteOpenTargets"][0];
    assert_eq!(target["kind"], "tailscale", "{reply}");
    assert_eq!(target["host"], "box.tail.invalid");
    // The name does not resolve, so there is no HTTPS route to advertise.
    assert_eq!(config["directEndpoints"], json!([]));
    assert_eq!(machine.changes(), [""; 0]);
}
