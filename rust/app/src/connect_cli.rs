mod install;
mod oauth;
pub(crate) use install::install_with_progress;
pub(crate) mod reachability;
pub(crate) mod relay;

use serde_json::{Value, json};
use std::{
    env,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    process::{ExitCode, Stdio},
    time::Duration,
};
use url::Url;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const TOKEN: &str = "cloud-cli-oauth-token";
const DESIRED: &str = "cloud-cli-desired-link";
const LINKED: &str = "cloud-linked-user-id";
const TUNNEL: &str = "cloud-endpoint-runtime-config";
const PUBLISH: &str = "cloud-publish-agent-activity";
const REVOKED: &str = "cloud-link-revoked";
const RELAY_URL: &str = "cloud-relay-url";
const RELAY_CREDENTIAL: &str = "cloud-relay-environment-credential";
const PINNED: &str = "2026.10.4";

const COMMANDS: &[(&str, &str, &str)] = &[
    (
        "login",
        "Authorize the T3 Connect CLI without enabling remote access.",
        "  --headless           Sign in with a URL and code on any device. Automatic without a terminal or over SSH.\n",
    ),
    (
        "link",
        "Authorize this environment for T3 Connect on next start.",
        "  --headless           Sign in with a URL and code on any device. Automatic without a terminal or over SSH.\n  --publish-only       Link to publish agent activity only, with no managed tunnel. Reach this environment out of band (e.g. Tailscale).\n",
    ),
    (
        "publish",
        "Toggle publishing agent activity (push notifications and Live Activities) to your mobile clients.",
        "  --disable            Stop publishing agent activity to your mobile clients.\n",
    ),
    (
        "status",
        "Show T3 Connect setup and check that other devices can reach this machine.",
        "  --json               Emit JSON instead of human-readable output.\n",
    ),
    (
        "unlink",
        "Disable T3 Connect while retaining the stored authorization.",
        "",
    ),
    (
        "logout",
        "Disable T3 Connect and clear the stored CLI authorization.",
        "",
    ),
];
const ROOT_DESC: &str = "Set up T3 Connect for this machine. Same as `t3 up --connect`.";

pub(crate) fn configured_value(name: &str, built: Option<&str>) -> Option<String> {
    env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| built.map(str::to_owned))
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn secure_origin(value: &str) -> Option<Url> {
    let url = Url::parse(value).ok()?;
    (url.scheme() == "https"
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && url.path().bytes().all(|byte| byte == b'/'))
    .then(|| Url::parse(&url.origin().ascii_serialization()).expect("HTTPS origin"))
}

struct Config {
    relay: Url,
    publishable_key: String,
    client_id: String,
}

impl Config {
    fn load() -> Option<Self> {
        let relay = configured_value("T3CODE_RELAY_URL", option_env!("T3CODE_RELAY_URL"))
            .and_then(|value| secure_origin(&value))
            .or_else(|| option_env!("T3CODE_RELAY_URL").and_then(secure_origin))?;
        Some(Self {
            relay,
            publishable_key: configured_value(
                "T3CODE_CLERK_PUBLISHABLE_KEY",
                option_env!("T3CODE_CLERK_PUBLISHABLE_KEY"),
            )?,
            client_id: configured_value(
                "T3CODE_CLERK_CLI_OAUTH_CLIENT_ID",
                option_env!("T3CODE_CLERK_CLI_OAUTH_CLIENT_ID"),
            )?,
        })
    }
}

fn help(command: Option<&(&str, &str, &str)>) {
    let (name, description, flags) = command.copied().unwrap_or(("", ROOT_DESC, COMMANDS[0].2));
    let usage = if name.is_empty() {
        "<subcommand> [flags]".into()
    } else {
        format!("{name} [flags]")
    };
    println!("DESCRIPTION\n  {description}\n\nUSAGE\n  t3 connect {usage}\n\nFLAGS");
    println!(
        "  --base-dir string    Explicit T3 Code data directory; runtime state is stored under userdata (equivalent to T3CODE_HOME)."
    );
    let globals = include_str!("../../app-cases/connect-help.stdout")
        .split_once("GLOBAL FLAGS")
        .expect("global flags")
        .1;
    print!("{flags}\nGLOBAL FLAGS{globals}");
    if command.is_none() {
        println!("\nSUBCOMMANDS");
        for (name, description, _) in COMMANDS {
            println!("  {name:10} {description}");
        }
    }
}

