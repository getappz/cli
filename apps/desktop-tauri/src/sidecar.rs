use crate::DesktopState;
use hmac::{Hmac, Mac};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::Sha256;
use std::{
    env,
    fs::File,
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::PathBuf,
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tauri::{AppHandle, Manager};
#[cfg(windows)]
use tauri_plugin_dialog::DialogExt;

const BOOTSTRAP_WINDOW_MS: u128 = 12 * 60 * 60 * 1000;
const READINESS_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Clone, Debug, Serialize)]
pub struct ServerRuntime {
    pub port: u16,
    pub http_base_url: String,
    pub ws_base_url: String,
    pub bootstrap_token: String,
    pub bearer_token: Option<String>,
    #[serde(skip)]
    pub preview_relay: bool,
    #[serde(skip)]
    pub native_rust: bool,
    /// The standalone Rust server's program, when that is the server.
    #[serde(skip)]
    pub executable: Option<PathBuf>,
    #[cfg(windows)]
    #[serde(skip)]
    pub environment_id: Option<String>,
}

impl ServerRuntime {
    pub fn bootstrap(&self) -> Value {
        json!({
            "id": "primary",
            "label": "Local workspace",
            "httpBaseUrl": self.http_base_url,
            "wsBaseUrl": self.ws_base_url,
            "bootstrapToken": self.bootstrap_token,
        })
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(super) fn random_secret() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("random source");
    hex(&bytes)
}

fn bootstrap_token(secret: &str) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let window = now / BOOTSTRAP_WINDOW_MS;
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("hmac key");
    mac.update(format!("t3-desktop-bootstrap:{window}").as_bytes());
    hex(&mac.finalize().into_bytes())
}

pub(super) fn url_encode(value: &str) -> String {
    let mut result = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            result.push(byte as char);
        } else {
            result.push_str(&format!("%{byte:02X}"));
        }
    }
    result
}

fn dechunk(body: &str) -> String {
    let mut output = String::new();
    let mut rest = body;
    while let Some(index) = rest.find("\r\n") {
        let size = usize::from_str_radix(rest[..index].trim().split(';').next().unwrap_or("0"), 16)
            .unwrap_or(0);
        if size == 0 {
            break;
        }
        rest = &rest[index + 2..];
        if rest.len() < size {
            output.push_str(rest);
            break;
        }
        output.push_str(&rest[..size]);
        rest = &rest[size..];
        rest = rest.strip_prefix("\r\n").unwrap_or(rest);
    }
    output
}

fn http_request(
    port: u16,
    method: &str,
    path: &str,
    content_type: Option<&str>,
    body: Option<&str>,
) -> Option<(u16, String)> {
    request(
        ([127, 0, 0, 1], port).into(),
        method,
        path,
        content_type,
        body,
        None,
        Duration::from_secs(5),
    )
}

pub(super) fn project_request(
    runtime: &ServerRuntime,
    path: &str,
    payload: Option<&Value>,
) -> Option<(u16, String)> {
    let token = runtime.bearer_token.as_deref()?;
    if token.bytes().any(|byte| !byte.is_ascii_graphic()) || path.contains(['\r', '\n', ' ']) {
        return None;
    }
    let body = payload.map(Value::to_string);
    request(
        runtime
            .http_base_url
            .strip_prefix("http://")?
            .strip_suffix('/')?
            .parse()
            .ok()?,
        if body.is_some() { "POST" } else { "GET" },
        path,
        Some("application/json"),
        body.as_deref(),
        Some(token),
        Duration::from_secs(60),
    )
}