#[derive(Default)]
struct Flags {
    command: Option<&'static (&'static str, &'static str, &'static str)>,
    base: Option<OsString>,
    json: bool,
    headless: bool,
    publish_only: bool,
    disable: bool,
    help: bool,
}

impl Flags {
    fn read(&mut self, args: &[OsString]) -> Result<()> {
        let mut args = args.iter().map(|word| word.to_string_lossy()).peekable();
        let mut command_flags = Vec::new();
        while let Some(arg) = args.next() {
            let (flag, value) = arg
                .split_once('=')
                .map_or((arg.as_ref(), None), |(k, v)| (k, Some(v)));
            match flag {
                "--help" | "-h" => self.help = value != Some("false"),
                "--base-dir" | "--log-level" => {
                    let value = value
                        .map(OsString::from)
                        .or_else(|| {
                            args.next_if(|word| !word.starts_with('-'))
                                .map(|word| OsString::from(word.as_ref()))
                        })
                        .ok_or_else(|| {
                            format!("Missing value for flag {flag}. Expected: string")
                        })?;
                    if flag == "--base-dir" {
                        self.base = Some(value);
                    }
                }
                "--json" | "--headless" | "--publish-only" | "--disable" => {
                    let enabled = match value {
                        None | Some("true") => true,
                        Some("false") => false,
                        Some(value) => {
                            return Err(format!(
                                "Invalid value for flag {flag}: {value:?}. Expected: boolean"
                            )
                            .into());
                        }
                    };
                    match flag {
                        "--json" => self.json = enabled,
                        "--headless" => self.headless = enabled,
                        "--publish-only" => self.publish_only = enabled,
                        _ => self.disable = enabled,
                    }
                    command_flags.push(flag.to_owned());
                }
                word if value.is_none() && self.command.is_none() => {
                    self.command = Some(
                        COMMANDS
                            .iter()
                            .find(|(name, _, _)| *name == word)
                            .ok_or_else(|| format!("Unrecognized argument: {word}"))?,
                    );
                }
                word => return Err(format!("Unrecognized argument: {word}").into()),
            }
        }
        let allowed = self.command.map_or(COMMANDS[0].2, |(_, _, flags)| flags);
        for flag in command_flags {
            if !allowed.contains(&flag) {
                return Err(format!("Unrecognized flag: {flag}").into());
            }
        }
        Ok(())
    }
}

pub(crate) fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    let [group, rest @ ..] = args else {
        return None;
    };
    if group != "connect" || crate::is_version_request(args) {
        return None;
    }
    let config = Config::load()?;
    let mut flags = Flags::default();
    let parsed = flags.read(rest);
    if flags.help {
        help(flags.command);
        return Some(ExitCode::SUCCESS);
    }
    if let Err(error) = parsed {
        help(flags.command);
        eprintln!("\nERROR\n  {error}");
        return Some(ExitCode::FAILURE);
    }
    if flags.command.is_none() {
        return Some(crate::service_cli::connect_setup(
            flags.base,
            flags.headless,
        ));
    }
    let result = (|| {
        let dir = crate::serve::skills_state_dir(flags.base.clone())?;
        let secrets = Secrets::open(&dir)?;
        match flags.command.map(|(name, _, _)| *name) {
            Some("status") => status(&secrets, &dir, &flags),
            Some("login") => {
                require_allowed()?;
                println!("T3 Connect\n");
                let token = oauth::authorize(&config, &secrets, flags.headless)?;
                println!("✓ Signed in{}", identity_suffix(&token));
                Ok(())
            }
            Some("link") => link(&config, &secrets, &dir, &flags),
            Some("publish") => publish(&secrets, &flags),
            Some(command @ ("unlink" | "logout")) => {
                disconnect(&config, &secrets, &dir, command == "logout")
            }
            _ => unreachable!("validated Connect subcommand"),
        }
    })();
    Some(match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    })
}