fn request(
    address: SocketAddr,
    method: &str,
    path: &str,
    content_type: Option<&str>,
    body: Option<&str>,
    token: Option<&str>,
    timeout: Duration,
) -> Option<(u16, String)> {
    let mut stream = TcpStream::connect(address).ok()?;
    stream.set_read_timeout(Some(timeout)).ok()?;
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .ok()?;
    let mut request =
        format!("{method} {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n");
    if let Some(token) = token {
        request.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    if let Some(body) = body {
        request.push_str(&format!(
            "Content-Type: {}\r\nContent-Length: {}\r\n",
            content_type.unwrap_or("application/x-www-form-urlencoded"),
            body.len()
        ));
    }
    request.push_str("\r\n");
    if let Some(body) = body {
        request.push_str(body);
    }
    stream.write_all(request.as_bytes()).ok()?;
    let mut response = String::new();
    if token.is_some() {
        stream
            .take(8 * 1024 * 1024 + 1)
            .read_to_string(&mut response)
            .ok()?;
        if response.len() > 8 * 1024 * 1024 {
            return None;
        }
    } else {
        stream.read_to_string(&mut response).ok()?;
    }
    let status = response.split_whitespace().nth(1)?.parse().ok()?;
    let split = response.find("\r\n\r\n")? + 4;
    let headers = &response[..split];
    let payload = if headers
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        dechunk(&response[split..])
    } else {
        response[split..].to_owned()
    };
    Some((status, payload))
}

fn server_entry(app: &AppHandle) -> PathBuf {
    let checkout_entry = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../server/dist/bin.mjs");
    // The development build resolves external Node packages from the server workspace.
    if cfg!(debug_assertions) && checkout_entry.is_file() {
        return checkout_entry;
    }
    if let Ok(dir) = app.path().resource_dir() {
        for relative in [
            PathBuf::from("apps/server/dist/bin.mjs"),
            PathBuf::from("server/dist/bin.mjs"),
            PathBuf::from("dist/bin.mjs"),
            PathBuf::from("bin.mjs"),
        ] {
            let path = dir.join(relative);
            if path.is_file() {
                return path;
            }
        }
    }
    checkout_entry
}