fn identity_suffix(token: &oauth::Token) -> String {
    token
        .identity
        .as_ref()
        .map_or_else(String::new, |name| format!(" as {name}"))
}

fn require_allowed() -> Result<()> {
    if connect_refusal()?.is_some() {
        return Err("T3 Connect is disabled by managed policy.".into());
    }
    Ok(())
}

/// Node's `ManagedLimits.refuseConnect` message when the installed policy turns T3 Connect off.
fn connect_refusal() -> std::result::Result<Option<String>, String> {
    let Some((_, policy)) = crate::policy_cli::installed_policy()? else {
        return Ok(None);
    };
    let limits = &policy["limits"];
    let disallowed = limits["connect"] == false
        || limits["clients"]
            .as_array()
            .is_some_and(|clients| !clients.iter().any(|client| client == "remote"));
    Ok(disallowed.then(|| {
        let organization = policy["organization"].as_str().unwrap_or("Your organization");
        format!("{organization}'s policy does not allow T3 Connect")
    }))
}

pub(crate) struct Secrets(PathBuf);

#[derive(serde::Serialize)]
pub(crate) struct SetupStatus {
    pub(crate) enabled: bool,
    pub(crate) revoked: bool,
}

/// The `cloudflared` for `serve --share`, installing the pinned release when none is present.
pub(crate) fn cloudflared(
    state_dir: &Path,
) -> std::result::Result<PathBuf, String> {
    if relay_client(state_dir)["status"] != "available" {
        println!("Downloading cloudflared {PINNED}...");
    }
    let client = install::acquire(state_dir, false).map_err(|error| error.to_string())?;
    client
        .and_then(|client| client["executablePath"].as_str().map(PathBuf::from))
        .ok_or_else(|| "cloudflared is unavailable".into())
}

pub(crate) fn setup_status(state_dir: &Path) -> io::Result<Option<SetupStatus>> {
    if Config::load().is_none() {
        return Ok(None);
    }
    let secrets = Secrets(state_dir.join("secrets"));
    let revoked = secrets.get(REVOKED)?.is_some();
    let intent = secrets.get(DESIRED)?;
    let managed_tunnel = secrets.get(TUNNEL)?.is_some();
    let enabled = !revoked
        && intent
            .as_deref()
            .map_or(managed_tunnel, |mode| mode != "publish_only");
    Ok(Some(SetupStatus { enabled, revoked }))
}

impl Secrets {
    pub(crate) fn open(state_dir: &Path) -> io::Result<Self> {
        let dir = state_dir.join("secrets");
        fs::create_dir_all(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        }
        Ok(Self(dir))
    }
    fn path(&self, name: &str) -> PathBuf {
        self.0.join(format!("{name}.bin"))
    }
    pub(crate) fn get(&self, name: &str) -> io::Result<Option<String>> {
        match fs::read(self.path(name)) {
            Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
    pub(crate) fn set(&self, name: &str, value: &[u8]) -> io::Result<()> {
        crate::theme_cli::atomic(&self.path(name), value)
    }
    pub(crate) fn remove(&self, name: &str) -> io::Result<()> {
        match fs::remove_file(self.path(name)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }
}

fn version_tuple(version: &str) -> Option<(u32, u32, u32)> {
    let mut parts = version.split('.');
    let version = (
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    );
    parts.next().is_none().then_some(version)
}

fn relay_client_version(output: &str) -> Option<String> {
    static VERSION: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?-u:\b[0-9]{4}\.[0-9]{1,2}\.[0-9]+\b)")
            .expect("valid cloudflared version pattern")
    });
    let (year, month, patch) = version_tuple(VERSION.find(output)?.as_str())?;
    ((year, month, patch) >= (2026, 10, 3)).then(|| format!("{year}.{month}.{patch}"))
}

#[cfg(test)]
mod tests {
    use super::relay_client_version;

    #[test]
    fn relay_client_version_accepts_node_version_output() {
        assert_eq!(
            relay_client_version("cloudflared version 2026.10.004-beta (built 2026-10-01)\n")
                .as_deref(),
            Some("2026.10.4"),
        );
        assert_eq!(
            relay_client_version("Cloudflare Tunnel 2026.10.3\n").as_deref(),
            Some("2026.10.3"),
        );
        assert_eq!(relay_client_version("cloudflared version 2026.10.2"), None);
        assert_eq!(relay_client_version("cloudflared version 12026.10.4"), None);
        assert_eq!(relay_client_version("cloudflared version 2026.100.4"), None);
    }
}

fn relay_platform() -> (&'static str, &'static str) {
    let platform = match env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        os => os,
    };
    let arch = match env::consts::ARCH {
        "x86_64" => "x64",
        "x86" => "ia32",
        "aarch64" => "arm64",
        arch => arch,
    };
    (platform, arch)
}

fn relay_executable_name() -> &'static str {
    if cfg!(windows) {
        "cloudflared.exe"
    } else {
        "cloudflared"
    }
}

fn probe_relay_executable(path: PathBuf, source: &str, timeout: Duration) -> Option<Value> {
        if !path.is_file() {
            return None;
        }
        let path = if path.is_relative() {
            env::current_dir().ok()?.join(path)
        } else {
            path
        };
        let mut command = tokio::process::Command::new(&path);
        command
            .arg("version")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x08000000);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()?;
        let output = runtime
            .block_on(async {
                tokio::time::timeout(timeout, command.output()).await
            })
            .ok()?
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let version = relay_client_version(&String::from_utf8_lossy(&output.stdout))?;
        Some(json!({
            "status":"available", "executablePath":path, "source":source, "version":version
        }))
}

/// Node's `RelayClient.resolve`, which `cloud.getRelayClientStatus` answers with.
pub(crate) fn relay_client(state_dir: &Path) -> Value {
    let (platform, arch) = relay_platform();
    let executable = relay_executable_name();
    let probe = |path, source| probe_relay_executable(path, source, Duration::from_secs(10));
    let missing = || json!({"status":"missing", "version":PINNED});
    if let Some(path) = configured_value("T3CODE_CLOUDFLARED_PATH", None) {
        return probe(PathBuf::from(path), "override").unwrap_or_else(missing);
    }
    let root = state_dir
        .parent()
        .unwrap_or(state_dir)
        .join("tools/cloudflared");
    let managed = |version: &str| {
        root.join(version)
            .join(format!("{platform}-{arch}"))
            .join(executable)
    };
    if let Some(client) = probe(managed(PINNED), "managed") {
        return client;
    }
    let mut versions: Vec<_> = fs::read_dir(root.clone())
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let version = version_tuple(&name)?;
            (version < (2026, 10, 4) && entry.path().is_dir()).then_some((version, name))
        })
        .collect();
    versions.sort_unstable_by(|a, b| b.0.cmp(&a.0));
    if let Some(client) = versions
        .into_iter()
        .find_map(|(_, version)| probe(managed(&version), "managed"))
    {
        return client;
    }
    if let Some(path) = env::var_os("PATH") {
        for dir in env::split_paths(&path) {
            if dir.as_os_str().is_empty() && cfg!(windows) {
                continue;
            }
            if let Some(client) = probe(dir.join(executable), "path") {
                return client;
            }
        }
    }
    match (platform, arch) {
        ("linux" | "darwin" | "win32", "x64" | "arm64") => missing(),
        _ => json!({"status":"unsupported", "platform":platform, "arch":arch, "version":PINNED}),
    }
}

fn hint(command: &str, flags: &Flags) -> String {
    match flags.base.as_ref() {
        None => format!("t3 {command}"),
        Some(path) => format!(
            "t3 {command} --base-dir {}",
            serde_json::to_string(&path.to_string_lossy()).unwrap()
        ),
    }
}