fn wait_for_ready(port: u16, child: &mut Child) -> bool {
    let deadline = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        + READINESS_TIMEOUT;
    loop {
        if let Ok(Some(_)) = child.try_wait() {
            return false;
        }
        if let Some((status, _)) =
            http_request(port, "GET", "/.well-known/t3/environment", None, None)
        {
            if status == 200 {
                return true;
            }
        }
        if SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            >= deadline
        {
            return false;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn exchange_bearer(port: u16, credential: &str) -> Option<String> {
    let body = format!(
        "grant_type={}&subject_token={}&subject_token_type={}&requested_token_type={}&client_label={}&client_device_type=desktop",
        url_encode("urn:ietf:params:oauth:grant-type:token-exchange"),
        url_encode(credential),
        url_encode("urn:t3:params:oauth:token-type:environment-bootstrap"),
        url_encode("urn:ietf:params:oauth:token-type:access_token"),
        url_encode("Appz Studio Desktop"),
    );
    let (status, payload) = http_request(
        port,
        "POST",
        "/oauth/token",
        Some("application/x-www-form-urlencoded"),
        Some(&body),
    )?;
    if !(200..300).contains(&status) {
        return None;
    }
    let value: Value = serde_json::from_str(&payload).ok()?;
    value.get("access_token")?.as_str().map(str::to_owned)
}

/// Long enough for the server to remove its Tailscale Serve route.
const STOP_TIMEOUT: Duration = Duration::from_secs(15);

/// Stops a server, returning how it exited unless it had to be killed. One started with
/// `T3CODE_TAURI_OWNER_PIPE` stops itself once its stdin closes, removing its Tailscale Serve route
/// on the way, which a kill would leave behind.
pub(crate) fn stop_server(mut child: Child) -> Option<ExitStatus> {
    if child.stdin.take().is_some() {
        let deadline = Instant::now() + STOP_TIMEOUT;
        while Instant::now() < deadline {
            if let Ok(Some(status)) = child.try_wait() {
                return Some(status);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    None
}

/// Sets what makes a standalone Rust server apply the saved Tailscale Serve choice, and take it
/// down again when this app stops it.
fn own_server(command: &mut Command, (serve, port): (bool, u16)) -> &mut Command {
    command
        .env("T3CODE_TAILSCALE_SERVE", serve.to_string())
        .env("T3CODE_TAILSCALE_SERVE_PORT", port.to_string())
        .env("T3CODE_TAURI_OWNER_PIPE", "1")
        .stdin(Stdio::piped())
}

fn sidecar_debug(home: &std::path::Path, msg: &str) {
    let _ = std::fs::create_dir_all(home);
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(home.join("tauri-sidecar.debug.log"))
        .and_then(|mut f| {
            use std::io::Write as _;
            writeln!(f, "{msg}")
        });
}

fn start_blocking_once(app: &AppHandle, home: &PathBuf) -> Option<ServerRuntime> {
    let entry = server_entry(app);
    if !entry.is_file() {
        sidecar_debug(home, &format!("missing server entry: {}", entry.display()));
        return None;
    }
    if let Err(err) = std::fs::create_dir_all(home) {
        sidecar_debug(home, &format!("create_dir_all failed: {err}"));
        return None;
    }
    let listener = match TcpListener::bind(("127.0.0.1", 0)) {
        Ok(listener) => listener,
        Err(err) => {
            sidecar_debug(home, &format!("bind failed: {err}"));
            return None;
        }
    };
    let port = match listener.local_addr() {
        Ok(addr) => addr.port(),
        Err(err) => {
            sidecar_debug(home, &format!("local_addr failed: {err}"));
            return None;
        }
    };
    drop(listener);
    sidecar_debug(
        home,
        &format!("starting node entry={} port={port}", entry.display()),
    );

    let secret = random_secret();
    let token = bootstrap_token(&secret);
    let (tailscale_serve, tailscale_port) =
        crate::bridge::tailscale_serve(&app.state::<DesktopState>());
    #[allow(unused_mut)]
    let mut envelope = json!({
        "mode": "desktop",
        "noBrowser": true,
        "port": port,
        "t3Home": home.to_string_lossy(),
        "host": "127.0.0.1",
        "desktopBootstrapToken": token,
        "desktopBootstrapSecret": secret,
        "shellEnvironmentPrepared": true,
        "tailscaleServeEnabled": tailscale_serve,
        "tailscaleServePort": tailscale_port,
    });

    #[cfg(windows)]
    {
        let secret = random_secret();
        match crate::preview_relay::start(app.clone(), secret.clone()) {
            Ok(port) => envelope["desktopBrowserSocket"] = json!({"port": port, "secret": secret}),
            Err(error) => sidecar_debug(home, &format!("preview relay startup failed: {error}")),
        }
    }

    let stdout = match File::create(home.join("tauri-server.log")) {
        Ok(file) => file,
        Err(err) => {
            sidecar_debug(home, &format!("create tauri-server.log failed: {err}"));
            return None;
        }
    };
    let stderr = match File::create(home.join("tauri-server.err")) {
        Ok(file) => file,
        Err(err) => {
            sidecar_debug(home, &format!("create tauri-server.err failed: {err}"));
            return None;
        }
    };
    let resolved_home = std::path::absolute(home).ok()?;
    let executable = match env::current_exe() {
        Ok(path) => path,
        Err(error) => {
            sidecar_debug(home, &format!("locate Rust HTTP frontend: {error}"));
            return None;
        }
    };
    let mut command = Command::new("node");
    command.env_remove("T3_NATIVE_PREVIEW_PORT");
    #[cfg(windows)]
    if env::var("T3_TAURI_PREVIEW_BACKEND").as_deref() == Ok("chromiumoxide") {
        match crate::native_preview::start(app.clone()) {
            Ok(port) => {
                command.env("T3_NATIVE_PREVIEW_PORT", port.to_string());
            }
            Err(error) => {
                sidecar_debug(home, &format!("start native preview: {error}"));
                return None;
            }
        }
    }
    let mut child: Child = match command
        .arg(&entry)
        .arg("serve")
        .current_dir(entry.parent().unwrap_or(home.as_path()))
        .env("T3CODE_HOME", &resolved_home)
        .env("T3CODE_TAURI_DELIVERIES", resolved_home.join("userdata"))
        .env("T3CODE_BOOTSTRAP_FD", "0")
        .env("T3CODE_RUST_HTTP_FRONTEND", &executable)
        .env("T3CODE_RUST_HTTP_CONFIG_V2_CLI", &executable)
        .stdin(Stdio::piped())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            sidecar_debug(home, &format!("spawn node failed: {err}"));
            return None;
        }
    };

    if let Some(mut stdin) = child.stdin.take() {
        let _ = writeln!(stdin, "{envelope}");
        let _ = stdin.flush();
    }

    if !wait_for_ready(port, &mut child) {
        sidecar_debug(home, &format!("readiness timeout/exit on port {port}"));
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }

    let mut runtime = ServerRuntime {
        port,
        http_base_url: format!("http://127.0.0.1:{port}/"),
        ws_base_url: format!("ws://127.0.0.1:{port}"),
        bootstrap_token: token,
        bearer_token: None,
        preview_relay: envelope.get("desktopBrowserSocket").is_some(),
        native_rust: false,
        executable: None,
        #[cfg(windows)]
        environment_id: http_request(port, "GET", "/.well-known/t3/environment", None, None)
            .and_then(|(_, body)| serde_json::from_str::<Value>(&body).ok())
            .and_then(|body| body["environmentId"].as_str().map(str::to_owned)),
    };
    runtime.bearer_token = exchange_bearer(port, &runtime.bootstrap_token);
    sidecar_debug(
        home,
        &format!(
            "ready port={port} bearer_present={}",
            runtime.bearer_token.is_some()
        ),
    );
    Some(register(app, child, runtime))
}

fn register(app: &AppHandle, child: Child, runtime: ServerRuntime) -> ServerRuntime {
    let state = app.state::<DesktopState>();
    if let Ok(mut guard) = state.sidecar.lock() {
        *guard = Some(child);
    }
    if let Ok(mut guard) = state.server.lock() {
        *guard = Some(runtime.clone());
    }
    runtime
}

// Node's `HOME_OWNERSHIP_RELEASE_GRACE`: the backend's quit stop timeout (7 s) plus 3 s.
#[cfg(windows)]
const HOME_OWNERSHIP_RELEASE_GRACE: Duration = Duration::from_secs(10);

/// Node's `homeOwnedMessage` for a server that still owns the T3 home after the grace.
#[cfg(windows)]
fn home_owned_message(runtime: &std::path::Path) -> String {
    let owner = std::fs::read(runtime)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    match owner.as_ref().and_then(|o| Some((o["pid"].as_u64()?, o["port"].as_u64()?))) {
        Some((pid, port)) => format!(
            "Another Appz Studio server is using this T3 home (PID {pid}, port {port}). Stop that server, and reopen Appz Studio. You can also set a separate T3CODE_HOME and pair with the running server."
        ),
        None => "Another Appz Studio server is using this data directory. Stop that server, and reopen Appz Studio. You can also set a separate T3CODE_HOME and pair with the running server.".into(),
    }
}

/// The server already running on this home, if Studio can use it as its own.
#[cfg(windows)]
fn running_server(userdata: &std::path::Path) -> Option<(SocketAddr, String)> {
    let ready: Value =
        serde_json::from_slice(&std::fs::read(userdata.join("server-runtime.json")).ok()?).ok()?;
    let address = native_address(&ready, u32::try_from(ready["pid"].as_u64()?).ok()?)?;
    let (status, body) = request(
        address,
        "GET",
        "/.well-known/t3/environment",
        None,
        None,
        None,
        Duration::from_secs(5),
    )?;
    let descriptor: Value = serde_json::from_str(&body).ok()?;
    let id = descriptor["environmentId"].as_str()?;
    let home_id = std::fs::read_to_string(userdata.join("environment-id")).ok()?;
    (status == 200 && descriptor["orchestrationProtocolVersion"] == 2 && id == home_id.trim())
        .then(|| (address, id.to_owned()))
}

#[cfg(windows)]
fn native_address(ready: &Value, pid: u32) -> Option<SocketAddr> {
    let port = u16::try_from(ready["port"].as_u64()?).ok()?;
    let address = SocketAddr::new(ready["host"].as_str()?.parse().ok()?, port);
    (port != 0
        && ready["pid"] == pid
        && address.ip().is_loopback()
        && ready["origin"] == format!("http://{address}")
        && ready["nativeLocalPairing"] == true)
        .then_some(address)
}

#[cfg(windows)]
fn start_native(
    app: &AppHandle,
    home: &std::path::Path,
    executable: &std::path::Path,
) -> Result<ServerRuntime, Box<dyn std::error::Error>> {
    use std::os::windows::process::CommandExt;

    if !executable.is_absolute() || !executable.is_file() {
        return Err("T3CODE_TAURI_RUST_SERVER must name an absolute path to t3.exe".into());
    }
    std::fs::create_dir_all(home)?;
    let command = || {
        let mut command = Command::new(executable);
        command.env("T3CODE_HOME", home);
        command.env_remove("VITE_DEV_SERVER_URL");
        command.creation_flags(0x08000000);
        command.stdin(Stdio::null());
        command
    };
    let secret = random_secret();
    let relay = crate::preview_relay::start_standalone(app.clone(), secret.clone())?;
    let gates = crate::native_preview::start(app.clone())?;
    let mut tailscale = crate::bridge::tailscale_serve(&app.state::<DesktopState>());
    let spawn = |tailscale| -> std::io::Result<Child> {
        own_server(&mut command(), tailscale)
            .env("T3_STANDALONE_PREVIEW_RELAY", relay.to_string())
            .env("T3_STANDALONE_PREVIEW_SECRET", &secret)
            .env("T3_STANDALONE_PREVIEW_GATES", gates.to_string())
            // The server stops itself once this app is gone, like Node's launcher watch.
            .env("T3CODE_LAUNCHER_PID", std::process::id().to_string())
            // No `--port`: the server takes 3773, or a free one if that is in use, so a paired
            // browser or tunnel still finds it after a restart.
            .args(["serve", "--host", "127.0.0.1", "--no-browser"])
            .stdout(File::create(home.join("tauri-server.log"))?)
            .stderr(File::create(home.join("tauri-server.err"))?)
            .spawn()
    };
    let mut child = spawn(tailscale)?;

    let mut initialize = || -> Result<(ServerRuntime, bool), Box<dyn std::error::Error>> {
        let path = home.join("userdata/server-runtime.json");
        // A quitting app's server holds the lock until it exits; wait for it like Node does.
        let release = Instant::now() + HOME_OWNERSHIP_RELEASE_GRACE;
        let deadline = Instant::now() + READINESS_TIMEOUT;
        let (address, environment_id, attached) = loop {
            if let Some(exit) = child.try_wait()? {
                // A managed policy refuses Serve. As Electron does, run without it and keep the
                // saved choice for when the policy allows it.
                if tailscale.0 && exit.code() == Some(77) {
                    tailscale.0 = false;
                    child = spawn(tailscale)?;
                    continue;
                }
                let owned = std::fs::read_to_string(home.join("tauri-server.err"))
                    .is_ok_and(|err| err.contains("already owns"));
                if !owned {
                    return Err("The standalone Rust server exited during startup".into());
                }
                if Instant::now() >= release {
                    // Not a quitting app's server, so use it rather than start a second one.
                    match running_server(&home.join("userdata")) {
                        Some((address, id)) => break (address, id, true),
                        None => return Err(home_owned_message(&path).into()),
                    }
                }
                std::thread::sleep(Duration::from_millis(250));
                child = spawn(tailscale)?;
                continue;
            }
            if let Some(address) = std::fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .and_then(|ready| native_address(&ready, child.id()))
                && let Some((200, body)) = request(
                    address,
                    "GET",
                    "/.well-known/t3/environment",
                    None,
                    None,
                    None,
                    Duration::from_secs(5),
                )
                && let Ok(descriptor) = serde_json::from_str::<Value>(&body)
                && let Some(id) = descriptor["environmentId"].as_str()
            {
                break (address, id.to_owned(), false);
            }
            if Instant::now() >= deadline {
                return Err("Timed out waiting for the standalone Rust server".into());
            }
            std::thread::sleep(Duration::from_millis(100));
        };

        let output = command()
            .args([
                "auth",
                "session",
                "issue",
                "--label",
                "Appz Studio Desktop",
                "--token-only",
            ])
            .stderr(Stdio::null())
            .output()?;
        let token = String::from_utf8(output.stdout)?;
        let token = token.trim();
        if !output.status.success() || token.is_empty() || token.chars().any(char::is_whitespace) {
            return Err("The standalone Rust server could not issue a desktop session".into());
        }
        let runtime = ServerRuntime {
            port: address.port(),
            http_base_url: format!("http://{address}/"),
            ws_base_url: format!("ws://{address}"),
            bootstrap_token: String::new(),
            bearer_token: Some(token.to_owned()),
            preview_relay: false,
            native_rust: true,
            executable: Some(executable.to_owned()),
            environment_id: Some(environment_id),
        };
        Ok((runtime, attached))
    };
    match initialize() {
        // Someone else's server: keep no child, so quitting Studio leaves it running.
        Ok((runtime, true)) => {
            sidecar_debug(
                home,
                &format!("attached to the running server port={}", runtime.port),
            );
            if let Ok(mut guard) = app.state::<DesktopState>().server.lock() {
                *guard = Some(runtime.clone());
            }
            Ok(runtime)
        }
        Ok((runtime, false)) => {
            sidecar_debug(
                home,
                &format!("standalone Rust server ready port={}", runtime.port),
            );
            Ok(register(app, child, runtime))
        }
        Err(error) => {
            stop_server(child);
            Err(error)
        }
    }
}

pub fn start_blocking(app: &AppHandle, home: &PathBuf) -> Option<ServerRuntime> {
    if env::var_os("T3CODE_TAURI_NO_SIDECAR").is_some() {
        sidecar_debug(home, "skipped: T3CODE_TAURI_NO_SIDECAR set");
        return None;
    }
    #[cfg(windows)]
    if let Some(executable) = env::var_os("T3CODE_TAURI_RUST_SERVER")
        .map(PathBuf::from)
        .or_else(|| {
            let bundled = app
                .path()
                .resource_dir()
                .ok()?
                .join("standalone-rust/appz-code.exe");
            bundled.is_file().then_some(bundled)
        })
    {
        return match start_native(app, home, &executable) {
            Ok(runtime) => Some(runtime),
            Err(error) => {
                sidecar_debug(
                    home,
                    &format!("standalone Rust server startup failed: {error}"),
                );
                // Otherwise the window only reports that it has no local bearer token.
                app.dialog()
                    .message(error.to_string())
                    .title("Appz Studio could not start its server")
                    .show(|_| {});
                None
            }
        };
    }
    #[cfg(not(windows))]
    if let Some(executable) = env::var_os("T3CODE_TAURI_RUST_SERVER") {
        return start_rust(app, home, PathBuf::from(executable));
    }
    for attempt in 0..3 {
        if let Some(runtime) = start_blocking_once(app, home) {
            return Some(runtime);
        }
        if attempt < 2 {
            sidecar_debug(
                home,
                &format!(
                    "retrying sidecar start after failure attempt={}",
                    attempt + 1
                ),
            );
            std::thread::sleep(Duration::from_millis(1000));
        }
    }
    None
}

#[cfg(not(windows))]
fn start_rust(app: &AppHandle, home: &PathBuf, executable: PathBuf) -> Option<ServerRuntime> {
    let start = || -> Result<ServerRuntime, String> {
        let executable = executable.canonicalize().map_err(|e| e.to_string())?;
        std::fs::create_dir_all(home).map_err(|e| e.to_string())?;
        let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|e| e.to_string())?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let client = env::var_os("T3CODE_DESKTOP_CLIENT_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../web/dist"));
        let mut command = Command::new(&executable);
        command
            .args([
                "serve",
                "--host",
                "127.0.0.1",
                "--port",
                &port.to_string(),
                "--no-browser",
            ])
            .env("T3CODE_HOME", home)
            .env("T3CODE_DESKTOP_CLIENT_DIR", client)
            .env("T3CODE_LAUNCHER_PID", std::process::id().to_string())
            .stdout(File::create(home.join("tauri-server.log")).map_err(|e| e.to_string())?)
            .stderr(File::create(home.join("tauri-server.err")).map_err(|e| e.to_string())?);
        own_server(
            &mut command,
            crate::bridge::tailscale_serve(&app.state::<DesktopState>()),
        );
        drop(listener);
        let mut child = command.spawn().map_err(|e| e.to_string())?;
        let origin = format!("http://127.0.0.1:{port}");
        let bearer = (|| -> Result<String, String> {
            if !wait_for_ready(port, &mut child) {
                return Err("Rust server did not become ready".into());
            }
            let session = Command::new(&executable)
                .args([
                    "auth",
                    "session",
                    "issue",
                    "--label",
                    "Appz Studio Desktop",
                    "--subject",
                    "tauri-desktop",
                    "--token-only",
                ])
                .env("T3CODE_HOME", home)
                .output()
                .map_err(|e| e.to_string())?;
            if !session.status.success() {
                return Err("Could not create a Rust server desktop session".into());
            }
            let token = String::from_utf8(session.stdout)
                .map_err(|_| "Invalid desktop session encoding")?;
            let token = token.trim();
            if token.is_empty() || token.chars().any(char::is_whitespace) {
                return Err("Rust server returned an invalid desktop session".into());
            }
            Ok(token.to_owned())
        })();
        let bearer_token = match bearer {
            Ok(token) => token,
            Err(error) => {
                stop_server(child);
                return Err(error);
            }
        };
        let runtime = ServerRuntime {
            port,
            http_base_url: format!("{origin}/"),
            ws_base_url: format!("ws://127.0.0.1:{port}"),
            bootstrap_token: String::new(),
            bearer_token: Some(bearer_token),
            preview_relay: false,
            native_rust: true,
            executable: Some(executable),
            #[cfg(windows)]
            environment_id: None,
        };
        let state = app.state::<DesktopState>();
        *state.sidecar.lock().expect("sidecar lock") = Some(child);
        *state.server.lock().expect("server lock") = Some(runtime.clone());
        Ok(runtime)
    };
    match start() {
        Ok(runtime) => Some(runtime),
        Err(error) => {
            sidecar_debug(home, &error);
            None
        }
    }
}

#[tauri::command]
pub fn sidecar_start(app: AppHandle) -> Option<ServerRuntime> {
    start_blocking(&app, &app.state::<DesktopState>().home)
}

#[tauri::command]
pub fn sidecar_stop(app: AppHandle, state: tauri::State<'_, DesktopState>) -> String {
    crate::project_view::close_preview(&app);
    let child = state.sidecar.lock().expect("sidecar lock").take();
    if let Some(child) = child {
        stop_server(child);
    }
    "stopped".into()
}

#[tauri::command]
pub fn sidecar_status(state: tauri::State<'_, DesktopState>) -> Option<ServerRuntime> {
    state.server.lock().expect("server lock").clone()
}

#[cfg(test)]
mod stop_tests {
    use super::*;

    /// `sort` reads until its input closes, as an owned server does.
    #[test]
    fn a_server_holding_an_owner_pipe_is_left_to_stop_itself() {
        let child = Command::new("sort")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .expect("sort");
        assert!(stop_server(child).is_some_and(|exit| exit.success()));
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn accepts_ipv6_loopback_runtime() {
        let ready = json!({"pid":41,"host":"::1","port":43210,
            "origin":"http://[::1]:43210","nativeLocalPairing":true});
        assert_eq!(
            native_address(&ready, 41),
            Some("[::1]:43210".parse().unwrap())
        );
    }

    #[test]
    fn only_accepts_the_owned_loopback_runtime() {
        let ready = json!({"pid":41,"host":"127.0.0.1","port":43210,
            "origin":"http://127.0.0.1:43210","nativeLocalPairing":true});
        assert_eq!(
            native_address(&ready, 41),
            Some("127.0.0.1:43210".parse().unwrap())
        );
        assert_eq!(native_address(&ready, 42), None);
        let mut other = ready;
        other["origin"] = json!("http://localhost:43210");
        assert_eq!(native_address(&other, 41), None);
    }

    fn recorded_server(
        name: &str,
        served: &str,
        native: bool,
        host: &str,
    ) -> (PathBuf, SocketAddr, std::thread::JoinHandle<String>) {
        let listener = TcpListener::bind((host, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let body = json!({"environmentId": served, "orchestrationProtocolVersion": 2}).to_string();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut bytes = [0; 4096];
            let size = stream.read(&mut bytes).unwrap();
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            String::from_utf8_lossy(&bytes[..size]).into_owned()
        });
        let dir = env::temp_dir().join(format!("studio-attach-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("environment-id"), "env-1\n").unwrap();
        let ready = json!({"pid":41,"host":host,"port":address.port(),
            "origin":format!("http://{address}"),"nativeLocalPairing":native});
        std::fs::write(dir.join("server-runtime.json"), ready.to_string()).unwrap();
        (dir, address, server)
    }

    #[test]
    fn attaches_to_the_running_server_of_this_home() {
        for (name, host) in [("ipv4", "127.0.0.1"), ("ipv6", "::1")] {
            let (dir, address, server) = recorded_server(name, "env-1", true, host);
            let result = running_server(&dir);
            if result.is_none() {
                let _ = TcpStream::connect(address);
            }
            let request = server.join().unwrap();
            std::fs::remove_dir_all(dir).unwrap();
            assert_eq!(result, Some((address, "env-1".to_owned())));
            assert!(request.contains(&format!("Host: {address}\r\n")));
        }
    }

    #[test]
    fn does_not_attach_to_a_server_of_another_home() {
        let (dir, address, server) = recorded_server("other", "env-2", true, "::1");
        let result = running_server(&dir);
        let request = server.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(result, None);
        assert!(request.contains(&format!("Host: {address}\r\n")));
    }

    #[test]
    fn does_not_attach_to_a_server_that_cannot_pair_locally() {
        let (dir, address, server) = recorded_server("node", "env-1", false, "127.0.0.1");
        let result = running_server(&dir);
        drop(TcpStream::connect(address).unwrap());
        server.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn project_requests_use_the_ipv6_runtime_address() {
        let (dir, address, server) = recorded_server("project-ipv6", "env-1", true, "::1");
        let runtime = ServerRuntime {
            port: address.port(),
            http_base_url: format!("http://{address}/"),
            ws_base_url: format!("ws://{address}"),
            bootstrap_token: String::new(),
            bearer_token: Some("fixture-token".into()),
            preview_relay: false,
            native_rust: true,
            executable: None,
            environment_id: Some("env-1".into()),
        };
        let result = project_request(&runtime, "/api/projects", None);
        if result.is_none() {
            let _ = TcpStream::connect(address);
        }
        let request = server.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(result.map(|(status, _)| status), Some(200));
        assert!(request.contains(&format!("Host: {address}\r\n")));
        assert!(request.contains("Authorization: Bearer fixture-token\r\n"));
    }

    #[test]
    fn refuses_nonloopback_runtime_addresses() {
        for host in ["192.0.2.1", "0.0.0.0", "::", "2001:db8::1", "localhost"] {
            let authority = if host.contains(':') {
                format!("[{host}]")
            } else {
                host.to_owned()
            };
            let ready = json!({"pid":41,"host":host,"port":43210,
                "origin":format!("http://{authority}:43210"),"nativeLocalPairing":true});
            assert_eq!(native_address(&ready, 41), None, "{host}");
        }
    }
}