fn runtime_pid(dir: &Path) -> Option<u32> {
    let state: Value =
        serde_json::from_slice(&fs::read(dir.join("server-runtime.json")).ok()?).ok()?;
    state["pid"]
        .as_u64()
        .and_then(|pid| u32::try_from(pid).ok())
        .filter(|pid| *pid > 0)
}

fn live_connect_request(dir: &Path, operation: &str, scope: &str) -> Result<Value> {
    let session = crate::serve::auth::cli_session(dir, &[scope])?;
    let response = oauth::http()
        .post(&format!("{}/api/connect/{operation}", session.origin))
        .timeout(Duration::from_secs(if operation == "unlink" {
            5
        } else {
            30
        }))
        .set("Authorization", &format!("Bearer {}", session.token))
        .call()?;
    oauth::read_json(response)
}

fn status(secrets: &Secrets, dir: &Path, flags: &Flags) -> Result<()> {
    let intent = secrets.get(DESIRED)?;
    let desired = intent.is_some() || secrets.get(TUNNEL)?.is_some();
    let authenticated = oauth::read(secrets)?.is_some() || secrets.get(RELAY_CREDENTIAL)?.is_some();
    let user = secrets.get(LINKED)?;
    let linked = user.is_some();
    let revoked = linked && secrets.get(REVOKED)?.is_some();
    let relay = secrets.get(RELAY_URL)?;
    let publish = secrets.get(PUBLISH)?.as_deref() == Some("true");
    let publish_only = intent.as_deref() == Some("publish_only");
    let client = relay_client(dir);
    let reachability =
        if desired && !publish_only && runtime_pid(dir).is_some_and(crate::policy_cli::alive) {
            live_connect_request(dir, "reachability", "relay:read").ok()
        } else {
            None
        };
    if flags.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "desired": desired, "authenticated": authenticated,
                "linked": linked, "revoked": revoked, "cloudUserId": user,
                "relayUrl": relay, "publishAgentActivity": publish, "relayClient": client,
                "linkMode": if publish_only { "publish_only" } else { "managed" },
                "reachability": reachability,
            }))?
        );
        return Ok(());
    }
    let exposure = if desired && publish_only {
        "publish-only"
    } else if desired {
        "enabled"
    } else {
        "disabled"
    };
    let provisioned = if revoked {
        "removed from T3 Connect"
    } else if linked {
        "provisioned"
    } else if desired && authenticated {
        "pending server startup"
    } else {
        "not provisioned"
    };
    println!(
        "T3 Connect\n  Exposure: {exposure}\n  Authorization: {}\n  Environment link: {provisioned}\n  Relay: {}\n  Publish agent activity: {}",
        if authenticated {
            "stored credential"
        } else {
            "missing"
        },
        relay.as_deref().unwrap_or("not provisioned"),
        if publish { "enabled" } else { "disabled" }
    );
    let text = |key| client[key].as_str().unwrap_or_default();
    match text("status") {
        "available" => {
            let source = match text("source") {
                "path" => "PATH",
                "managed" => "managed install",
                _ => "configured override",
            };
            println!(
                "  Relay client: available via {source}\n    Path: {}\n    Version: {}",
                text("executablePath"),
                text("version")
            );
        }
        "unsupported" => println!(
            "  Relay client: unsupported on {}-{}\n    Managed version: {}",
            text("platform"),
            text("arch"),
            text("version")
        ),
        _ => println!("  Relay client: not installed"),
    }
    if desired {
        if publish_only {
            println!(
                "\nThis link only publishes agent activity. Remote access through T3 Connect is off, so other devices need their own route to this machine, such as LAN or Tailscale."
            );
        } else {
            if let Some(result) = reachability.as_ref().and_then(reachability::format_status) {
                println!("\n{result}");
            } else {
                println!(
                    "\nNo running server answered, so reachability was not checked. Check the background service with `{}`.",
                    hint("service status", flags)
                );
            }
        }
    }
    let link = hint("connect link", flags);
    if !authenticated {
        println!("\nNext: Run `{link}` to authorize and enable T3 Connect.");
    } else if revoked {
        println!("\nNext: Run `{link}` to link this environment again.");
    } else if !desired {
        println!("\nNext: Run `{link}` to enable T3 Connect.");
    } else if !linked {
        println!(
            "\nNext: Start T3 to provision the environment link{}.",
            if publish_only {
                ""
            } else {
                " and launch its managed tunnel"
            }
        );
    }
    Ok(())
}

fn link(config: &Config, secrets: &Secrets, dir: &Path, flags: &Flags) -> Result<()> {
    require_allowed()?;
    println!("T3 Connect\n");
    if !flags.publish_only {
        let Some(client) = install::acquire(dir, true)? else {
            return Ok(());
        };
        let version = client["version"].as_str().expect("available relay version");
        println!("✓ Relay client ready · cloudflared {version}");
    }
    let token = oauth::authorize(config, secrets, flags.headless)?;
    record_link(secrets, flags.publish_only)?;
    let purpose = if flags.publish_only {
        "publish agent activity (no managed tunnel)"
    } else {
        "make this machine reachable"
    };
    let next = if runtime_pid(dir).is_some_and(crate::policy_cli::alive) {
        format!(
            "A T3 Code server is already running. Restart it to {purpose}: run `{}` for the background service, or stop the server and start it again.",
            hint("service restart", flags)
        )
    } else if flags.publish_only {
        format!("Start T3 to {purpose}.")
    } else {
        format!(
            "Start the server with `{}` to {purpose}.",
            hint("serve", flags)
        )
    };
    println!("✓ Authorized{}\n\nNext\n  {next}", identity_suffix(&token));
    Ok(())
}

fn record_link(secrets: &Secrets, publish_only: bool) -> Result<()> {
    let _guard = relay::lock(secrets)?;
    secrets.set(
        DESIRED,
        if publish_only {
            b"publish_only"
        } else {
            b"managed"
        },
    )?;
    if secrets.get(REVOKED)?.is_some() {
        for name in [
            LINKED,
            RELAY_CREDENTIAL,
            "cloud-mint-ed25519-public-key",
            TUNNEL,
            "cloud-endpoint-confirmed-origin",
            REVOKED,
        ] {
            secrets.remove(name)?;
        }
        println!("Replacing the link T3 Connect revoked.");
    }
    if publish_only {
        secrets.set(PUBLISH, b"true")?;
    }
    Ok(())
}

pub(crate) fn prepare_service_setup(
    dir: &Path,
    headless: bool,
) -> std::result::Result<bool, String> {
    let prepare = || -> Result<bool> {
        let config = Config::load().ok_or("T3 Connect is unavailable in this build.")?;
        require_allowed()?;
        let secrets = Secrets::open(dir)?;
        let client = install::acquire(dir, false)?.expect("explicit Connect setup");
        let version = client["version"].as_str().expect("available relay version");
        println!("✓ Relay client ready · cloudflared {version}");
        let token = oauth::authorize(&config, &secrets, headless)?;
        let prior_publish_only = secrets.get(DESIRED)?.as_deref() == Some("publish_only");
        record_link(&secrets, false)?;
        println!("✓ Signed in to T3 Connect{}", identity_suffix(&token));
        Ok(prior_publish_only)
    };
    prepare().map_err(|error| error.to_string())
}

pub(crate) fn roll_back_service_connect(
    dir: &Path,
    prior_publish_only: bool,
) -> std::result::Result<(), String> {
    if !prior_publish_only {
        return disable_service_connect(dir);
    }
    let restore = || -> Result<()> {
        let secrets = Secrets::open(dir)?;
        let _guard = relay::lock(&secrets)?;
        secrets.set(DESIRED, b"publish_only")?;
        Ok(())
    };
    restore().map_err(|error| error.to_string())
}

pub(crate) fn disable_service_connect(dir: &Path) -> std::result::Result<(), String> {
    let disable = || -> Result<()> {
        let config = Config::load().ok_or("T3 Connect is unavailable in this build.")?;
        disconnect(&config, &Secrets::open(dir)?, dir, false)
    };
    disable().map_err(|error| error.to_string())
}

fn publish(secrets: &Secrets, flags: &Flags) -> Result<()> {
    if !flags.disable {
        require_allowed()?;
    }
    secrets.set(PUBLISH, if flags.disable { b"false" } else { b"true" })?;
    let linked = secrets.get(LINKED)?.is_some();
    if flags.disable {
        if !linked && secrets.get(DESIRED)?.as_deref() == Some("publish_only") {
            secrets.remove(DESIRED)?;
            println!("Cancelled the pending publish-only T3 Connect link.");
        }
        println!("Publishing agent activity disabled.");
    } else {
        println!("Publishing agent activity enabled.");
        if !linked {
            if oauth::read(secrets)?.is_none() {
                println!(
                    "Run `{}` first so this environment can be authorized to publish.",
                    hint("connect login", flags)
                );
            } else if secrets.get(DESIRED)?.is_some() {
                println!(
                    "A T3 Connect link is already pending. Start T3 to finish provisioning it; publishing starts once it links."
                );
            } else {
                secrets.set(DESIRED, b"publish_only")?;
                println!(
                    "Restart T3 to finish authorizing this environment to publish (no managed tunnel is created)."
                );
            }
        }
    }
    Ok(())
}

fn disconnect(config: &Config, secrets: &Secrets, dir: &Path, logout: bool) -> Result<()> {
    {
        let _guard = relay::lock(secrets)?;
        secrets.remove(DESIRED)?;
    }
    let live = runtime_pid(dir).map(|pid| {
        crate::policy_cli::alive(pid)
            .then(|| live_connect_request(dir, "unlink", "relay:write").is_ok())
    });
    let relay = (|| -> Result<Option<bool>> {
        let Some(token) = oauth::existing(config, secrets)? else {
            return Ok(None);
        };
        let id = crate::environment_id::load(&dir.join("environment-id"))?;
        let mut endpoint = config.relay.clone();
        endpoint.path_segments_mut().expect("HTTPS origin").extend([
            "v1",
            "client",
            "environment-links",
            &id,
        ]);
        let response = relay::relay_http(Duration::from_secs(10))?
            .delete(endpoint.as_str())
            .set("Authorization", &format!("Bearer {}", token.access_token))
            .call()?;
        let body = oauth::read_json(response)?;
        Ok(Some(body["ok"].as_bool().ok_or("Invalid relay response.")?))
    })();
    let _guard = relay::lock(secrets)?;
    for name in [
        LINKED,
        RELAY_URL,
        RELAY_CREDENTIAL,
        TUNNEL,
        PUBLISH,
        "cloud-relay-issuer",
        "cloud-mint-ed25519-public-key",
        "cloud-endpoint-confirmed-origin",
        "cloud-hold-webhooks-while-offline",
        REVOKED,
    ] {
        secrets.remove(name)?;
    }
    if logout {
        oauth::clear(secrets)?;
    }
    if live == Some(Some(false)) {
        eprintln!(
            "T3 Connect is disabled, but the running server could not stop its tunnel.\nRestart that server to stop the connector."
        );
    } else {
        println!("T3 Connect is disabled locally.");
        if live == Some(None) {
            eprintln!(
                "The server that ran T3 Connect is gone, but its cloudflared process may still be running.\nStop that process if it is."
            );
        }
    }
    match relay {
        Ok(Some(true)) => println!("Revoked the relay-side environment record."),
        Ok(Some(false)) => (),
        Ok(None) => eprintln!(
            "The relay-side environment record was not revoked.\nDeregister it from the T3 Connect page of your T3 account, or run `t3 connect login` and retry."
        ),
        Err(_) if logout => eprintln!(
            "Could not revoke the relay-side environment record before signing out.\nThe stored CLI authorization was still removed locally."
        ),
        Err(_) => eprintln!(
            "Could not revoke the relay-side environment record yet.\nRun `t3 connect unlink` again when the relay is reachable, or deregister it from the T3 Connect page of your T3 account."
        ),
    }
    if logout {
        println!(
            "Signed out of T3 Connect locally.\nThe background service is managed separately with `t3 service`."
        );
    }
    Ok(())
}
